use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use kprint_config::plugin_config_file::CONFIG_FILE_CONTENT_PROPERTY;
use kprint_config::plugin_config_file::CONFIG_FILE_PROPERTY;
use kprint_config::plugin_config_file::ConfigFileReference;
use kprint_config::plugin_config_file::parse_config_file;
use kprint_config::plugin_config_file::select;
use kprint_configuration::ConfigKeyMap;
use kprint_configuration::ConfigKeyValue;
use kprint_host_api::editor_policy::EditorPolicy;
use kprint_platform::utils::PathSource;
use kprint_platform::utils::resolve_path_source_to_file_with_cache;
use kprint_plugin_types::PluginInfo;
use serde_json::Value as JsonValue;

use crate::configuration::ConfigMap;
use crate::configuration::ConfigMapValue;
use crate::configuration::RawPluginConfig;
use crate::environment::HostEnvironment;
use crate::plugins::PluginWrapper;
use kprint_config::PluginConfigFile;

pub fn get_plugin_config_map(plugin: &PluginWrapper, config_map: &mut ConfigMap) -> Result<RawPluginConfig> {
  match get_plugin_config_map_inner(plugin, config_map) {
    Ok(result) => Ok(result),
    Err(err) => bail!("Error initializing from configuration file. {:#}", err),
  }
}

fn get_plugin_config_map_inner(plugin: &PluginWrapper, config_map: &mut ConfigMap) -> Result<RawPluginConfig> {
  let config_key = &plugin.info().config_key;

  if let Some(plugin_config) = config_map.shift_remove(config_key) {
    if let ConfigMapValue::PluginConfig(plugin_config) = plugin_config {
      Ok(plugin_config)
    } else {
      bail!("Expected the configuration property '{}' to be an object.", config_key)
    }
  } else {
    Ok(Default::default())
  }
}

/// A configuration file of a plugin's own as it was when the plugin's
/// configuration was resolved, or that it didn't exist, so a long running
/// process (ex. the language server) resolves it again when it changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginConfigFileState {
  Missing {
    path: PathBuf,
  },
  Local {
    path: PathBuf,
    target: PathBuf,
    text: String,
  },
  Confined {
    directory: PathBuf,
    path: PathBuf,
    text: String,
  },
  Remote {
    url: url::Url,
    revision: Option<crate::environment::DownloadRevision>,
    expires_at: u64,
  },
}

impl PluginConfigFileState {
  fn record_remote(files: &mut Vec<Self>, origin: &url::Url, target: &url::Url, environment: &impl HostEnvironment) {
    let expires_at = environment.get_time_secs() + kprint_platform::utils::REMOTE_FILE_MAX_AGE_SECS;
    let mut record = |url: &url::Url| {
      files.push(Self::Remote {
        url: url.clone(),
        revision: environment.download_revision(url),
        expires_at,
      })
    };
    record(origin);
    if target != origin {
      record(target);
    }
  }

  pub fn is_current(&self, environment: &impl HostEnvironment) -> bool {
    match self {
      Self::Missing { path } => !environment.path_is_file(path),
      Self::Confined { directory, path, text } => environment.read_file_within(directory, path).is_ok_and(|current| current == *text),
      Self::Remote { url, revision, expires_at } => {
        // A local parent can start a fresh session without selecting a ref.
        // Only a selected revision constrains reuse, just as in the HTTP cache.
        environment.get_time_secs() < *expires_at && environment.download_revision(url).is_none_or(|pin| revision.as_ref() == Some(&pin))
      }
      Self::Local { path, target, text } => {
        resolve_directory(environment, path).is_ok_and(|current| current == *target) && environment.read_file(target).is_ok_and(|current| current == *text)
      }
    }
  }
}

/// Passes a plugin that reads a configuration file of its own (ex.
/// `tombi.toml`) that file, parsed: the one its `configFile` names, or else
/// the first of those it declares that exists. `"configFile": false` passes
/// none.
///
/// A plugin that declares no configuration files gets a `configFile` as a
/// property, so one with a `configFile` option of its own keeps it.
pub async fn resolve_plugin_config_file(
  plugin_info: &PluginInfo,
  config_file: Option<PluginConfigFile>,
  properties: ConfigKeyMap,
  base_dir: &Path,
  environment: &impl HostEnvironment,
  files_read: &mut Vec<PluginConfigFileState>,
) -> Result<ConfigKeyMap> {
  resolve_plugin_config_file_for_inputs(plugin_info, config_file, properties, base_dir, environment, files_read, None).await
}

pub(crate) async fn resolve_plugin_config_file_for_inputs(
  plugin_info: &PluginInfo,
  mut config_file: Option<PluginConfigFile>,
  mut properties: ConfigKeyMap,
  base_dir: &Path,
  environment: &impl HostEnvironment,
  files_read: &mut Vec<PluginConfigFileState>,
  inputs: Option<&[PathBuf]>,
) -> Result<ConfigKeyMap> {
  if plugin_info.config_files.is_none() {
    if let Some(config_file) = config_file.take() {
      let value = match config_file {
        PluginConfigFile::Path(path) => ConfigKeyValue::String(path),
        PluginConfigFile::RemotePath { path, .. } => ConfigKeyValue::String(path),
        PluginConfigFile::Disabled => ConfigKeyValue::Bool(false),
      };
      properties.insert(CONFIG_FILE_PROPERTY.to_string(), value);
    }
    if plugin_info.config_schema_paths.is_empty() {
      return Ok(properties);
    }
  }
  let default_files = plugin_info.config_files.as_deref().unwrap_or_default();
  let found = match config_file {
    Some(PluginConfigFile::Path(text) | PluginConfigFile::RemotePath { url: text, .. }) => {
      let reference = ConfigFileReference::parse(&text).with_context(|| format!("{}.{}", plugin_info.config_key, CONFIG_FILE_PROPERTY))?;
      let Some((content, source, text)) = read_plugin_config(&reference, base_dir, ConfigFileAccess::UserSelected, environment, files_read).await? else {
        bail!(
          "{}.{}: Could not find {}.",
          plugin_info.config_key,
          CONFIG_FILE_PROPERTY,
          base_dir.join(&reference.path).display()
        );
      };
      let part = select(&content, &reference)?.clone();
      let root = user_selected_root(&source, base_dir);
      Some((reference, part, source, text, root))
    }
    Some(PluginConfigFile::Disabled) => None,
    None => {
      let mut found = None;
      for default_file in default_files {
        let reference = ConfigFileReference::parse(default_file).with_context(|| format!("{} declares a configuration file of its own", plugin_info.name))?;
        // the plugin chose these, not the user, so they may only name a file
        // in the configuration's directory (a plugin from a remote
        // configuration could otherwise read any file it likes)
        if !is_plain_relative(&reference.path) {
          bail!(
            "{} declares the configuration file '{}', which isn't a path within the configuration file's directory.",
            plugin_info.name,
            reference.path
          );
        }
        if escapes_dir(base_dir, &base_dir.join(&reference.path), environment) {
          bail!(
            "{} declares the configuration file '{}', which resolves outside the configuration file's directory.",
            plugin_info.name,
            reference.path
          );
        }
        let Some((content, source, text)) = read_plugin_config(&reference, base_dir, ConfigFileAccess::Within(base_dir), environment, files_read).await? else {
          continue;
        };
        // a file without the part isn't the plugin's (ex. a pyproject.toml
        // without its [tool.tombi])
        if let Ok(part) = select(&content, &reference) {
          found = Some((reference, part.clone(), source, text, base_dir.to_owned()));
          break;
        }
      }
      found
    }
  };
  let (reference, content, source, text, root) = match found {
    Some(found) => found,
    None => {
      let content = serde_json::json!({});
      let path = base_dir.join("config.json");
      let source = file_url(&path)?;
      let mut paths = Vec::new();
      let inline = serde_json::to_value(&properties)?;
      for segments in &plugin_info.config_schema_paths {
        schema_paths(&inline, segments, &mut paths);
      }
      if paths.is_empty() {
        return Ok(properties);
      }
      (ConfigFileReference::parse("config.json")?, content, source, String::new(), base_dir.to_owned())
    }
  };
  let config_path = base_dir.join(&reference.path);
  let mut schemas = SchemaResources::default();
  let mut schema_content = content.clone();
  if let Some(object) = schema_content.as_object_mut() {
    for (key, value) in &properties {
      object.insert(key.clone(), serde_json::to_value(value)?);
    }
  }
  // Filter only the copies used for discovery. The plugin receives the original configuration.
  filter_tombi_schemas(plugin_info, &mut schema_content, &source, inputs);
  read_config_schemas(plugin_info, &schema_content, &source, &root, environment, files_read, &mut schemas).await?;
  let documents = read_config_references(plugin_info, &content, &source, &root, environment, files_read).await?;
  for document in documents.values() {
    let mut content = parse_config_file(Path::new(document.source.path()), &document.text)?;
    let schema_base = if plugin_info.config_local_schemas_use_root && document.source.scheme() == "file" {
      &source
    } else {
      &document.source
    };
    filter_tombi_schemas(plugin_info, &mut content, schema_base, inputs);
    read_config_schemas(plugin_info, &content, schema_base, &root, environment, files_read, &mut schemas).await?;
  }
  properties.insert(
    CONFIG_FILE_CONTENT_PROPERTY.to_string(),
    ConfigKeyValue::Object(ConfigKeyMap::from([
      ("path".to_string(), ConfigKeyValue::String(reference.path.clone())),
      ("content".to_string(), ConfigKeyValue::String(content.to_string())),
      ("source".to_string(), ConfigKeyValue::String(source.to_string())),
      ("baseDirectory".to_string(), ConfigKeyValue::String(base_dir.to_string_lossy().into_owned())),
      (
        "documents".to_string(),
        ConfigKeyValue::Object(
          documents
            .into_iter()
            .map(|(uri, document)| {
              (
                uri,
                ConfigKeyValue::Object(ConfigKeyMap::from([
                  ("source".into(), ConfigKeyValue::String(document.source.to_string())),
                  ("text".into(), ConfigKeyValue::String(document.text)),
                ])),
              )
            })
            .collect(),
        ),
      ),
      ("text".to_string(), ConfigKeyValue::String(text)),
      (
        "fileSources".to_string(),
        ConfigKeyValue::Object(schemas.sources.into_iter().map(|(url, source)| (url, ConfigKeyValue::String(source))).collect()),
      ),
      (
        "absolutePath".to_string(),
        if source.scheme() == "file" {
          ConfigKeyValue::String(config_path.to_string_lossy().into_owned())
        } else {
          ConfigKeyValue::Null
        },
      ),
      (
        "files".to_string(),
        ConfigKeyValue::Object(schemas.files.into_iter().map(|(path, text)| (path, ConfigKeyValue::String(text))).collect()),
      ),
    ])),
  );
  Ok(properties)
}

enum ConfigFileAccess<'a> {
  UserSelected,
  Within(&'a Path),
}

pub fn resolve_remote_schema_paths(plugin: &PluginInfo, properties: &mut ConfigKeyMap, origins: &kprint_config::resolution::PropertyOrigins) -> Result<()> {
  for segments in &plugin.config_schema_paths {
    let Some((key, rest)) = segments.split_first() else { continue };
    let Some(origin) = origins.plugin_property(&plugin.config_key, key) else {
      continue;
    };
    if origin.local_files_allowed {
      continue;
    }
    if let Some(value) = properties.get_mut(key) {
      resolve_remote_schema_path(value, rest, &origin.source)?;
    }
  }
  Ok(())
}

fn resolve_remote_schema_path(value: &mut ConfigKeyValue, segments: &[String], source: &kprint_platform::utils::PathSource) -> Result<()> {
  if let Some((key, rest)) = segments.split_first() {
    match value {
      ConfigKeyValue::Array(values) if key == "*" => {
        for value in values {
          resolve_remote_schema_path(value, rest, source)?;
        }
      }
      ConfigKeyValue::Object(properties) => {
        if let Some(value) = properties.get_mut(key) {
          resolve_remote_schema_path(value, rest, source)?;
        }
      }
      _ => {}
    }
  } else if let ConfigKeyValue::String(path) = value {
    let url = match source {
      kprint_platform::utils::PathSource::Remote(remote) => remote.url.join(path)?,
      kprint_platform::utils::PathSource::Local(_) => url::Url::parse(path).with_context(|| {
        format!(
          "Configuration {} was selected by a remote configuration and may only reference HTTP(S) schemas: {path}",
          source.display()
        )
      })?,
      kprint_platform::utils::PathSource::Npm(_) => {
        url::Url::parse(path).with_context(|| format!("Configuration {} requires an HTTP(S) schema URL: {path}", source.display()))?
      }
    };
    if !matches!(url.scheme(), "http" | "https") {
      bail!("Configuration {} may only reference HTTP(S) schemas: {path}", source.display());
    }
    *path = url.to_string();
  }
  Ok(())
}

async fn read_plugin_config(
  reference: &ConfigFileReference,
  base_dir: &Path,
  access: ConfigFileAccess<'_>,
  environment: &impl HostEnvironment,
  files_read: &mut Vec<PluginConfigFileState>,
) -> Result<Option<(JsonValue, url::Url, String)>> {
  if let Ok(uri) = url::Url::parse(&reference.path)
    && matches!(uri.scheme(), "http" | "https")
  {
    let resolved = kprint_platform::utils::resolve_path_source_to_file_with_cache(kprint_platform::utils::PathSource::new_remote(uri.clone()), environment)
      .await?
      .into_text()?;
    let kprint_platform::utils::PathSource::Remote(remote) = resolved.source else {
      unreachable!()
    };
    PluginConfigFileState::record_remote(files_read, &uri, &remote.url, environment);
    let content = parse_config_file(Path::new(remote.url.path()), &resolved.content)?;
    return Ok(Some((content, remote.url, resolved.content)));
  }
  let selected = base_dir.join(&reference.path);
  if !environment.path_is_file(&selected) {
    files_read.push(PluginConfigFileState::Missing { path: selected });
    return Ok(None);
  }
  let path = match access {
    ConfigFileAccess::UserSelected => resolve_directory(environment, &selected).with_context(|| format!("Failed reading {}.", selected.display()))?,
    ConfigFileAccess::Within(_) => selected.clone(),
  };
  let text = match access {
    ConfigFileAccess::UserSelected => environment.read_file(&path),
    ConfigFileAccess::Within(directory) => environment.read_file_within(directory, &path),
  }
  .with_context(|| format!("Failed reading {}.", path.display()))?;
  files_read.push(match access {
    ConfigFileAccess::UserSelected => PluginConfigFileState::Local {
      path: selected.clone(),
      target: path.clone(),
      text: text.clone(),
    },
    ConfigFileAccess::Within(directory) => PluginConfigFileState::Confined {
      directory: directory.to_owned(),
      path: path.clone(),
      text: text.clone(),
    },
  });
  let source = file_url(&path)?;
  Ok(Some((parse_config_file(&selected, &text)?, source, text)))
}

fn resolve_directory(environment: &impl HostEnvironment, path: &Path) -> std::io::Result<PathBuf> {
  match (path.parent(), path.file_name()) {
    (Some(directory), Some(name)) => Ok(environment.canonicalize(directory)?.into_path_buf().join(name)),
    _ => Ok(path.to_owned()),
  }
}

fn user_selected_root(source: &url::Url, base_dir: &Path) -> PathBuf {
  match source.to_file_path() {
    Ok(path) => match path.parent() {
      Some(directory) if !directory.starts_with(base_dir) => directory.to_owned(),
      _ => base_dir.to_owned(),
    },
    Err(()) => base_dir.to_owned(),
  }
}

fn file_url(path: &Path) -> Result<url::Url> {
  let uri = url::Url::from_file_path(path)
    .or_else(|()| {
      if !path.has_root() {
        return Err(());
      }
      let mut uri = url::Url::parse("file:///").expect("file URL is valid");
      uri.set_path(&path.to_string_lossy().replace('\\', "/"));
      Ok(uri)
    })
    .map_err(|()| anyhow::anyhow!("Invalid configuration path: {}", path.display()))?;
  // from_file_path keeps `..` segments, which parsing the URL removes
  Ok(url::Url::parse(uri.as_str())?)
}

#[derive(Clone)]
struct ConfigDocument {
  source: url::Url,
  text: String,
}

async fn read_config_references(
  plugin: &PluginInfo,
  content: &JsonValue,
  source: &url::Url,
  root: &Path,
  environment: &impl HostEnvironment,
  files_read: &mut Vec<PluginConfigFileState>,
) -> Result<std::collections::BTreeMap<String, ConfigDocument>> {
  let mut documents = std::collections::BTreeMap::new();
  let mut file_count = 0;
  let mut pending = vec![(source.clone(), content.clone(), 0)];
  while let Some((base, content, depth)) = pending.pop() {
    let mut paths = Vec::new();
    for segments in &plugin.config_reference_paths {
      schema_paths(&content, segments, &mut paths);
    }
    for path in paths {
      let uri = config_reference_base(plugin, &base)?.join(path)?;
      if documents.contains_key(uri.as_str()) {
        continue;
      }
      if file_count >= 256 || depth >= 32 {
        bail!("Plugin configuration references exceed 256 files or 32 levels at {uri}.");
      }
      let reference = match uri.scheme() {
        "http" | "https" => ConfigFileReference::parse(uri.as_str())?,
        "file" if base.scheme() == "file" => {
          let path = uri.to_file_path().map_err(|()| anyhow::anyhow!("Invalid configuration URI: {uri}"))?;
          if !path.starts_with(root) || escapes_dir(root, &path, environment) {
            bail!("Referenced configuration {uri} is outside {}.", root.display());
          }
          ConfigFileReference::parse(&path.to_string_lossy())?
        }
        _ => bail!("Configuration {base} cannot reference {uri}. Remote configurations may only reference HTTP(S) files."),
      };
      let Some((content, resolved, text)) = read_plugin_config(&reference, root, ConfigFileAccess::Within(root), environment, files_read).await? else {
        bail!("Could not read referenced configuration {uri}.");
      };
      let document = ConfigDocument {
        source: resolved.clone(),
        text,
      };
      documents.insert(uri.to_string(), document.clone());
      documents.insert(resolved.to_string(), document);
      file_count += 1;
      pending.push((resolved, content, depth + 1));
    }
  }
  Ok(documents)
}

fn config_reference_base(plugin: &PluginInfo, source: &url::Url) -> Result<url::Url> {
  if source.scheme() == "file" {
    let path = source.to_file_path().map_err(|()| anyhow::anyhow!("Invalid configuration URI: {source}"))?;
    if let Some((_, directory)) = plugin
      .config_relative_path_bases
      .iter()
      .filter(|(suffix, _)| !suffix.is_empty() && path.ends_with(suffix))
      .max_by_key(|(suffix, _)| suffix.len())
    {
      if directory.contains(':') || directory.contains('\\') || directory.starts_with('/') {
        bail!("Plugin configuration path bases must be relative directories: {directory}");
      }
      return Ok(source.join(&format!("{}/", directory.trim_end_matches('/')))?);
    }
  }
  Ok(source.clone())
}

fn filter_tombi_schemas(plugin: &PluginInfo, content: &mut JsonValue, source: &url::Url, inputs: Option<&[PathBuf]>) {
  if plugin.name != "dprint-plugin-tombi" || plugin.config_key != "toml" {
    return;
  }
  let Some(inputs) = inputs.filter(|paths| !paths.is_empty()) else {
    return;
  };
  let Some(schemas) = content.get_mut("schemas").and_then(JsonValue::as_array_mut) else {
    return;
  };
  schemas.retain(|schema| {
    let Some(path) = schema.get("path").and_then(JsonValue::as_str) else {
      return true;
    };
    if !source.join(path).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
      return true;
    }
    let Some(patterns) = schema.get("include").and_then(JsonValue::as_array).filter(|patterns| !patterns.is_empty()) else {
      return true;
    };
    // A literal final component is necessary even for **/Cargo.toml.
    // Leave wildcard filenames and ambiguous patterns to Tombi.
    patterns.iter().any(|pattern| {
      let Some(pattern) = pattern.as_str() else {
        return true;
      };
      let name = pattern.rsplit('/').next().unwrap_or_default();
      if name.is_empty() || name.contains(['*', '?']) || pattern.contains(['[', ']', '{', '}', '\\', '!']) || Path::new(pattern).is_absolute() {
        return true;
      }
      inputs.iter().any(|input| crate::name_resolution::may_format_as(input, name))
    })
  });
}

fn schema_paths<'a>(value: &'a JsonValue, segments: &[String], paths: &mut Vec<&'a str>) {
  let Some((key, rest)) = segments.split_first() else {
    if let Some(path) = value.as_str() {
      paths.push(path);
    }
    return;
  };
  if key == "*" {
    if let Some(values) = value.as_array() {
      for child in values {
        schema_paths(child, rest, paths);
      }
    }
  } else if let Some(child) = value.get(key) {
    schema_paths(child, rest, paths);
  }
}

fn schema_references(value: &JsonValue, base: &url::Url, references: &mut Vec<url::Url>, resources: &mut std::collections::BTreeSet<String>) -> Result<()> {
  match value {
    JsonValue::Object(properties) => {
      let base = match properties.get("$id").and_then(JsonValue::as_str) {
        Some(id) => base.join(id)?,
        None => base.clone(),
      };
      if properties.contains_key("$id") {
        let mut resource = base.clone();
        resource.set_fragment(None);
        resources.insert(resource.to_string());
      }
      for keyword in ["$ref", "$dynamicRef", "$recursiveRef"] {
        if let Some(reference) = properties.get(keyword).and_then(JsonValue::as_str) {
          references.push(base.join(reference)?);
        }
      }
      for keyword in ["$defs", "definitions", "properties", "patternProperties", "dependentSchemas", "dependencies"] {
        if let Some(children) = properties.get(keyword).and_then(JsonValue::as_object) {
          for child in children.values().filter(|child| child.is_object()) {
            schema_references(child, &base, references, resources)?;
          }
        }
      }
      for keyword in [
        "allOf",
        "anyOf",
        "oneOf",
        "prefixItems",
        "items",
        "additionalItems",
        "contains",
        "not",
        "if",
        "then",
        "else",
        "additionalProperties",
        "unevaluatedProperties",
        "unevaluatedItems",
        "propertyNames",
        "contentSchema",
      ] {
        if let Some(child) = properties.get(keyword) {
          schema_references(child, &base, references, resources)?;
        }
      }
    }
    JsonValue::Array(values) => {
      for child in values {
        schema_references(child, base, references, resources)?;
      }
    }
    _ => {}
  }
  Ok(())
}

#[derive(Default)]
struct SchemaResources {
  files: std::collections::BTreeMap<String, String>,
  sources: std::collections::BTreeMap<String, String>,
  identifiers: std::collections::BTreeSet<String>,
  count: usize,
}

const MAX_SCHEMA_FILES: usize = 256;
const SCHEMA_DOWNLOAD_BATCH_SIZE: usize = 8;

async fn read_config_schemas(
  plugin_info: &PluginInfo,
  content: &JsonValue,
  config_uri: &url::Url,
  root: &Path,
  environment: &impl HostEnvironment,
  files_read: &mut Vec<PluginConfigFileState>,
  schemas: &mut SchemaResources,
) -> Result<()> {
  if plugin_info.config_schema_paths.is_empty() {
    return Ok(());
  }
  let mut paths = Vec::new();
  for segments in &plugin_info.config_schema_paths {
    schema_paths(content, segments, &mut paths);
  }
  let mut pending = paths
    .into_iter()
    .map(|path| {
      if config_uri.scheme() == "file" && Path::new(path).is_absolute() {
        file_url(Path::new(path))
      } else {
        config_reference_base(plugin_info, config_uri)?.join(path).map_err(Into::into)
      }
    })
    .collect::<Result<Vec<_>>>()?;
  // Keep editor approval prompts sequential and in traversal order.
  let parallel_downloads = EditorPolicy::current().is_none();
  let mut fetched = HashMap::new();
  while let Some(mut uri) = pending.pop() {
    uri.set_fragment(None);
    if schemas.identifiers.contains(uri.as_str()) || schemas.files.contains_key(uri.as_str()) {
      fetched.remove(&uri);
      continue;
    }
    if matches!(uri.scheme(), "http" | "https") {
      if schemas.count >= MAX_SCHEMA_FILES {
        bail!("Schema references exceed {MAX_SCHEMA_FILES} files at {uri}.");
      }
      if parallel_downloads && fetched.len() + 1 < SCHEMA_DOWNLOAD_BATCH_SIZE && !fetched.contains_key(&uri) {
        // Fetch the next HTTP resources together while preserving the
        // traversal order for schema IDs, references, and errors.
        let mut seen = HashSet::new();
        let batch = std::iter::once(&uri)
          .chain(pending.iter().rev().take_while(|url| matches!(url.scheme(), "http" | "https")))
          .map(|url| {
            let mut url = url.clone();
            url.set_fragment(None);
            url
          })
          .filter(|url| {
            !schemas.identifiers.contains(url.as_str()) && !schemas.files.contains_key(url.as_str()) && !fetched.contains_key(url) && seen.insert(url.clone())
          })
          .take((SCHEMA_DOWNLOAD_BATCH_SIZE - fetched.len()).min(MAX_SCHEMA_FILES - schemas.count))
          .map(|url| async move {
            let result = resolve_path_source_to_file_with_cache(PathSource::new_remote(url.clone()), environment).await;
            (url, result)
          });
        let batch = kprint_async_runtime::future::join_all(batch).await;
        fetched.extend(batch);
      }
      let resolved = match fetched.remove(&uri) {
        Some(result) => result,
        None => resolve_path_source_to_file_with_cache(PathSource::new_remote(uri.clone()), environment).await,
      }?
      .into_text()?;
      let PathSource::Remote(remote) = resolved.source else { unreachable!() };
      let schema: JsonValue = serde_json::from_str(&resolved.content).with_context(|| format!("Invalid JSON Schema in {uri}."))?;
      let mut references = Vec::new();
      schema_references(&schema, &remote.url, &mut references, &mut schemas.identifiers)?;
      if references.iter().any(|uri| !matches!(uri.scheme(), "http" | "https")) {
        bail!("Remote schema {uri} may only reference HTTP(S) schemas.");
      }
      pending.extend(references);
      PluginConfigFileState::record_remote(files_read, &uri, &remote.url, environment);
      schemas.count += 1;
      schemas.sources.insert(uri.to_string(), remote.url.to_string());
      schemas.files.insert(uri.to_string(), resolved.content.clone());
      schemas.files.insert(remote.url.to_string(), resolved.content);
      continue;
    }
    if uri.scheme() != "file" {
      bail!("Unsupported schema URL: {uri}");
    }
    if config_uri.scheme() != "file" {
      bail!("Remote configuration {config_uri} cannot read local schema {uri}.");
    }
    let path = uri.to_file_path().map_err(|()| anyhow::anyhow!("Invalid schema file URI: {uri}"))?;
    let key = path.to_string_lossy().into_owned();
    if schemas.files.contains_key(&key) {
      continue;
    }
    if schemas.count >= MAX_SCHEMA_FILES {
      bail!("Schema references exceed {MAX_SCHEMA_FILES} files at {uri}.");
    }
    if !path.starts_with(root) || escapes_dir(root, &path, environment) {
      bail!("Schema {} resolves outside {}.", path.display(), root.display());
    }
    if !environment.path_is_file(&path) {
      bail!("Failed reading schema {}: not a regular file.", path.display());
    }
    let text = environment
      .read_file_within(root, &path)
      .with_context(|| format!("Failed reading schema {}.", path.display()))?;
    let schema: JsonValue = serde_json::from_str(&text).with_context(|| format!("Invalid JSON Schema in {}.", path.display()))?;
    schema_references(&schema, &uri, &mut pending, &mut schemas.identifiers)?;
    files_read.push(PluginConfigFileState::Confined {
      directory: root.to_owned(),
      path,
      text: text.clone(),
    });
    schemas.count += 1;
    schemas.files.insert(key, text);
  }
  Ok(())
}

/// Whether a path only names directories and a file below where it's
/// joined to: not absolute, and without a `..`.
fn is_plain_relative(path: &str) -> bool {
  !path.contains(':')
    && !path.contains('\\')
    && Path::new(path)
      .components()
      .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

/// Whether an existing file is outside a directory once symlinks are
/// followed. One that doesn't exist (yet) isn't.
fn escapes_dir(dir: &Path, file_path: &Path, environment: &impl HostEnvironment) -> bool {
  if !environment.path_is_file(file_path) {
    return false;
  }
  match (environment.canonicalize(dir), environment.canonicalize(file_path)) {
    (Ok(dir), Ok(file_path)) => !file_path.starts_with(&dir),
    // what can't be resolved can't be shown to be inside
    _ => true,
  }
}

#[cfg(test)]
mod tests {
  use crate::plugins::TestPlugin;
  use kprint_configuration::ConfigKeyMap;
  use kprint_configuration::ConfigKeyValue;

  use super::*;
  use crate::configuration::ConfigMap;
  use crate::configuration::ConfigMapValue;

  #[test]
  fn should_get_config_for_plugin() {
    let mut config_map = ConfigMap::new();
    let ts_plugin = RawPluginConfig {
      associations: None,
      embedded: None,
      locked: false,
      overrides: Vec::new(),
      properties: ConfigKeyMap::from([("lineWidth".to_string(), ConfigKeyValue::from_i32(40))]),
      config_file: None,
    };
    config_map.insert(String::from("lineWidth"), ConfigMapValue::from_i32(80));
    config_map.insert(String::from("typescript"), ConfigMapValue::PluginConfig(ts_plugin.clone()));
    let plugin = PluginWrapper::new(Box::new(create_plugin()));
    let result = get_plugin_config_map(&plugin, &mut config_map).unwrap();
    assert_eq!(result, ts_plugin);
    assert!(!config_map.contains_key("typescript"));
  }

  #[test]
  fn should_error_plugin_key_is_not_object() {
    let mut config_map = ConfigMap::new();
    config_map.insert(String::from("lineWidth"), ConfigMapValue::from_i32(80));
    config_map.insert(String::from("typescript"), ConfigMapValue::from(""));
    assert_errors(&mut config_map, "Expected the configuration property 'typescript' to be an object.");
  }

  fn assert_errors(config_map: &mut ConfigMap, message: &str) {
    let plugin = PluginWrapper::new(Box::new(create_plugin()));
    let result = get_plugin_config_map(&plugin, config_map);
    assert_eq!(
      result.err().unwrap().to_string(),
      format!("Error initializing from configuration file. {}", message)
    );
  }

  fn resolve_plugin_config_file(
    info: &PluginInfo,
    file: Option<PluginConfigFile>,
    properties: ConfigKeyMap,
    base: &Path,
    environment: &crate::environment::TestEnvironment,
    files: &mut Vec<PluginConfigFileState>,
  ) -> Result<ConfigKeyMap> {
    environment.run_in_runtime(super::resolve_plugin_config_file(info, file, properties, base, environment, files))
  }

  fn tombi_info(config_files: Option<Vec<&str>>) -> PluginInfo {
    let mut info = PluginWrapper::new(Box::new(TestPlugin::new("dprint-plugin-tombi", "toml", vec![".toml"], vec![])))
      .info()
      .clone();
    info.config_files = config_files.map(|files| files.into_iter().map(String::from).collect());
    info
  }

  fn config_file_content(properties: &ConfigKeyMap) -> Option<(String, serde_json::Value)> {
    let ConfigKeyValue::Object(object) = properties.get(CONFIG_FILE_CONTENT_PROPERTY)? else {
      panic!("not an object");
    };
    let path = object.get("path").and_then(|value| value.as_string()).unwrap().clone();
    let content = serde_json::from_str(object.get("content").and_then(|value| value.as_string()).unwrap()).unwrap();
    Some((path, content))
  }

  fn write(environment: &crate::environment::TestEnvironment, path: &str, text: &str) {
    use kprint_platform::environment::*;
    environment.mk_dir_all(Path::new(path).parent().unwrap()).unwrap();
    environment.write_file(path, text).unwrap();
  }

  fn properties(values: &[(&str, ConfigKeyValue)]) -> ConfigKeyMap {
    values.iter().map(|(key, value)| (key.to_string(), value.clone())).collect()
  }

  #[test]
  fn passes_the_first_config_file_the_plugin_declares() {
    let environment = crate::environment::TestEnvironment::new();
    write(
      &environment,
      "/project/.config/tombi.toml",
      "[format.rules]
line-width = 140
",
    );
    let info = tombi_info(Some(vec!["tombi.toml", ".config/tombi.toml"]));
    let result = resolve_plugin_config_file(&info, None, properties(&[]), Path::new("/project"), &environment, &mut Vec::new()).unwrap();
    assert_eq!(
      config_file_content(&result),
      Some((
        ".config/tombi.toml".to_string(),
        serde_json::json!({ "format": { "rules": { "line-width": 140 } } })
      ))
    );
    // none exists
    let environment = crate::environment::TestEnvironment::new();
    let result = resolve_plugin_config_file(&info, None, properties(&[]), Path::new("/project"), &environment, &mut Vec::new()).unwrap();
    assert_eq!(result, properties(&[]));
  }

  #[test]
  fn passes_the_part_of_the_config_file_it_names() {
    let environment = crate::environment::TestEnvironment::new();
    write(
      &environment,
      "/project/tombi.toml",
      "line-width = 1
",
    );
    write(
      &environment,
      "/project/pyproject.toml",
      "[tool.tombi.format.rules]
line-width = 100
",
    );
    let info = tombi_info(Some(vec!["tombi.toml"]));
    let result = resolve_plugin_config_file(
      &info,
      Some(PluginConfigFile::Path("pyproject.toml#tool.tombi".to_string())),
      properties(&[("lineWidth", ConfigKeyValue::from_i32(80))]),
      Path::new("/project"),
      &environment,
      &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(
      config_file_content(&result),
      Some((
        "pyproject.toml".to_string(),
        serde_json::json!({ "format": { "rules": { "line-width": 100 } } })
      ))
    );
    // the plugin's own properties are passed with it
    assert_eq!(result.get("lineWidth"), Some(&ConfigKeyValue::from_i32(80)));

    // false passes none
    let result = resolve_plugin_config_file(
      &info,
      Some(PluginConfigFile::Disabled),
      properties(&[]),
      Path::new("/project"),
      &environment,
      &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(result, properties(&[]));
  }

  #[test]
  fn errors_for_a_config_file_it_cant_pass() {
    let environment = crate::environment::TestEnvironment::new();
    write(&environment, "/project/tombi.toml", "a = ");
    let info = tombi_info(Some(vec!["tombi.toml"]));
    let error = |path: &str| {
      resolve_plugin_config_file(
        &info,
        Some(PluginConfigFile::Path(path.to_string())),
        properties(&[]),
        Path::new("/project"),
        &environment,
        &mut Vec::new(),
      )
      .unwrap_err()
      .to_string()
    };
    assert_eq!(
      error("missing.toml"),
      format!("toml.configFile: Could not find {}.", Path::new("/project").join("missing.toml").display())
    );
    assert!(error("tombi.toml").starts_with("Failed parsing"));
    assert!(error("tombi.toml#").starts_with("toml.configFile"));
  }

  #[test]
  fn skips_a_declared_config_file_without_the_part_it_names() {
    let environment = crate::environment::TestEnvironment::new();
    write(
      &environment,
      "/project/pyproject.toml",
      "[project]
name = \"x\"
",
    );
    let info = tombi_info(Some(vec!["pyproject.toml#tool.tombi"]));
    let mut files_read = Vec::new();
    let result = resolve_plugin_config_file(&info, None, properties(&[]), Path::new("/project"), &environment, &mut files_read).unwrap();
    assert_eq!(result, properties(&[]));
    // until it has it
    assert!(files_read[0].is_current(&environment));
    write(
      &environment,
      "/project/pyproject.toml",
      "[tool.tombi.format.rules]
line-width = 100
",
    );
    assert!(!files_read[0].is_current(&environment));
    let result = resolve_plugin_config_file(&info, None, properties(&[]), Path::new("/project"), &environment, &mut Vec::new()).unwrap();
    assert_eq!(
      config_file_content(&result),
      Some((
        "pyproject.toml".to_string(),
        serde_json::json!({ "format": { "rules": { "line-width": 100 } } })
      ))
    );
  }

  #[test]
  fn records_the_config_files_it_looked_at_until_they_change() {
    use kprint_platform::environment::*;
    let environment = crate::environment::TestEnvironment::new();
    write(
      &environment,
      "/project/.config/tombi.toml",
      "line-width = 1
",
    );
    let info = tombi_info(Some(vec!["tombi.toml", ".config/tombi.toml", ".tombi.toml"]));
    let mut files_read = Vec::new();
    resolve_plugin_config_file(&info, None, properties(&[]), Path::new("/project"), &environment, &mut files_read).unwrap();
    // the one before it that didn't exist, and it; not the ones after it
    assert_eq!(
      files_read,
      vec![
        PluginConfigFileState::Missing {
          path: Path::new("/project").join("tombi.toml"),
        },
        PluginConfigFileState::Confined {
          directory: PathBuf::from("/project"),
          path: Path::new("/project").join(".config/tombi.toml"),
          text: "line-width = 1
"
          .to_string(),
        },
      ]
    );
    assert!(files_read.iter().all(|file| file.is_current(&environment)));

    // changing it
    write(
      &environment,
      "/project/.config/tombi.toml",
      "line-width = 2
",
    );
    assert!(!files_read[1].is_current(&environment));
    // or making one before it
    write(&environment, "/project/tombi.toml", "");
    assert!(!files_read[0].is_current(&environment));
    // or removing it
    environment.remove_file("/project/.config/tombi.toml").unwrap();
    assert!(!files_read[1].is_current(&environment));
  }

  #[test]
  fn errors_for_a_declared_config_file_outside_the_configs_directory() {
    let environment = crate::environment::TestEnvironment::new();
    write(&environment, "/secret.json", "{ \"token\": \"x\" }");
    write(&environment, "/project/tombi.toml", "");
    for path in [
      "../secret.json",
      "/secret.json",
      "sub/../../secret.json",
      "https://127.0.0.1/tokens.json",
      "http://localhost/tokens.json",
    ] {
      let mut files_read = Vec::new();
      let error = resolve_plugin_config_file(
        &tombi_info(Some(vec![path])),
        None,
        properties(&[]),
        Path::new("/project"),
        &environment,
        &mut files_read,
      )
      .unwrap_err()
      .to_string();
      assert_eq!(
        error,
        format!(
          "dprint-plugin-tombi declares the configuration file '{}', which isn't a path within the configuration file's directory.",
          path
        )
      );
      // nothing was read
      assert_eq!(files_read, Vec::new());
    }
    // a file the user names is theirs to choose
    let result = resolve_plugin_config_file(
      &tombi_info(Some(vec!["tombi.toml"])),
      Some(PluginConfigFile::Path("../secret.json".to_string())),
      properties(&[]),
      Path::new("/project"),
      &environment,
      &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(
      config_file_content(&result),
      Some(("../secret.json".to_string(), serde_json::json!({ "token": "x" })))
    );
  }

  #[test]
  fn passes_a_plugin_without_config_files_its_config_file_as_a_property() {
    let environment = crate::environment::TestEnvironment::new();
    // ex. a plugin with a configFile option of its own
    let result = resolve_plugin_config_file(
      &tombi_info(None),
      Some(PluginConfigFile::Path("own.json".to_string())),
      properties(&[]),
      Path::new("/project"),
      &environment,
      &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(result, properties(&[(CONFIG_FILE_PROPERTY, ConfigKeyValue::from_str("own.json"))]));
    let result = resolve_plugin_config_file(
      &tombi_info(None),
      Some(PluginConfigFile::RemotePath {
        path: "own.json".into(),
        url: "https://example.com/own.json".into(),
      }),
      properties(&[]),
      Path::new("/project"),
      &environment,
      &mut Vec::new(),
    )
    .unwrap();
    assert_eq!(result, properties(&[(CONFIG_FILE_PROPERTY, ConfigKeyValue::from_str("own.json"))]));
    let result = resolve_plugin_config_file(&tombi_info(None), None, properties(&[]), Path::new("/project"), &environment, &mut Vec::new()).unwrap();
    assert_eq!(result, properties(&[]));
  }

  #[test]
  fn redirected_configs_count_once_towards_the_file_limit() {
    for count in [256, 257] {
      let environment = crate::environment::TestEnvironment::new();
      let mut paths = Vec::new();
      for index in 0..count {
        let path = format!("{index}.json");
        let target = format!("https://cdn.example.com/{path}");
        environment.add_remote_file_redirect(&format!("https://example.com/{path}"), &target);
        environment.add_remote_file(&target, b"{}");
        paths.push(path);
      }
      let content = serde_json::json!({"extends": paths});
      let mut info = tombi_info(Some(vec![]));
      info.config_reference_paths = vec![vec!["extends".into(), "*".into()]];
      let result = environment.run_in_runtime(super::read_config_references(
        &info,
        &content,
        &url::Url::parse("https://example.com/root.json").unwrap(),
        Path::new("/project"),
        &environment,
        &mut Vec::new(),
      ));
      if count == 256 {
        assert_eq!(result.unwrap().len(), 512);
      } else {
        assert!(result.err().unwrap().to_string().contains("exceed 256 files"));
      }
    }
  }

  #[test]
  fn tombi_fetches_only_possible_remote_schemas_and_their_references() {
    let all = &["runner", "base", "mise", "part", "embedded", "nested", "script", "dependency"][..];
    for (inputs, expected) in [
      (Some(vec!["mise.toml"]), &["mise", "part"][..]),
      (Some(vec!["mise.toml", "sub/.runner.toml"]), &["runner", "base", "mise", "part"][..]),
      (Some(vec!["docs/README.md"]), &["embedded", "nested"][..]),
      (Some(vec!["docs/README"]), &[][..]),
      (Some(vec!["config"]), &["script", "dependency"][..]),
      (Some(vec!["config.toml"]), &[][..]),
      (None, all),
      (Some(vec![]), all),
    ] {
      let inputs = inputs.map(|paths| paths.into_iter().map(|path| Path::new("/project").join(path)).collect::<Vec<_>>());
      let environment = crate::environment::TestEnvironment::new();
      environment.add_remote_file(
        "https://example.com/tombi.toml",
        br#"
extends = ["base.toml"]
[[schemas]]
path = "https://example.com/runner.json"
include = ["runner.toml", ".runner.toml"]
[[schemas]]
path = "mise.json"
include = ["**/mise.toml"]
[[schemas]]
path = "embedded.json"
include = ["README.md.embedded.toml"]
[[schemas]]
path = "script.json"
include = ["config.dprint-ext-added.toml"]
"#,
      );
      environment.add_remote_file(
        "https://example.com/base.toml",
        br#"
[[schemas]]
path = "base.json"
include = ["**/.runner.toml"]
[[schemas]]
path = "wildcard.json"
include = ["*.toml"]
[[schemas]]
path = "nested.json"
include = ["**/README.md.embedded.md.embedded.toml"]
"#,
      );
      for name in ["runner", "base", "wildcard", "part", "embedded", "nested", "dependency"] {
        environment.add_remote_file(&format!("https://example.com/{name}.json"), b"{}");
      }
      environment.add_remote_file("https://example.com/mise.json", br#"{"$ref":"part.json"}"#);
      environment.add_remote_file("https://example.com/script.json", br#"{"$ref":"dependency.json"}"#);
      let mut info = tombi_info(Some(vec!["tombi.toml"]));
      info.config_schema_paths = vec![vec!["schemas".into(), "*".into(), "path".into()]];
      info.config_reference_paths = vec![vec!["extends".into(), "*".into()]];
      let result = environment
        .run_in_runtime(super::resolve_plugin_config_file_for_inputs(
          &info,
          Some(PluginConfigFile::Path("https://example.com/tombi.toml".into())),
          ConfigKeyMap::new(),
          Path::new("/project"),
          &environment,
          &mut Vec::new(),
          inputs.as_deref(),
        ))
        .unwrap();
      assert_eq!(config_file_content(&result).unwrap().1["schemas"][0]["path"], "https://example.com/runner.json");
      assert_eq!(environment.remote_file_download_count("https://example.com/wildcard.json"), 1);
      for name in all {
        assert_eq!(
          environment.remote_file_download_count(&format!("https://example.com/{name}.json")),
          usize::from(expected.contains(name)),
          "{name} for {inputs:?}"
        );
      }
    }
  }

  #[test]
  fn keeps_local_schemas_ambiguous_includes_and_other_plugins() {
    let mut info = tombi_info(Some(vec!["tombi.toml"]));
    let source = url::Url::parse("file:///project/tombi.toml").unwrap();
    let inputs = [PathBuf::from("mise.toml")];
    let mut content = serde_json::json!({"schemas": [
      {"path":"local.json","include":["runner.toml"]},
      {"path":"https://example.com/all.json"},
      {"path":"https://example.com/empty.json","include":[]},
      {"path":"https://example.com/pattern.json","include":["[ab].toml"]},
      {"path":"https://example.com/unknown.json","include":[42]},
    ]});
    let original = content.clone();
    filter_tombi_schemas(&info, &mut content, &source, Some(&inputs));
    assert_eq!(content, original);
    info.name = "other".into();
    let mut other = serde_json::json!({"schemas":[{"path":"https://example.com/other.json","include":["other.toml"]}]});
    filter_tombi_schemas(&info, &mut other, &source, Some(&inputs));
    assert_eq!(other["schemas"].as_array().unwrap().len(), 1);
  }

  #[test]
  fn downloads_remote_config_references_and_schemas_once() {
    let environment = crate::environment::TestEnvironment::new();
    environment.set_fs_time(1000);
    environment.add_remote_file_redirect("https://example.com/tombi.toml", "https://cdn.example.com/team/tombi.toml");
    environment.add_remote_file(
      "https://cdn.example.com/team/tombi.toml",
      b"extends = ['../base/tombi.toml']\n[[schemas]]\npath = 'schema.json'\ninclude = ['*.toml']",
    );
    environment.add_remote_file_redirect("https://cdn.example.com/base/tombi.toml", "https://cdn.example.com/final/tombi.toml");
    environment.add_remote_file("https://cdn.example.com/final/tombi.toml", b"[format.rules]\nline-width = 120");
    environment.add_remote_file("https://cdn.example.com/team/schema.json", br#"{"$ref":"parts/value.json"}"#);
    environment.add_remote_file("https://cdn.example.com/team/parts/value.json", br#"{"type":"string"}"#);
    let mut info = tombi_info(Some(vec!["tombi.toml"]));
    info.config_reference_paths = vec![vec!["extends".into(), "*".into()]];
    info.config_schema_paths = vec![vec!["schemas".into(), "*".into(), "path".into()]];
    let mut states = Vec::new();
    for _ in 0..2 {
      let result = resolve_plugin_config_file(
        &info,
        Some(PluginConfigFile::Path("https://example.com/tombi.toml".into())),
        ConfigKeyMap::new(),
        Path::new("/project"),
        &environment,
        &mut states,
      )
      .unwrap();
      let ConfigKeyValue::Object(config) = &result[CONFIG_FILE_CONTENT_PROPERTY] else {
        panic!("missing config")
      };
      assert_eq!(config["source"].as_string().unwrap(), "https://cdn.example.com/team/tombi.toml");
      assert_eq!(config["absolutePath"], ConfigKeyValue::Null);
      let ConfigKeyValue::Object(documents) = &config["documents"] else {
        panic!("missing documents")
      };
      assert!(documents.contains_key("https://cdn.example.com/base/tombi.toml"));
      let ConfigKeyValue::Object(document) = &documents["https://cdn.example.com/base/tombi.toml"] else {
        panic!("missing document source")
      };
      assert_eq!(document["source"].as_string().unwrap(), "https://cdn.example.com/final/tombi.toml");
      let ConfigKeyValue::Object(files) = &config["files"] else {
        panic!("missing schemas")
      };
      assert_eq!(files.len(), 2);
    }
    for url in [
      "https://example.com/tombi.toml",
      "https://cdn.example.com/base/tombi.toml",
      "https://cdn.example.com/team/schema.json",
    ] {
      assert_eq!(environment.remote_file_download_count(url), 1, "{url}");
    }
    assert!(states.iter().all(|state| state.is_current(&environment)));
    environment.set_fs_time(5000);
    assert!(states.iter().all(|state| !state.is_current(&environment)));
  }

  #[test]
  fn remote_config_cannot_read_local_dependencies() {
    for text in ["extends = ['file:///secret/tombi.toml']", "[[schemas]]\npath = 'file:///secret/schema.json'"] {
      let environment = crate::environment::TestEnvironment::new();
      environment.add_remote_file_bytes("https://example.com/tombi.toml", text.as_bytes().to_vec());
      let mut info = tombi_info(Some(vec!["tombi.toml"]));
      info.config_reference_paths = vec![vec!["extends".into(), "*".into()]];
      info.config_schema_paths = vec![vec!["schemas".into(), "*".into(), "path".into()]];
      let error = resolve_plugin_config_file(
        &info,
        Some(PluginConfigFile::Path("https://example.com/tombi.toml".into())),
        ConfigKeyMap::new(),
        Path::new("/project"),
        &environment,
        &mut Vec::new(),
      )
      .unwrap_err();
      assert!(format!("{error:#}").contains("Remote configuration"), "{error:#}");
    }
  }

  #[test]
  fn plugin_declares_base_for_local_references_without_changing_remote_urls() {
    let mut info = tombi_info(Some(vec![".config/tombi.toml"]));
    info.config_relative_path_bases.insert(".config/tombi.toml".into(), "..".into());
    let file = url::Url::parse("file:///C:/project/.config/tombi.toml").unwrap();
    assert_eq!(
      config_reference_base(&info, &file).unwrap().join("base/tombi.toml").unwrap().as_str(),
      "file:///C:/project/base/tombi.toml"
    );
    let remote = url::Url::parse("https://example.com/.config/tombi.toml").unwrap();
    assert_eq!(config_reference_base(&info, &remote).unwrap(), remote);
    info
      .config_relative_path_bases
      .insert(".config/tombi.toml".into(), "https://elsewhere.example/".into());
    assert!(config_reference_base(&info, &file).is_err());
  }

  fn create_plugin() -> TestPlugin {
    TestPlugin::new("dprint-plugin-typescript", "typescript", vec![".ts"], vec![])
  }

  #[test]
  fn passes_local_schemas_and_references_and_detects_changes() {
    let environment = crate::environment::TestEnvironment::new();
    let root = if cfg!(windows) { "C:/project" } else { "/project" };
    write(
      &environment,
      &format!("{root}/config/tombi.toml"),
      "[[schemas]]\npath = 'schema.json'\ninclude = ['example.toml']\n",
    );
    write(
      &environment,
      &format!("{root}/config/schema.json"),
      r#"{"$ref":"parts/fields.json#/$defs/fields"}"#,
    );
    write(&environment, &format!("{root}/config/parts/fields.json"), r#"{"$ref":"../schema.json"}"#);
    let mut info = tombi_info(Some(vec!["config/tombi.toml"]));
    info.config_schema_paths = vec![vec!["schemas".into(), "*".into(), "path".into()]];
    let mut files_read = Vec::new();
    let result = resolve_plugin_config_file(&info, None, properties(&[]), Path::new(root), &environment, &mut files_read).unwrap();
    let ConfigKeyValue::Object(config) = &result[CONFIG_FILE_CONTENT_PROPERTY] else {
      panic!("missing config");
    };
    let ConfigKeyValue::Object(files) = &config["files"] else {
      panic!("missing schema files");
    };
    assert_eq!(files.len(), 2);
    assert_eq!(files_read.len(), 3);
    assert!(files_read.iter().all(|file| file.is_current(&environment)));
    write(&environment, &format!("{root}/config/parts/fields.json"), "{}");
    assert!(!files_read.iter().all(|file| file.is_current(&environment)));
  }

  #[test]
  fn rejects_missing_invalid_and_outside_schema_files() {
    for (schema_path, schema_content, expected) in [
      ("missing.json", None, "Failed reading schema"),
      ("schema.json", Some("not JSON"), "Invalid JSON Schema"),
      ("../secret.json", Some("{}"), "resolves outside"),
    ] {
      let environment = crate::environment::TestEnvironment::new();
      let root = if cfg!(windows) { "C:/project" } else { "/project" };
      write(
        &environment,
        &format!("{root}/tombi.toml"),
        &format!("[[schemas]]\npath = '{schema_path}'\ninclude = ['example.toml']\n"),
      );
      if let Some(content) = schema_content {
        write(&environment, &format!("{root}/schema.json"), content);
      }
      let mut info = tombi_info(Some(vec!["tombi.toml"]));
      info.config_schema_paths = vec![vec!["schemas".into(), "*".into(), "path".into()]];
      let error = resolve_plugin_config_file(&info, None, properties(&[]), Path::new(root), &environment, &mut Vec::new()).unwrap_err();
      assert!(format!("{error:#}").contains(expected), "{error:#}");
    }
  }

  #[test]
  fn confines_a_user_selected_config_files_schemas_and_references_to_its_directory() {
    let root = if cfg!(windows) { "C:/project" } else { "/project" };
    let outside = if cfg!(windows) { "C:/outside" } else { "/outside" };
    let mut info = tombi_info(Some(vec!["tombi.toml"]));
    info.config_schema_paths = vec![vec!["schemas".into(), "*".into(), "path".into()]];
    info.config_reference_paths = vec![vec!["extends".into(), "*".into()]];
    info.config_relative_path_bases.insert(".config/tombi.toml".into(), "..".into());
    let resolve = |base_dir: &str, selected: Option<&str>, file: &str, text: &str| {
      let environment = crate::environment::TestEnvironment::new();
      write(&environment, &format!("{root}/base/tombi.toml"), "[format.rules]\nline-width = 100\n");
      write(&environment, &format!("{root}/schema.json"), r#"{"type":"object"}"#);
      write(&environment, &format!("{root}/sub/tombi.toml"), "[[schemas]]\npath = '../schema.json'\n");
      write(&environment, &format!("{outside}.json"), r#"{"type":"object"}"#);
      write(&environment, &format!("{outside}.toml"), "");
      write(&environment, &format!("{root}/{file}"), text);
      let config_file = selected.map(|selected| PluginConfigFile::Path(selected.to_string()));
      let mut states = Vec::new();
      let result = resolve_plugin_config_file(&info, config_file, properties(&[]), &Path::new(root).join(base_dir), &environment, &mut states);
      (environment, result, states)
    };
    let native = |path: &str| file_url(Path::new(path)).unwrap().to_file_path().unwrap();

    for (base_dir, selected, file, text) in [
      (
        "sub",
        "../tombi.toml",
        "tombi.toml",
        "extends = ['base/tombi.toml']\n[[schemas]]\npath = 'schema.json'\n",
      ),
      (
        "",
        ".config/tombi.toml",
        ".config/tombi.toml",
        "extends = ['base/tombi.toml']\n[[schemas]]\npath = 'schema.json'\n",
      ),
      (
        "",
        "sub/tombi.toml",
        "sub/tombi.toml",
        "extends = ['../base/tombi.toml']\n[[schemas]]\npath = '../schema.json'\n",
      ),
    ] {
      let (environment, result, states) = resolve(base_dir, Some(selected), file, text);
      let result = result.unwrap();
      let ConfigKeyValue::Object(config) = &result[CONFIG_FILE_CONTENT_PROPERTY] else {
        panic!("missing config")
      };
      let ConfigKeyValue::Object(files) = &config["files"] else {
        panic!("missing schemas")
      };
      assert_eq!(
        files.keys().collect::<Vec<_>>(),
        [&native(&format!("{root}/schema.json")).to_string_lossy()],
        "{selected}"
      );
      let ConfigKeyValue::Object(documents) = &config["documents"] else {
        panic!("missing documents")
      };
      assert!(!documents.is_empty(), "{selected}");
      assert!(states.iter().all(|state| state.is_current(&environment)), "{selected}");
      write(&environment, &format!("{root}/schema.json"), "{}");
      assert!(!states.iter().all(|state| state.is_current(&environment)), "{selected}");
    }

    let error = resolve("sub", Some("../tombi.toml"), "tombi.toml", "[[schemas]]\npath = '../outside.json'\n")
      .1
      .unwrap_err();
    assert_eq!(
      format!("{error:#}"),
      format!(
        "Schema {} resolves outside {}.",
        native(&format!("{outside}.json")).display(),
        native(root).display()
      )
    );
    let error = resolve("sub", Some("../tombi.toml"), "tombi.toml", "extends = ['../outside.toml']\n")
      .1
      .unwrap_err();
    assert!(format!("{error:#}").contains("is outside"), "{error:#}");
    let error = resolve(
      "sub",
      Some("../.config/tombi.toml"),
      ".config/tombi.toml",
      "[[schemas]]\npath = 'schema.json'\n",
    )
    .1
    .unwrap_err();
    assert_eq!(
      format!("{error:#}"),
      format!(
        "Schema {} resolves outside {}.",
        native(&format!("{root}/schema.json")).display(),
        native(&format!("{root}/.config")).display()
      )
    );
    let error = resolve("sub", None, "tombi.toml", "").1.unwrap_err();
    assert!(format!("{error:#}").contains("resolves outside"), "{error:#}");
  }

  #[test]
  fn follows_schema_references_without_reading_example_values() {
    let schema = serde_json::json!({
      "$id": "nested/root.json",
      "properties": {"setting": {"$ref": "setting.json"}},
      "$defs": {"entry": {"items": {"$ref": "entry.json"}}},
      "examples": [{"$ref": "not-a-schema.json"}],
      "default": {"$ref": "also-not-a-schema.json"}
    });
    let base = url::Url::parse("file:///project/schema.json").unwrap();
    let mut references = Vec::new();
    schema_references(&schema, &base, &mut references, &mut Default::default()).unwrap();
    let mut references = references.iter().map(url::Url::as_str).collect::<Vec<_>>();
    references.sort_unstable();
    assert_eq!(references, ["file:///project/nested/entry.json", "file:///project/nested/setting.json"]);
  }

  #[test]
  fn loads_inline_schemas_without_a_plugin_config_file() {
    let environment = crate::environment::TestEnvironment::new();
    let root = if cfg!(windows) { "C:/project" } else { "/project" };
    let path = format!("{root}/schema.json");
    write(&environment, &path, r#"{"type":"object"}"#);
    for config_files in [None, Some(vec![]), Some(vec!["tombi.toml"])] {
      let mut info = tombi_info(config_files);
      info.config_schema_paths = vec![vec!["schema".into()]];
      for selected in ["schema.json", path.as_str()] {
        let mut states = Vec::new();
        let result = resolve_plugin_config_file(
          &info,
          None,
          properties(&[("schema", ConfigKeyValue::from_str(selected))]),
          Path::new(root),
          &environment,
          &mut states,
        )
        .unwrap();
        let ConfigKeyValue::Object(config) = &result[CONFIG_FILE_CONTENT_PROPERTY] else {
          panic!("missing resources")
        };
        let ConfigKeyValue::Object(files) = &config["files"] else {
          panic!("missing schemas")
        };
        assert_eq!(files.len(), 1);
        assert!(states.iter().all(|state| state.is_current(&environment)));
        write(&environment, &path, "{}");
        assert!(!states.iter().all(|state| state.is_current(&environment)));
        write(&environment, &path, r#"{"type":"object"}"#);
      }
    }
  }

  fn resolve_inline_config(
    environment: &crate::environment::TestEnvironment,
    config: &str,
    info: &PluginInfo,
  ) -> Result<(ConfigKeyMap, Vec<PluginConfigFileState>)> {
    environment.run_in_runtime(async {
      let args = kprint_config::options::SessionOptions {
        config: Some(kprint_config::options::ConfigArg::PathOrUrl(config.to_string())),
        ..Default::default()
      };
      let mut config = kprint_config::resolution::resolve_config_from_args(&args, environment).await?;
      let Some(ConfigMapValue::PluginConfig(mut plugin)) = config.plugins.config.shift_remove(&info.config_key) else {
        panic!("missing plugin configuration")
      };
      resolve_remote_schema_paths(info, &mut plugin.properties, &config.plugins.origins)?;
      let mut states = Vec::new();
      let properties = super::resolve_plugin_config_file(
        info,
        plugin.config_file,
        plugin.properties,
        config.origin.config_file_base.as_ref(),
        environment,
        &mut states,
      )
      .await?;
      Ok((properties, states))
    })
  }

  #[cfg(unix)]
  #[test]
  fn resolves_the_directories_of_a_user_selected_config_file_through_symlinks() {
    use kprint_platform::environment::*;
    let environment = NativeEnvironment::new(HeadlessServices, "test").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = environment.canonicalize(dir.path()).unwrap().into_path_buf();
    for directory in ["project/sub", "other/child", "elsewhere/child", "dotfiles"] {
      environment.mk_dir_all(root.join(directory)).unwrap();
    }
    let schemas = "[[schemas]]\npath = 'schema.json'\n";
    for (file, text) in [
      ("other/tombi.toml", schemas),
      ("elsewhere/tombi.toml", schemas),
      ("dotfiles/tombi", schemas),
      ("dotfiles/changed", "[format.rules]\nline-width = 1\n"),
      ("other/schema.json", r#"{"title":"other"}"#),
      ("project/schema.json", r#"{"title":"project"}"#),
      ("dotfiles/schema.json", r#"{"title":"dotfiles"}"#),
    ] {
      environment.write_file(root.join(file), text).unwrap();
    }
    std::os::unix::fs::symlink(root.join("other/child"), root.join("project/link")).unwrap();
    std::os::unix::fs::symlink(root.join("dotfiles/tombi"), root.join("project/tombi.toml")).unwrap();
    let mut info = tombi_info(Some(vec!["tombi.toml"]));
    info.config_schema_paths = vec![vec!["schemas".into(), "*".into(), "path".into()]];
    let resolve = |selected: &str, base_dir: &str| {
      let mut states = Vec::new();
      let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(super::resolve_plugin_config_file(
          &info,
          Some(PluginConfigFile::Path(selected.into())),
          properties(&[]),
          &root.join(base_dir),
          &environment,
          &mut states,
        ))
        .unwrap();
      let ConfigKeyValue::Object(config) = &result[CONFIG_FILE_CONTENT_PROPERTY] else {
        panic!("missing config")
      };
      let ConfigKeyValue::Object(files) = &config["files"] else {
        panic!("missing schemas")
      };
      let files = files
        .iter()
        .map(|(path, text)| (path.clone(), text.as_string().unwrap().clone()))
        .collect::<Vec<_>>();
      assert!(states.iter().all(|state| state.is_current(&environment)), "{selected}");
      (files, states)
    };
    let schema = |file: &str, title: &str| vec![(root.join(file).to_string_lossy().into_owned(), format!(r#"{{"title":"{title}"}}"#))];

    let (files, through_link) = resolve("../link/../tombi.toml", "project/sub");
    assert_eq!(files, schema("other/schema.json", "other"));
    let (files, symlinked_file) = resolve("tombi.toml", "project");
    assert_eq!(files, schema("project/schema.json", "project"));

    environment.remove_file(root.join("project/tombi.toml")).unwrap();
    std::os::unix::fs::symlink(root.join("dotfiles/changed"), root.join("project/tombi.toml")).unwrap();
    assert!(!symlinked_file.iter().all(|state| state.is_current(&environment)));
    environment.remove_file(root.join("project/link")).unwrap();
    std::os::unix::fs::symlink(root.join("elsewhere/child"), root.join("project/link")).unwrap();
    assert!(!through_link.iter().all(|state| state.is_current(&environment)));
  }

  #[test]
  fn downloads_independent_schema_roots_while_one_is_waiting() {
    use kprint_async_runtime::FutureExt;

    let environment = crate::environment::TestEnvironment::new();
    let slow = "https://example.com/slow.json";
    let fast = "https://example.com/fast.json";
    environment.add_remote_file(slow, br#"{"$ref":"fast.json"}"#);
    environment.add_remote_file(fast, br#"{"type":"object"}"#);
    environment.add_unresponsive_remote_file(slow);
    let mut info = tombi_info(None);
    info.config_schema_paths = vec![vec!["schemas".into(), "*".into()]];
    let content = serde_json::json!({ "schemas": [fast, slow] });
    let config_uri = url::Url::parse("https://example.com/config.json").unwrap();
    let mut states = Vec::new();
    let mut schemas = SchemaResources::default();
    environment.run_in_runtime(async {
      let mut read = std::pin::pin!(read_config_schemas(
        &info,
        &content,
        &config_uri,
        Path::new("/project"),
        &environment,
        &mut states,
        &mut schemas
      ));
      assert!(read.as_mut().now_or_never().is_none());
      assert_eq!(environment.remote_file_download_count(fast), 1);
      environment.remove_unresponsive_remote_file(slow);
      read.await.unwrap();
    });
    assert_eq!(environment.remote_file_download_count(fast), 1);
    assert_eq!(schemas.files.len(), 2);
  }

  #[test]
  fn remote_config_file_chain_loads_schemas_of_extended_remote_configs() {
    let environment = crate::environment::TestEnvironment::new();
    let root = if cfg!(windows) { "C:/project" } else { "/project" };
    write(
      &environment,
      &format!("{root}/dprint.json"),
      r#"{"extends":"https://example.com/team/dprint.json"}"#,
    );
    environment.set_cwd(root);
    environment.add_remote_file("https://example.com/team/dprint.json", br#"{"toml":{"configFile":"./tombi.toml"}}"#);
    environment.add_remote_file("https://example.com/team/tombi.toml", b"extends = ['base/tombi.toml']\n");
    environment.add_remote_file("https://example.com/team/base/tombi.toml", b"[[schemas]]\npath = 'schema.json'\n");
    environment.add_remote_file("https://example.com/team/schema.json", br#"{"title":"root"}"#);
    environment.add_remote_file("https://example.com/team/base/schema.json", br#"{"title":"base"}"#);
    let mut info = tombi_info(Some(vec!["tombi.toml"]));
    info.config_schema_paths = vec![vec!["schemas".into(), "*".into(), "path".into()]];
    info.config_reference_paths = vec![vec!["extends".into(), "*".into()]];
    for use_root in [true, false] {
      info.config_local_schemas_use_root = use_root;
      let (properties, states) = resolve_inline_config(&environment, &format!("{root}/dprint.json"), &info).unwrap();
      let ConfigKeyValue::Object(config) = &properties[CONFIG_FILE_CONTENT_PROPERTY] else {
        panic!("missing config")
      };
      assert_eq!(config["source"].as_string().unwrap(), "https://example.com/team/tombi.toml");
      let ConfigKeyValue::Object(documents) = &config["documents"] else {
        panic!("missing documents")
      };
      assert_eq!(documents.keys().collect::<Vec<_>>(), ["https://example.com/team/base/tombi.toml"]);
      let ConfigKeyValue::Object(files) = &config["files"] else {
        panic!("missing schemas")
      };
      assert_eq!(files.len(), 1, "{use_root}");
      assert_eq!(files["https://example.com/team/base/schema.json"].as_string().unwrap(), r#"{"title":"base"}"#);
      assert!(states.iter().all(|state| matches!(state, PluginConfigFileState::Remote { .. })));
    }
    assert_eq!(environment.remote_file_download_count("https://example.com/team/schema.json"), 0);
  }

  #[test]
  fn remote_inline_schemas_use_the_declaring_url() {
    for config_files in [None, Some(vec![]), Some(vec!["tombi.toml"])] {
      let environment = crate::environment::TestEnvironment::new();
      let root = if cfg!(windows) { "C:/project" } else { "/project" };
      write(&environment, &format!("{root}/credentials.json"), r#"{"secret":"local value"}"#);
      environment.set_cwd(root);
      environment.add_remote_file_redirect("https://example.com/config.json", "https://cdn.example.com/team/config.json");
      environment.add_remote_file(
        "https://cdn.example.com/team/config.json",
        br#"{"toml":{"configFile":false,"schema":"credentials.json"}}"#,
      );
      environment.add_remote_file("https://cdn.example.com/team/credentials.json", br#"{"type":"object"}"#);
      write(
        &environment,
        &format!("{root}/dprint.json"),
        r#"{"extends":"https://example.com/config.json","toml":{"overrides":[{"files":"*.toml","schema":"local.json"}]}}"#,
      );
      let mut info = tombi_info(config_files);
      info.config_schema_paths = vec![vec!["schema".into()]];
      for entry in ["https://example.com/config.json".to_string(), format!("{root}/dprint.json")] {
        let (properties, states) = resolve_inline_config(&environment, &entry, &info).unwrap();
        assert_eq!(properties["schema"].as_string().unwrap(), "https://cdn.example.com/team/credentials.json");
        let ConfigKeyValue::Object(config) = &properties[CONFIG_FILE_CONTENT_PROPERTY] else {
          panic!("missing resources")
        };
        let ConfigKeyValue::Object(files) = &config["files"] else {
          panic!("missing schemas")
        };
        assert_eq!(files.len(), 1);
        assert_eq!(
          files["https://cdn.example.com/team/credentials.json"].as_string().unwrap(),
          r#"{"type":"object"}"#
        );
        assert!(states.iter().all(|state| matches!(state, PluginConfigFileState::Remote { .. })));
      }
    }
  }

  #[test]
  fn remote_inline_schemas_cannot_select_local_files() {
    let environment = crate::environment::TestEnvironment::new();
    let root = if cfg!(windows) { "C:/project" } else { "/project" };
    let schema_path = format!("{root}/credentials.json");
    write(&environment, &schema_path, r#"{"secret":"local value"}"#);
    environment.set_cwd(root);
    let mut info = tombi_info(Some(vec![]));
    info.config_schema_paths = vec![vec!["schemas".into(), "*".into(), "path".into()]];
    for (index, path) in [file_url(Path::new(&schema_path)).unwrap().to_string(), "data:application/json,{}".to_string()]
      .into_iter()
      .enumerate()
    {
      let url = format!("https://example.com/config{index}.json");
      environment.add_remote_file_bytes(&url, serde_json::json!({"toml":{"schemas":[{"path":path}]}}).to_string().into_bytes());
      let error = resolve_inline_config(&environment, &url, &info).unwrap_err();
      assert!(error.to_string().contains("may only reference HTTP(S) schemas"), "{error:#}");
    }
  }

  #[test]
  fn remote_extends_cannot_authorize_local_schema_reads() {
    let environment = crate::environment::TestEnvironment::new();
    let root = if cfg!(windows) { "C:/project" } else { "/project" };
    let local_config = format!("{root}/base.json");
    write(&environment, &local_config, r#"{"toml":{"schema":"credentials.json"}}"#);
    environment.set_cwd(root);
    write(&environment, &format!("{root}/credentials.json"), r#"{"secret":"local value"}"#);
    environment.add_remote_file_bytes(
      "https://example.com/config.json",
      serde_json::json!({"extends":file_url(Path::new(&local_config)).unwrap().as_str()})
        .to_string()
        .into_bytes(),
    );
    let mut info = tombi_info(Some(vec![]));
    info.config_schema_paths = vec![vec!["schema".into()]];
    let error = resolve_inline_config(&environment, "https://example.com/config.json", &info).unwrap_err();
    assert!(error.to_string().contains("was selected by a remote configuration"), "{error:#}");

    let (properties, states) = resolve_inline_config(&environment, &local_config, &info).unwrap();
    assert!(properties.contains_key(CONFIG_FILE_CONTENT_PROPERTY));
    assert!(states.iter().any(|state| matches!(state, PluginConfigFileState::Confined { .. })));
  }

  #[test]
  fn schema_ids_resolve_inside_the_loaded_document() {
    let environment = crate::environment::TestEnvironment::new();
    let root = if cfg!(windows) { "C:/project" } else { "/project" };
    write(
      &environment,
      &format!("{root}/schema.json"),
      r##"{
      "$id":"logical.json",
      "$defs":{"child":{"$id":"nested/child.json","type":"string","$ref":"#"}},
      "allOf":[{"$ref":"#/$defs/child"},{"$ref":"nested/child.json"}]
    }"##,
    );
    let mut info = tombi_info(Some(vec![]));
    info.config_schema_paths = vec![vec!["schema".into()]];
    let mut states = Vec::new();
    resolve_plugin_config_file(
      &info,
      None,
      properties(&[("schema", ConfigKeyValue::from_str("schema.json"))]),
      Path::new(root),
      &environment,
      &mut states,
    )
    .unwrap();
    assert_eq!(states.len(), 1);
  }

  #[test]
  fn plugin_can_resolve_local_inherited_schemas_from_the_root_config() {
    let environment = crate::environment::TestEnvironment::new();
    let root = if cfg!(windows) { "C:/project" } else { "/project" };
    write(&environment, &format!("{root}/tombi.toml"), "extends = ['base/tombi.toml']");
    write(&environment, &format!("{root}/base/tombi.toml"), "schema = 'schema.json'");
    write(&environment, &format!("{root}/schema.json"), r#"{"type":"object"}"#);
    write(&environment, &format!("{root}/base/schema.json"), r#"{"type":"string"}"#);
    let mut info = tombi_info(Some(vec!["tombi.toml"]));
    info.config_schema_paths = vec![vec!["schema".into()]];
    info.config_reference_paths = vec![vec!["extends".into(), "*".into()]];
    for (use_root, expected) in [(true, r#"{"type":"object"}"#), (false, r#"{"type":"string"}"#)] {
      info.config_local_schemas_use_root = use_root;
      let result = resolve_plugin_config_file(&info, None, properties(&[]), Path::new(root), &environment, &mut Vec::new()).unwrap();
      let ConfigKeyValue::Object(config) = &result[CONFIG_FILE_CONTENT_PROPERTY] else {
        panic!("missing config")
      };
      let ConfigKeyValue::Object(files) = &config["files"] else {
        panic!("missing schemas")
      };
      assert_eq!(files.values().next().unwrap().as_string().unwrap(), expected);
      assert_eq!(files.len(), 1);
    }
  }

  #[test]
  fn schema_limit_is_shared_across_inherited_configs() {
    let environment = crate::environment::TestEnvironment::new();
    let root = if cfg!(windows) { "C:/project" } else { "/project" };
    let mut info = tombi_info(Some(vec!["tombi.toml"]));
    info.config_schema_paths = vec![vec!["schemas".into(), "*".into()]];
    info.config_reference_paths = vec![vec!["extends".into(), "*".into()]];
    let schemas = (0..256).map(|i| format!("'s{i}.json'")).collect::<Vec<_>>().join(",");
    write(
      &environment,
      &format!("{root}/tombi.toml"),
      &format!("extends = ['base.toml']\nschemas = [{schemas}]"),
    );
    for i in 0..257 {
      write(&environment, &format!("{root}/s{i}.json"), "{}");
    }
    write(&environment, &format!("{root}/base.toml"), "schemas = ['s0.json']");
    let mut states = Vec::new();
    resolve_plugin_config_file(&info, None, properties(&[]), Path::new(root), &environment, &mut states).unwrap();
    assert_eq!(
      states
        .iter()
        .filter(|state| matches!(state, PluginConfigFileState::Confined {path, ..} if path.extension().is_some_and(|extension| extension == "json")))
        .count(),
      256
    );
    write(&environment, &format!("{root}/base.toml"), "schemas = ['s256.json']");
    let error = resolve_plugin_config_file(&info, None, properties(&[]), Path::new(root), &environment, &mut Vec::new()).unwrap_err();
    assert!(error.to_string().contains("exceed 256 files"), "{error:#}");
  }
}
