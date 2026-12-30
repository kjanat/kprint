use anyhow::Context;
use anyhow::Result;
use kprint_async_runtime::future;
use kprint_communication::IdGenerator;
use kprint_platform::editor_policy::EditorApprovalRequired;
use kprint_platform::editor_policy::EditorPolicy;
use kprint_platform::editor_policy::authorize_process_plugin;
use kprint_plugin_types::FormatConfigId;
use kprint_plugin_types::PluginInfo;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use super::InitializedPlugin;
use super::implementations::ExecFormatter;
use super::implementations::WasmModuleCreator;
use super::implementations::create_builtin_exec_plugin;
use super::implementations::create_builtin_markdown_plugin;
use super::implementations::create_plugin;
use crate::environment::PluginEnvironment as Environment;
use crate::plugins::BuiltInFormatter;
use crate::plugins::FormatEngine;
use crate::plugins::Plugin;
use crate::plugins::PluginCache;
use crate::plugins::PluginResolutionCache;
use crate::plugins::PluginSourceReference;
use crate::plugins::referenced_plugin_name;
use crate::utils::AsyncMutex;

/// A configuration key unavailable in a restricted editor session.
#[derive(Debug, thiserror::Error)]
#[error("Process plugin '{0}' is disabled in this editor request")]
pub(crate) struct ExcludedProcessPlugin(String);

impl ExcludedProcessPlugin {
  /// Report a known config key without requesting an executable artifact.
  /// Legacy editor denials still go through normal authorization.
  pub(crate) fn check(key: impl FnOnce() -> String) -> Result<()> {
    if EditorPolicy::current().is_some_and(|policy| policy.skip_denied_process_plugins()) {
      let key = key();
      return Err(anyhow::Error::new(EditorApprovalRequired(key.clone())).context(Self(key)));
    }
    Ok(())
  }
}

pub struct ExclusionInput {
  source: PluginSourceReference,
  identity: (Option<u64>, Option<u64>),
}

#[derive(Default)]
pub struct ResolvedPlugins {
  pub plugins: Vec<Rc<PluginWrapper>>,
  pub exclusion_inputs: Vec<ExclusionInput>,
  pub excluded_keys: std::collections::HashSet<String>,
}

pub struct PluginWrapper {
  was_set_up: bool,
  formatting_identity: super::FormattingIdentity,
  plugin: Box<dyn Plugin>,
  initialized_plugin: AsyncMutex<Option<Rc<dyn InitializedPlugin>>>,
}

impl PluginWrapper {
  pub fn new(plugin: Box<dyn Plugin>) -> Self {
    let formatting_identity = match plugin.built_in() {
      Some(built_in) => super::FormattingIdentity::BuiltIn {
        name: built_in.name,
        revision: built_in.cache_revision,
      },
      None => super::FormattingIdentity::InProcess {
        name: plugin.info().name.clone(),
        version: plugin.info().version.clone(),
      },
    };
    Self {
      formatting_identity,
      plugin,
      was_set_up: false,
      initialized_plugin: Default::default(),
    }
  }

  pub fn formatting_identity(&self) -> &super::FormattingIdentity {
    &self.formatting_identity
  }

  pub fn was_set_up(&self) -> bool {
    self.was_set_up
  }

  pub fn info(&self) -> &PluginInfo {
    self.plugin.info()
  }

  pub fn is_process_plugin(&self) -> bool {
    self.plugin.is_process_plugin()
  }

  /// Whether the plugin runs in a sandbox (see [`Plugin::is_sandboxed`]).
  pub fn is_sandboxed(&self) -> bool {
    self.plugin.is_sandboxed()
  }

  pub fn accepts_untrusted_configuration(&self) -> bool {
    self.plugin.accepts_untrusted_configuration()
  }

  /// Set when the plugin is a formatter built into dprint.
  pub fn built_in(&self) -> Option<&'static BuiltInFormatter> {
    self.plugin.built_in()
  }

  pub async fn prepare_format_engine(&self) -> Result<()> {
    self.plugin.prepare_format_engine().await
  }

  /// Whether how the plugin formats depends on how much it formats.
  pub fn chooses_format_engine(&self) -> bool {
    self.plugin.chooses_format_engine()
  }

  /// Chooses how the plugin formats in this run, from the bytes of the
  /// files it will format.
  pub fn choose_format_engine(&self, bytes_to_format: u64) {
    self.plugin.choose_format_engine(bytes_to_format)
  }

  pub fn allow_optional_compile(&self, max_threads: usize, full_run: bool) -> Option<&std::path::Path> {
    self.plugin.allow_optional_compile(max_threads, full_run)
  }

  /// Whether formatting requires a foreground compile.
  pub fn compiles_to_format(&self) -> bool {
    self.plugin.compiles_to_format()
  }

  /// How the plugin formats in this run, when it has more than one way.
  pub fn format_engine(&self) -> Option<FormatEngine> {
    self.plugin.format_engine()
  }

  /// Name of the plugin a configuration file refers to for this one (see
  /// [`referenced_plugin_name`]).
  pub fn referenced_plugin_name(&self) -> &str {
    referenced_plugin_name(self.plugin.as_ref())
  }

  /// The schema of the plugin's configuration when it's built into dprint.
  pub fn config_schema(&self) -> Option<&'static str> {
    self.plugin.config_schema()
  }

  pub fn resolution_cache(&self) -> Option<&PluginResolutionCache> {
    self.plugin.resolution_cache()
  }

  pub async fn initialize(&self) -> Result<Rc<dyn InitializedPlugin>> {
    let mut initialized = self.initialized_plugin.lock().await;
    if let Some(plugin) = initialized.as_ref() {
      return Ok(plugin.clone());
    }
    let plugin = self.plugin.initialize().await?;
    *initialized = Some(plugin.clone());
    Ok(plugin)
  }

  /// The initialized plugin, when it has been initialized.
  pub async fn initialized(&self) -> Option<Rc<dyn InitializedPlugin>> {
    self.initialized_plugin.lock().await.clone()
  }

  pub async fn shutdown(&self) {
    let mut initialized = self.initialized_plugin.lock().await;
    if let Some(plugin) = initialized.take() {
      plugin.shutdown().await;
    }
  }
}

/// Configurations whose last owner dropped, to release from the plugins
/// that registered them.
#[derive(Default)]
pub struct ConfigReleaseQueue {
  pending: RefCell<Vec<(Rc<PluginWrapper>, FormatConfigId)>>,
}

impl ConfigReleaseQueue {
  pub fn push(&self, plugin: Rc<PluginWrapper>, config_ids: impl IntoIterator<Item = FormatConfigId>) {
    let mut pending = self.pending.borrow_mut();
    for config_id in config_ids {
      pending.push((plugin.clone(), config_id));
    }
  }

  pub fn take(&self) -> Vec<(Rc<PluginWrapper>, FormatConfigId)> {
    std::mem::take(&mut *self.pending.borrow_mut())
  }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum PluginCacheKey {
  Source(PluginSourceReference),
  BuiltinExec,
}

pub struct PluginResolver<TEnvironment: Environment> {
  exec_setup: super::implementations::SetupState,
  reload_plugins: std::cell::Cell<bool>,
  warned_untrusted: RefCell<std::collections::HashSet<String>>,
  environment: TEnvironment,
  plugin_cache: Rc<PluginCache<TEnvironment>>,
  memory_cache: RefCell<HashMap<PluginCacheKey, Rc<tokio::sync::OnceCell<Rc<PluginWrapper>>>>>,
  wasm_module_creator: WasmModuleCreator,
  next_config_id: IdGenerator,
  config_releases: Rc<ConfigReleaseQueue>,
}

impl<TEnvironment: Environment> PluginResolver<TEnvironment> {
  pub fn new(environment: TEnvironment, plugin_cache: PluginCache<TEnvironment>) -> Self {
    Self::with_cache(environment, Rc::new(plugin_cache), Default::default())
  }

  /// Share downloads, reloads and command setup. Each folder owns its live workers.
  pub fn for_workspace(&self) -> Self {
    let resolver = Self::with_cache(self.environment.clone(), self.plugin_cache.clone(), self.exec_setup.clone());
    resolver.set_reload_plugins(self.reload_plugins.get());
    resolver
  }

  fn with_cache(environment: TEnvironment, plugin_cache: Rc<PluginCache<TEnvironment>>, exec_setup: super::implementations::SetupState) -> Self {
    PluginResolver {
      exec_setup,
      reload_plugins: Default::default(),
      warned_untrusted: Default::default(),
      environment,
      plugin_cache,
      memory_cache: Default::default(),
      wasm_module_creator: Default::default(),
      next_config_id: Default::default(),
      config_releases: Default::default(),
    }
  }

  pub fn set_reload_plugins(&self, reload: bool) {
    self.reload_plugins.set(reload);
  }

  pub fn should_warn_untrusted_config(&self, key: &str) -> bool {
    self.warned_untrusted.borrow_mut().insert(key.to_string())
  }

  /// The queue a configuration's last owner pushes it on when it drops.
  pub fn config_release_queue(&self) -> Rc<ConfigReleaseQueue> {
    self.config_releases.clone()
  }

  /// Releases the queued configurations from the plugins that registered
  /// them.
  pub async fn release_queued_configs(&self) {
    for (plugin, config_id) in self.config_releases.take() {
      let Some(instance) = plugin.initialized().await else {
        continue;
      };
      if let Err(err) = instance.release_config(config_id).await {
        log_debug!(self.environment, "Error releasing config {:?} of {}: {:#}", config_id, plugin.info().name, err);
      }
    }
  }

  pub async fn clear_and_shutdown_initialized(&self) {
    self.config_releases.take();
    let plugins = self.memory_cache.borrow_mut().drain().collect::<Vec<_>>();
    let futures = plugins.iter().filter_map(|p| p.1.get()).map(|p| p.shutdown());
    future::join_all(futures).await;
  }

  /// Retires cached plugins only when no scope or request holds their wrapper.
  /// Pending resolutions also retain their cache cell and cannot be retired.
  pub async fn shutdown_unused(&self) {
    let candidates = self
      .memory_cache
      .borrow()
      .iter()
      .map(|(key, cell)| (key.clone(), cell.clone()))
      .collect::<Vec<_>>();
    for (key, cell) in candidates {
      let Some(wrapper) = cell.get() else {
        continue;
      };
      let mut initialized = wrapper.initialized_plugin.lock().await;
      // Cache + this candidate are the only owners. Requests may retain the
      // initialized instance independently of a scope or wrapper.
      if Rc::strong_count(&cell) != 2 || Rc::strong_count(wrapper) != 1 || initialized.as_ref().is_some_and(|plugin| Rc::strong_count(plugin) != 1) {
        continue;
      }
      self.memory_cache.borrow_mut().remove(&key);
      if let Some(plugin) = initialized.take() {
        plugin.shutdown().await;
      }
    }
  }

  pub fn next_config_id(&self) -> FormatConfigId {
    // + 1 because 0 is reserved for uninitialized
    FormatConfigId::from_raw(self.next_config_id.next() + 1)
  }

  /// Resolves exec without inventing an external dependency. It shares the
  /// resolver's lifecycle management with downloaded plugins.
  pub async fn resolve_builtin_exec(&self) -> Rc<PluginWrapper> {
    let cell = self
      .memory_cache
      .borrow_mut()
      .entry(PluginCacheKey::BuiltinExec)
      .or_insert_with(|| Rc::new(tokio::sync::OnceCell::new()))
      .clone();
    cell
      .get_or_init(|| async { Rc::new(PluginWrapper::new(Box::new(ExecFormatter::with_setup(self.exec_setup.clone())))) })
      .await
      .clone()
  }

  pub async fn resolve_plugins(self: &Rc<Self>, plugin_references: Vec<PluginSourceReference>) -> Result<Vec<Rc<PluginWrapper>>> {
    Ok(self.resolve_plugins_with_exclusions(plugin_references).await?.plugins)
  }

  pub fn exclusions_changed(&self, inputs: &[ExclusionInput]) -> bool {
    inputs.iter().any(|input| self.plugin_cache.exclusion_input(&input.source) != input.identity)
  }

  /// Keep exclusions local to this resolution, including across concurrent requests.
  pub async fn resolve_plugins_with_exclusions(self: &Rc<Self>, plugin_references: Vec<PluginSourceReference>) -> Result<ResolvedPlugins> {
    let mut resolved = ResolvedPlugins::default();
    // Keep editor work under the caller's policy and cancel it with the request.
    if let Some(policy) = EditorPolicy::current() {
      let plugins = plugin_references.into_iter().map(|reference| async {
        // Snapshot before resolution so a concurrent installation cannot
        // make an earlier guess look current.
        let input = (policy.skip_denied_process_plugins() && reference.plugin_kind() == Some(crate::utils::PluginKind::Process)).then(|| ExclusionInput {
          identity: self.plugin_cache.exclusion_input(&reference),
          source: reference.clone(),
        });
        (input, self.resolve_plugin(reference).await)
      });
      for (input, result) in future::join_all(plugins).await {
        match result {
          Err(err) if err.is::<EditorApprovalRequired>() && policy.skip_denied_process_plugins() => {
            if let Some(excluded) = err.downcast_ref::<ExcludedProcessPlugin>() {
              resolved.excluded_keys.insert(excluded.0.clone());
              resolved.exclusion_inputs.extend(input);
            }
          }
          other => resolved.plugins.push(other?),
        }
      }
      return Ok(resolved);
    }
    let handles = plugin_references.into_iter().map(|reference| {
      let resolver = self.clone();
      kprint_async_runtime::spawn(async move { resolver.resolve_plugin(reference).await })
    });
    let results = future::join_all(handles).await;
    for result in results {
      resolved.plugins.push(result??);
    }
    Ok(resolved)
  }

  /// Sets up a versioned npm plugin for `dprint add` — downloads, resolves the
  /// plugin file (detecting it when the specifier has no path), computes the
  /// checksum, and warms the cache — returning the resolved path + checksum to
  /// write into config. See [`PluginCache::resolve_npm_for_add`].
  pub async fn resolve_npm_for_add(
    &self,
    specifier: &crate::utils::NpmSpecifier,
    path_was_explicit: bool,
    base_dir: Option<&crate::environment::CanonicalizedPathBuf>,
  ) -> Result<crate::plugins::NpmAddResolution> {
    self.plugin_cache.resolve_npm_for_add(specifier, path_was_explicit, base_dir).await
  }

  /// Downloads a remote plugin for `dprint add`, computes its checksum, and
  /// warms the cache. See [`PluginCache::resolve_remote_for_add`].
  pub async fn resolve_remote_for_add(&self, plugin_reference: &PluginSourceReference) -> Result<String> {
    self.plugin_cache.resolve_remote_for_add(plugin_reference).await
  }

  pub async fn resolve_plugin(&self, plugin_reference: PluginSourceReference) -> Result<Rc<PluginWrapper>> {
    let cell = {
      let mut mem_cache = self.memory_cache.borrow_mut();
      mem_cache
        .entry(PluginCacheKey::Source(plugin_reference.clone()))
        .or_insert_with(|| Rc::new(tokio::sync::OnceCell::new()))
        .clone()
    };
    let plugin = cell
      .get_or_try_init(|| async {
        if let Some(plugin) = create_builtin_exec_plugin(&self.environment, &plugin_reference, &self.exec_setup) {
          return Ok(Rc::new(PluginWrapper::new(plugin)));
        }
        if let Some(plugin) = create_builtin_markdown_plugin(&self.environment, &plugin_reference) {
          return Ok(Rc::new(PluginWrapper::new(plugin)));
        }
        let _guard = self.plugin_cache.lock_resolution(&plugin_reference.path_source).await;
        let reloaded = self.reload_plugins.get()
          && (plugin_reference.path_source.is_remote()
            || matches!(&plugin_reference.path_source, crate::utils::PathSource::Npm(npm) if npm.specifier.version.is_some()))
          && self
            .plugin_cache
            .reload_once(&plugin_reference)
            .await
            .with_context(|| format!("Error reloading plugin {}", plugin_reference.display()))?;
        match create_plugin(&self.plugin_cache, self.environment.clone(), &plugin_reference, &self.wasm_module_creator).await {
          Ok(created) => Ok(Rc::new(PluginWrapper {
            was_set_up: reloaded || created.was_set_up,
            formatting_identity: created.formatting_identity,
            ..PluginWrapper::new(created.plugin)
          })),
          Err(err) if err.is::<EditorApprovalRequired>() => Err(err),
          Err(err) => Err(err).with_context(|| format!("Error resolving plugin {}", plugin_reference.display())),
        }
      })
      .await
      .cloned()?;
    if plugin.is_process_plugin()
      && let super::FormattingIdentity::Artifact { checksum } = plugin.formatting_identity()
    {
      ExcludedProcessPlugin::check(|| plugin.info().config_key.clone())?;
      authorize_process_plugin(&plugin_reference.display(), checksum).await?;
    }
    Ok(plugin)
  }
}

#[cfg(test)]
mod lifecycle_tests {
  use super::*;
  use crate::environment::TestEnvironment;
  use crate::plugins::TestPlugin;

  #[tokio::test]
  async fn workspace_resolvers_share_cold_setup_but_keep_distinct_plugins() -> Result<()> {
    let environment = TestEnvironment::new();
    let url = "https://plugins.example.com/test.wasm";
    environment.add_remote_file(url, crate::test_helpers::WASM_PLUGIN_BYTES);
    environment.delay_remote_file(url, Some(std::time::Duration::from_millis(50)));
    let first = PluginResolver::new(environment.clone(), PluginCache::new(environment.clone()));
    let second = first.for_workspace();
    let source = PluginSourceReference::new_remote_from_str(url);
    let (a, b) = tokio::join!(first.resolve_plugin(source.clone()), second.resolve_plugin(source));
    assert!(!Rc::ptr_eq(&a?, &b?));
    assert_eq!(environment.remote_file_download_count(url), 1);
    environment.clear_logs();
    Ok(())
  }

  #[tokio::test]
  async fn workspace_reload_runs_once_and_preserves_a_failed_refresh() -> Result<()> {
    let environment = TestEnvironment::new();
    let url = "https://plugins.example.com/test.wasm";
    environment.add_remote_file(url, crate::test_helpers::WASM_PLUGIN_BYTES);
    let source = PluginSourceReference::new_remote_from_str(url);
    let resolver = PluginResolver::new(environment.clone(), PluginCache::new(environment.clone()));
    resolver.resolve_plugin(source.clone()).await?;
    resolver.set_reload_plugins(true);
    environment.remove_remote_file(url);
    assert!(resolver.for_workspace().resolve_plugin(source.clone()).await.is_err());
    assert!(!resolver.plugin_cache.get_plugin_cache_item(&source).await?.was_set_up);
    environment.add_remote_file(url, crate::test_helpers::WASM_PLUGIN_BYTES);
    assert!(resolver.for_workspace().resolve_plugin(source.clone()).await?.was_set_up());
    environment.remove_remote_file(url);
    assert!(!resolver.for_workspace().resolve_plugin(source).await?.was_set_up());
    environment.clear_logs();
    Ok(())
  }

  #[tokio::test]
  async fn failed_folder_pin_keeps_another_folders_process_restartable() -> Result<()> {
    use kprint_platform::environment::FileSystemEnvironment;
    let environment = TestEnvironment::new();
    let url = "https://plugins.example.com/test.json";
    let manifest = crate::test_helpers::TestProcessPluginFile::default();
    environment.add_remote_file_bytes(url, manifest.text().as_bytes().to_vec());
    environment.add_remote_file_bytes(
      "https://github.com/dprint/test-process-plugin/releases/0.1.0/test-process-plugin.zip",
      crate::test_helpers::PROCESS_PLUGIN_ZIP_BYTES.to_vec(),
    );
    let mut source = PluginSourceReference::new_remote_from_str(url);
    source.checksum = Some(manifest.checksum());
    let resolver = PluginResolver::new(environment.clone(), PluginCache::new(environment.clone()));
    let plugin = resolver.resolve_plugin(source.clone()).await?;
    plugin.initialize().await?.license_text().await?;
    plugin.shutdown().await;
    let mut bad = source.clone();
    bad.checksum = Some("0".repeat(64));
    assert!(resolver.for_workspace().resolve_plugin(bad).await.is_err());
    environment.remove_remote_file(url);
    let cached = resolver.plugin_cache.get_plugin_cache_item(&source).await?;
    assert!(!cached.was_set_up && environment.path_exists(&cached.file_path));
    plugin.initialize().await?.license_text().await?;
    plugin.shutdown().await;
    environment.clear_logs();
    Ok(())
  }

  #[tokio::test]
  async fn direct_exec_is_cached_and_retired_only_after_its_owners_release_it() {
    let environment = TestEnvironment::new();
    let resolver = PluginResolver::new(environment.clone(), PluginCache::new(environment));
    let first = resolver.resolve_builtin_exec().await;
    assert!(Rc::ptr_eq(&first, &resolver.resolve_builtin_exec().await));
    resolver.shutdown_unused().await;
    assert!(Rc::ptr_eq(&first, &resolver.resolve_builtin_exec().await));
    let retired = Rc::downgrade(&first);
    drop(first);
    resolver.shutdown_unused().await;
    assert!(retired.upgrade().is_none());
    let next = resolver.resolve_builtin_exec().await;
    assert_eq!(next.info().config_key, "exec");
    resolver.clear_and_shutdown_initialized().await;
    assert!(!Rc::ptr_eq(&next, &resolver.resolve_builtin_exec().await));
  }

  #[tokio::test]
  async fn a_stopped_wrapper_initializes_a_fresh_instance() {
    let wrapper = PluginWrapper::new(Box::new(TestPlugin::new("test", "test", vec!["txt"], vec![])));
    let first = wrapper.initialize().await.unwrap();
    wrapper.shutdown().await;
    let second = wrapper.initialize().await.unwrap();
    assert!(!Rc::ptr_eq(&first, &second));
    wrapper.shutdown().await;
  }
}
