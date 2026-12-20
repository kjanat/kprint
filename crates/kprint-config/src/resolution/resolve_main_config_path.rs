use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use deno_terminal::colors;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use crate::arg_parser::ConfigArg;
use crate::environment::CanonicalizedPathBuf;
use crate::environment::ConfigEnvironment as Environment;
use crate::environment::PathKind;
use crate::options::ConfigOptions;
use crate::utils::PathSource;
use crate::utils::ResolvedFilePathWithText;
use crate::utils::ResolvedFilePathWithTextRef;
use crate::utils::resolve_url_or_file_path_to_path_source;
use kprint_discovery::ConfigDiscovery;

/// The names of configuration files, in order of preference: kprint's before
/// dprint's, and for each the TOML ones before the JSON ones.
pub use kprint_discovery::POSSIBLE_CONFIG_FILE_NAMES;

/// The names of global configuration files, in order of preference.
pub const GLOBAL_CONFIG_FILE_NAMES: [&str; 6] = ["kprint.toml", "kprint.jsonc", "kprint.json", "dprint.toml", "dprint.jsonc", "dprint.json"];

#[derive(Debug)]
pub struct ResolvedConfigPathWithText {
  pub reload: bool,
  pub source: PathSource,
  pub is_first_download: bool,
  pub content: String,
  pub base_path: CanonicalizedPathBuf,
  pub is_global_config: bool,
}

impl ResolvedConfigPathWithText {
  pub fn as_file_path_with_text_ref(&self) -> ResolvedFilePathWithTextRef<'_> {
    ResolvedFilePathWithTextRef {
      content: &self.content,
      source: &self.source,
    }
  }
}

pub async fn resolve_main_config_path_and_bytes<TEnvironment: Environment>(
  args: &dyn ConfigOptions,
  environment: &TEnvironment,
) -> Result<Option<ResolvedConfigPathWithText>> {
  fn get_default_paths(args: &dyn ConfigOptions, environment: &impl Environment) -> Result<Option<ResolvedConfigPathWithText>> {
    let start_search_dir = get_start_search_directory(args, environment)?;
    let start_search_dir = if kprint_discovery::is_project_config_dir(start_search_dir.as_ref(), environment) {
      start_search_dir.parent().unwrap()
    } else {
      start_search_dir
    };
    let maybe_config_file = get_config_file_in_dir(&start_search_dir, environment)?;

    if let Some((path, content)) = maybe_config_file {
      let path = environment.canonicalize(path)?;
      Ok(Some(ResolvedConfigPathWithText {
        reload: false,
        source: PathSource::new_local(path),
        is_first_download: false,
        content,
        base_path: start_search_dir,
        is_global_config: false,
      }))
    } else {
      get_default_config_file_in_ancestor_directories(environment, start_search_dir.as_ref())
    }
  }

  fn get_start_search_directory(args: &dyn ConfigOptions, environment: &impl Environment) -> std::io::Result<CanonicalizedPathBuf> {
    if let Some(file_name_or_path) = args.stdin_file_path() {
      // When formatting via stdin, resolve the config file based on the
      // file path provided to the command. This is done for people who
      // format files in their editor.
      if environment.is_absolute_path(file_name_or_path)
        && let Some(parent) = PathBuf::from(file_name_or_path).parent()
      {
        return environment.canonicalize(parent);
      }
    }

    Ok(environment.cwd())
  }

  let config_discovery = args.config_discovery(environment);
  let mut result = if let Some(config) = &args.config() {
    let base_path = environment.cwd();
    let resolved_file = match config {
      ConfigArg::Text(_) => read_config_arg(config, &base_path, args, environment).await?,
      // a value that opens like a json object but was resolved as a path is
      // rarely what was meant, so say so rather than only naming the path
      ConfigArg::PathOrUrl(value) => read_config_arg(config, &base_path, args, environment)
        .await
        .map_err(|err| add_config_text_hint(err, value))?,
    };
    Ok(Some(ResolvedConfigPathWithText {
      reload: false,
      content: resolved_file.content,
      source: resolved_file.source,
      is_first_download: resolved_file.is_first_download,
      base_path,
      is_global_config: false,
    }))
  } else if matches!(config_discovery, ConfigDiscovery::Global) {
    resolve_global_config_path_or_error(environment).map(Some)
  } else if config_discovery.traverse_ancestors()
    && let Some(path) = get_default_paths(args, environment)?
  {
    Ok(Some(path))
  } else if matches!(config_discovery, ConfigDiscovery::Default)
    && args.plugins().is_empty()
    && let ResolveGlobalConfigPathResult::Found(path) = resolve_global_config_path_and_text_detail(environment)?
  {
    Ok(Some(path))
  } else {
    Ok(None)
  }?;
  if let Some(config) = &mut result {
    config.reload = args.reload_config();
    if let Some(dir) = config.source.maybe_local_path().and_then(|path| path.parent())
      && kprint_discovery::is_project_config_dir(dir.as_ref(), environment)
    {
      config.base_path = dir.parent().unwrap();
    }
  }
  Ok(result)
}

async fn read_config_arg<TEnvironment: Environment>(
  config: &ConfigArg,
  base_path: &CanonicalizedPathBuf,
  args: &dyn ConfigOptions,
  environment: &TEnvironment,
) -> Result<ResolvedFilePathWithText> {
  // work out where the configuration comes from before reading any of it:
  // reading a pipe blocks until it's written to, so a sub command that can't
  // accept one has to turn it away first
  let config_source = resolve_config_arg_source(config, base_path, environment)?;
  if let Some(display) = config_source.virtual_display()
    && args.requires_config_file()
  {
    bail!("{}", config_needs_file_message(display));
  }

  Ok(match config_source {
    ConfigArgSource::Text { text, display } => ResolvedFilePathWithText {
      content: text,
      source: virtual_config_source(base_path, &display),
      is_first_download: false,
    },
    ConfigArgSource::Stream { path, display } => {
      log_debug!(environment, "Reading the config from a stream at {}", display);
      let bytes = environment.read_file_bytes(&path)?;
      let content = String::from_utf8(bytes).with_context(|| format!("Failed converting '{}' to string.", display))?;
      ResolvedFilePathWithText {
        content,
        source: virtual_config_source(base_path, &display),
        is_first_download: false,
      }
    }
    ConfigArgSource::File(path_source) => crate::utils::resolve_path_source_to_file_with_cache_mode(
      path_source,
      environment,
      if args.reload_config() {
        crate::utils::RemoteCacheMode::Reload
      } else {
        crate::utils::RemoteCacheMode::Use
      },
    )
    .await?
    .into_text()?,
  })
}

/// Told to a sub command that was handed configuration it can't use.
pub fn config_needs_file_message(display: &str) -> String {
  format!(
    concat!(
      "Cannot use the configuration provided by --config ({}) with this sub command because it needs a configuration ",
      "file it can read again or write back to. Specify a file path instead (ex. --config dprint.json)."
    ),
    display,
  )
}

/// Explains the text heuristic when a value that opens like a json object was
/// resolved as a path and didn't work out.
fn add_config_text_hint(err: anyhow::Error, config: &str) -> anyhow::Error {
  if !config.trim_start().starts_with('{') {
    return err;
  }
  anyhow::anyhow!(
    concat!(
      "{:#}\n\nThe --config value is only read as the configuration itself when it starts with `{{` and ends with ",
      "`}}`. Use --config - to read the configuration from stdin instead."
    ),
    err,
  )
}

/// Where the configuration named by `--config` is going to come from, worked
/// out before any of it is read.
enum ConfigArgSource {
  /// Text provided inline or already read from stdin.
  Text { text: String, display: String },
  /// A regular file or a url, read the usual way.
  File(PathSource),
  /// A pipe: a fifo, or something like the `/dev/fd/63` of a `<(...)` process
  /// substitution that can be read but not canonicalized.
  Stream { path: PathBuf, display: String },
}

impl ConfigArgSource {
  /// How to describe the configuration when it didn't come from a file dprint
  /// could also write back to, or `None` when it did.
  fn virtual_display(&self) -> Option<&str> {
    match self {
      ConfigArgSource::Text { display, .. } | ConfigArgSource::Stream { display, .. } => Some(display),
      ConfigArgSource::File(_) => None,
    }
  }
}

fn resolve_config_arg_source(config: &ConfigArg, cwd: &CanonicalizedPathBuf, environment: &impl Environment) -> Result<ConfigArgSource> {
  let config = match config {
    ConfigArg::Text(config) => {
      return Ok(ConfigArgSource::Text {
        text: config.text.clone(),
        display: config.origin.clone(),
      });
    }
    ConfigArg::PathOrUrl(config) => config,
  };

  match resolve_url_or_file_path_to_path_source(config, &PathSource::new_local(cwd.clone()), environment) {
    Ok(path_source) => Ok(match path_source.maybe_local_path() {
      // a fifo has an ordinary path that canonicalizes, but its text came from
      // whatever wrote to it rather than from that directory
      Some(path) if is_stream_path(environment, path.as_ref()) => ConfigArgSource::Stream {
        display: path.display().to_string(),
        path: path.as_ref().to_path_buf(),
      },
      _ => ConfigArgSource::File(path_source),
    }),
    // a pipe with no path of its own (the `/dev/fd/63` of a process substitution)
    // can be stat'd and read, but not canonicalized. A regular file that can't
    // be canonicalized (ex. on an unusual file system) isn't a stream though,
    // so it keeps the error rather than losing its directory
    Err(err) => match resolve_uncanonicalized_local_path(config, cwd, environment) {
      Some(path) if is_stream_path(environment, &path) => Ok(ConfigArgSource::Stream {
        display: path.display().to_string(),
        path,
      }),
      _ => Err(err),
    },
  }
}

/// Whether the path names something to read as a stream rather than an ordinary
/// file. A directory isn't a regular file either, but it isn't a stream: it
/// should keep failing on the read the way it always has.
pub fn is_stream_path(environment: &impl crate::environment::FileSystemEnvironment, path: &Path) -> bool {
  environment.path_exists(path) && !environment.path_is_file(path) && !matches!(environment.path_kind(path), Some(PathKind::Dir))
}

/// The source used for configuration text that didn't come from a file
/// dprint opened by path (provided inline, on stdin, or through a pipe).
///
/// There's no configuration directory in that case, so relative paths within
/// the configuration (`extends`, plugin paths and `${configDir}`) resolve
/// against the current working directory, as if the configuration were a
/// file sitting in it.
fn virtual_config_source(cwd: &CanonicalizedPathBuf, origin: &str) -> PathSource {
  PathSource::new_local_virtual(cwd.join_panic_relative(VIRTUAL_CONFIG_FILE_NAME), origin.to_string())
}

/// A name that can't collide with a real configuration file in the directory,
/// since nothing should read or write it.
const VIRTUAL_CONFIG_FILE_NAME: &str = "<config>";

/// Makes a local `--config` value absolute without canonicalizing it, or
/// `None` when it doesn't name a local path at all.
pub fn resolve_uncanonicalized_local_path(config: &str, cwd: &CanonicalizedPathBuf, environment: &impl Environment) -> Option<PathBuf> {
  if let Some(rest) = config.strip_prefix("~/") {
    return Some(environment.get_home_dir()?.join(rest));
  }
  if let Ok(url) = url::Url::parse(config) {
    // a single letter scheme is a Windows drive rather than a url (ex. `C:/config.json`)
    if url.scheme().len() > 1 {
      return if url.scheme() == "file" { url.to_file_path().ok() } else { None };
    }
  }
  Some(cwd.join(config))
}

fn resolve_global_config_path_or_error(environment: &impl Environment) -> Result<ResolvedConfigPathWithText> {
  match resolve_global_config_path_and_text_detail(environment)? {
    ResolveGlobalConfigPathResult::Found(resolved_config_path) => Ok(resolved_config_path),
    ResolveGlobalConfigPathResult::NotFound => anyhow::bail!("Could not find a global configuration file. Create one with `kprint init --global`"),
    ResolveGlobalConfigPathResult::FailedResolvingSystemDir(err) => Err(anyhow::Error::from(err).context(concat!(
      "Could not find system config directory. ",
      "Maybe specify the KPRINT_CONFIG_DIR environment ",
      "variable to say where to store the global dprint configuration file."
    ))),
  }
}

pub fn resolve_global_config_path_and_text(environment: &impl Environment) -> std::io::Result<Option<ResolvedConfigPathWithText>> {
  match resolve_global_config_path_and_text_detail(environment)? {
    ResolveGlobalConfigPathResult::Found(resolved_config_text) => Ok(Some(resolved_config_text)),
    ResolveGlobalConfigPathResult::NotFound | ResolveGlobalConfigPathResult::FailedResolvingSystemDir { .. } => Ok(None),
  }
}

enum ResolveGlobalConfigPathResult {
  Found(ResolvedConfigPathWithText),
  NotFound,
  FailedResolvingSystemDir(std::io::Error),
}

fn resolve_global_config_path_and_text_detail(environment: &impl Environment) -> std::io::Result<ResolveGlobalConfigPathResult> {
  let global_folder = match resolve_global_config_dir(environment) {
    Ok(dir) => dir,
    Err(err) => return Ok(ResolveGlobalConfigPathResult::FailedResolvingSystemDir(err)),
  };
  for name in GLOBAL_CONFIG_FILE_NAMES {
    let file_path = global_folder.join_panic_relative(name);
    if let Some(content) = environment.maybe_read_file(&file_path)? {
      return Ok(ResolveGlobalConfigPathResult::Found(ResolvedConfigPathWithText {
        reload: false,
        source: PathSource::new_local(file_path),
        is_first_download: false,
        content,
        base_path: environment.cwd(),
        is_global_config: true,
      }));
    }
  }
  Ok(ResolveGlobalConfigPathResult::NotFound)
}

pub fn resolve_global_config_dir(environment: &impl Environment) -> std::io::Result<CanonicalizedPathBuf> {
  if let Some(folder) = resolve_env_var_folder(environment, "KPRINT_CONFIG_DIR")
    && let Ok(folder) = resolve_or_create_folder(environment, &folder).inspect_err(|err| {
      log_warn!(
        environment,
        "{} Could not resolve KPRINT_CONFIG_DIR value '{}'. Falling back to system configuration directory.",
        colors::yellow("Warning"),
        folder.display(),
      );
      log_debug!(environment, "Reason: {:#}", err);
    })
  {
    Ok(folder)
  } else {
    match resolve_system_config_dir(environment) {
      Some(dir) => resolve_or_create_folder(environment, dir.join("dprint")),
      None => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "Could not find system config directory.")),
    }
  }
}

pub fn resolve_global_config_dir_path(environment: &impl Environment) -> Option<PathBuf> {
  resolve_env_var_folder(environment, "KPRINT_CONFIG_DIR")
    .map(PathBuf::from)
    .or_else(|| resolve_system_config_dir(environment).map(|dir| dir.join("dprint")))
}

fn resolve_system_config_dir(environment: &impl Environment) -> Option<PathBuf> {
  if environment.os() == "macos" {
    resolve_mac_system_config_dir(environment)
  } else {
    environment.get_config_dir()
  }
}

/// For macOS, use XDG_CONFIG_HOME if available, otherwise check if the system config directory
/// exists, but fall back to $HOME/.config if it doesn't
fn resolve_mac_system_config_dir(environment: &impl Environment) -> Option<PathBuf> {
  // first, try XDG_CONFIG_HOME
  if let Some(xdg_config_home) = resolve_env_var_folder(environment, "XDG_CONFIG_HOME") {
    return Some(PathBuf::from(xdg_config_home));
  }

  // second, check if the system config directory exists
  if let Some(config_dir) = environment.get_config_dir() {
    // check if the dprint sub dir exists
    let kprint_config = config_dir.join("dprint");
    if environment.path_exists(&kprint_config) {
      return Some(config_dir);
    }
  }

  // fall back and prefer $HOME/.config
  if let Some(home_dir) = environment.get_home_dir() {
    return Some(home_dir.join(".config"));
  }

  None
}

fn resolve_env_var_folder(environment: &impl crate::environment::EnvironmentVariables, name: &str) -> Option<OsString> {
  kprint_platform::environment::read_env(name, |key| environment.env_var(key)).filter(|f| !f.is_empty())
}

fn resolve_or_create_folder(environment: &impl crate::environment::FileSystemEnvironment, path: impl AsRef<Path>) -> std::io::Result<CanonicalizedPathBuf> {
  match environment.canonicalize(path.as_ref()) {
    Ok(path) => Ok(path),
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
      if let (Some(parent), Some(filename)) = (path.as_ref().parent(), path.as_ref().file_name()) {
        _ = environment.mk_dir_all(parent);
        Ok(environment.canonicalize(parent)?.join_panic_relative(filename.to_string_lossy()))
      } else {
        Err(err)
      }
    }
    Err(err) => Err(err),
  }
}

pub fn get_default_config_file_in_ancestor_directories(
  environment: &(impl crate::environment::FileSystemEnvironment + crate::environment::DirectoriesEnvironment),
  start_dir: &Path,
) -> Result<Option<ResolvedConfigPathWithText>> {
  let start_dir = if kprint_discovery::is_project_config_dir(start_dir, environment) {
    start_dir.parent().unwrap()
  } else {
    start_dir
  };
  for ancestor_dir in start_dir.ancestors() {
    if let Some((ancestor_config_path, content)) = get_config_file_in_dir(ancestor_dir, environment)? {
      return Ok(Some(ResolvedConfigPathWithText {
        reload: false,
        source: PathSource::new_local(environment.canonicalize(ancestor_config_path)?),
        is_first_download: false,
        content,
        base_path: environment.canonicalize(ancestor_dir)?,
        is_global_config: false,
      }));
    }
  }

  Ok(None)
}

fn get_config_file_in_dir(
  dir: impl AsRef<Path>,
  environment: &(impl crate::environment::FileSystemEnvironment + crate::environment::DirectoriesEnvironment),
) -> std::io::Result<Option<(PathBuf, String)>> {
  for file_name in kprint_discovery::config_file_names(dir.as_ref(), environment) {
    if file_name.starts_with(".config/") && environment.path_kind(dir.as_ref().join(".config")) != Some(PathKind::Dir) {
      continue;
    }
    let config_path = dir.as_ref().join(file_name);
    if let Some(text) = environment.maybe_read_file(&config_path)? {
      return Ok(Some((config_path, text)));
    }
  }
  Ok(None)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::environment::TestEnvironment;
  use kprint_platform::environment::*;

  #[test]
  fn stdin_uses_configuration_from_its_parent_directories() {
    let environment = TestEnvironment::new();
    environment.mk_dir_all("/project/nested").unwrap();
    environment.write_file("/project/dprint.json", "{}").unwrap();
    environment.write_file("/dprint.json", "{\"lineWidth\": 1}").unwrap();
    let options = crate::options::SessionOptions {
      file_path: Some("/project/nested/file.toml".into()),
      ..Default::default()
    };
    let resolved = environment
      .run_in_runtime(resolve_main_config_path_and_bytes(&options, &environment))
      .unwrap()
      .unwrap();
    assert_eq!(
      resolved.source,
      PathSource::new_local(environment.canonicalize("/project/dprint.json").unwrap())
    );
  }

  #[test]
  fn prefers_kprint_names_over_dprint_names_in_a_directory() {
    for (files, expected) in [
      (&["/project/dprint.toml", "/project/kprint.json"][..], "/project/kprint.json"),
      (&["/project/kprint.json", "/project/kprint.toml"][..], "/project/kprint.toml"),
      (&["/project/dprint.json", "/project/dprint.toml"][..], "/project/dprint.toml"),
      (&["/project/.dprint.json", "/project/.kprint.jsonc"][..], "/project/.kprint.jsonc"),
      (&["/project/dprint.jsonc"][..], "/project/dprint.jsonc"),
      (
        &["/project/.config/dprint.toml", "/project/.config/kprint.json"][..],
        "/project/.config/kprint.json",
      ),
      (
        &["/project/.config/kprint.jsonc", "/project/.config/kprint.toml"][..],
        "/project/.config/kprint.toml",
      ),
      (&["/project/.config/kprint.json", "/project/dprint.json"][..], "/project/dprint.json"),
    ] {
      let environment = TestEnvironment::new();
      for file in files {
        environment.mk_dir_all(Path::new(file).parent().unwrap()).unwrap();
        environment.write_file(file, "{}").unwrap();
      }
      let resolved = get_default_config_file_in_ancestor_directories(&environment, Path::new("/project"))
        .unwrap()
        .unwrap();
      assert_eq!(resolved.source, PathSource::new_local(environment.canonicalize(expected).unwrap()), "{files:?}");
    }
  }

  #[test]
  fn prefers_a_global_kprint_file_over_a_dprint_file() {
    for (files, expected) in [
      (&["dprint.toml", "kprint.jsonc"][..], "kprint.jsonc"),
      (&["kprint.jsonc", "kprint.toml"][..], "kprint.toml"),
      (&["dprint.jsonc", "dprint.toml"][..], "dprint.toml"),
      (&["dprint.json"][..], "dprint.json"),
    ] {
      let environment = TestEnvironment::new();
      environment.set_env_var("KPRINT_CONFIG_DIR", Some("/global"));
      environment.mk_dir_all("/global").unwrap();
      for file in files {
        environment.write_file(Path::new("/global").join(file), "{}").unwrap();
      }
      let resolved = resolve_global_config_path_and_text(&environment).unwrap().unwrap();
      assert_eq!(
        resolved.source,
        PathSource::new_local(environment.canonicalize(Path::new("/global").join(expected)).unwrap()),
        "{files:?}"
      );
    }
  }

  #[test]
  fn test_resolve_system_config_dir_macos_with_xdg_config_home() {
    let env = TestEnvironment::new();
    env.set_os("macos");
    env.set_env_var("XDG_CONFIG_HOME", Some("/custom/xdg/config"));

    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/custom/xdg/config")));
  }

  #[test]
  fn test_resolve_system_config_dir_macos_with_empty_xdg_config_home() {
    let env = TestEnvironment::new();
    env.set_os("macos");
    env.set_env_var("XDG_CONFIG_HOME", Some(""));

    // Empty XDG_CONFIG_HOME should be ignored, fall back to $HOME/.config
    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/home/.config")));
  }

  #[test]
  fn test_resolve_system_config_dir_macos_with_existing_dprint_dir() {
    let env = TestEnvironment::new();
    env.set_os("macos");
    env.mk_dir_all("/config/dprint").unwrap();

    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/config")));
  }

  #[test]
  fn test_resolve_system_config_dir_macos_without_existing_dprint_dir() {
    let env = TestEnvironment::new();
    env.set_os("macos");
    // Don't create /config/dprint

    // Should fall back to $HOME/.config
    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/home/.config")));
  }

  #[test]
  fn test_resolve_system_config_dir_macos_priority_xdg_over_existing() {
    let env = TestEnvironment::new();
    env.set_os("macos");
    env.set_env_var("XDG_CONFIG_HOME", Some("/custom/xdg"));
    env.mk_dir_all("/config/dprint").unwrap();

    // XDG_CONFIG_HOME should take priority even if dprint dir exists
    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/custom/xdg")));
  }

  #[test]
  fn test_resolve_system_config_dir_linux() {
    let env = TestEnvironment::new();
    env.set_os("linux");

    // Non-macOS should use config_dir
    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/config")));
  }

  #[test]
  fn test_resolve_system_config_dir_windows() {
    let env = TestEnvironment::new();
    env.set_os("windows");

    // Non-macOS should use config_dir
    let result = resolve_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/config")));
  }

  #[test]
  fn test_resolve_mac_system_config_dir_xdg_priority() {
    let env = TestEnvironment::new();
    env.set_env_var("XDG_CONFIG_HOME", Some("/xdg"));
    env.mk_dir_all("/config/dprint").unwrap();

    let result = resolve_mac_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/xdg")));
  }

  #[test]
  fn test_resolve_mac_system_config_dir_existing_dprint_priority() {
    let env = TestEnvironment::new();
    env.mk_dir_all("/config/dprint").unwrap();

    let result = resolve_mac_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/config")));
  }

  #[test]
  fn test_resolve_mac_system_config_dir_home_fallback() {
    let env = TestEnvironment::new();
    // No XDG_CONFIG_HOME, no existing dprint dir

    let result = resolve_mac_system_config_dir(&env);
    assert_eq!(result, Some(PathBuf::from("/home/.config")));
  }

  #[test]
  fn exact_host_retains_legacy_config_dir() {
    struct ExactHost;
    impl crate::environment::EnvironmentVariables for ExactHost {
      fn env_var(&self, name: &str) -> Option<OsString> {
        (name == "DPRINT_CONFIG_DIR").then(|| "/user".into())
      }
    }
    assert_eq!(resolve_env_var_folder(&ExactHost, "KPRINT_CONFIG_DIR"), Some("/user".into()));
  }

  #[test]
  fn test_resolve_env_var_folder_with_value() {
    let env = TestEnvironment::new();
    env.set_env_var("TEST_VAR", Some("/some/path"));

    let result = resolve_env_var_folder(&env, "TEST_VAR");
    assert_eq!(result, Some(OsString::from("/some/path")));
  }

  #[test]
  fn test_resolve_env_var_folder_with_empty_value() {
    let env = TestEnvironment::new();
    env.set_env_var("TEST_VAR", Some(""));

    let result = resolve_env_var_folder(&env, "TEST_VAR");
    assert_eq!(result, None);
  }

  #[test]
  fn test_resolve_env_var_folder_not_set() {
    let env = TestEnvironment::new();

    let result = resolve_env_var_folder(&env, "NONEXISTENT_VAR");
    assert_eq!(result, None);
  }
}
