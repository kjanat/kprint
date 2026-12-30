use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use kprint_async_runtime::FutureExt;
use kprint_async_runtime::LocalBoxFuture;
use kprint_async_runtime::async_trait;
use kprint_plugin_types::CancellationToken;
use kprint_plugin_types::CheckConfigUpdatesMessage;
use kprint_plugin_types::ConfigChange;
use kprint_plugin_types::CriticalFormatError;
use kprint_plugin_types::FileMatchingInfo;
use kprint_plugin_types::FormatConfigId;
use kprint_plugin_types::FormatError;
use kprint_plugin_types::FormatRange;
use kprint_plugin_types::FormatResult;
use kprint_plugin_types::HostFormatCallback;
use kprint_plugin_types::HostFormatRequest;
use std::cell::Cell;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::rc::Weak;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use sys_traits::FsMetadata;
use sys_traits::FsMetadataValue;

use kprint_config::plugin_config_file::CONFIG_FILE_CONTENT_PROPERTY;
use kprint_config::plugin_config_file::CONFIG_FILE_PROPERTY;
use kprint_configuration::ConfigKeyMap;
use kprint_configuration::ConfigurationDiagnostic;
use kprint_plugin_types::PluginInfo;

use super::WasmHostFormatSender;
use super::create_pools_import_object;
use super::engine_choice;
use super::engine_choice::FormatEngine;
use super::engine_choice::FormatRate;
use super::instance::InitializedWasmPluginInstance;
use super::instance::LogFn;
use super::instance::create_host_state;
fn is_stack_overflow(err: &anyhow::Error) -> bool {
  crate::plugins::maybe_critical_format_error(err).is_some_and(|critical| critical.0.downcast_ref::<super::instance::WasmStackOverflowError>().is_some())
}

fn stack_overflow_message(name: &str) -> anyhow::Error {
  FormatError::new(format!("{} ran out of stack, which happens when the code is nested too deeply.", name)).into()
}

#[cfg(test)]
use super::interpreter::InterpretedModule;
use super::interpreter::MetadataModule;
use super::load_instance;
use super::load_instance::WasmModule;
use crate::environment::PluginEnvironment as Environment;
use crate::plugins::FormatConfig;
use crate::plugins::InitializedPlugin;
use crate::plugins::InitializedPluginFormatRequest;
use crate::plugins::Plugin;
use crate::plugins::PluginResolutionCache;
use crate::plugins::implementations::wasm::create_wasm_plugin_instance;
use crate::utils::thread_cpu_time;

/// Loads a module of a plugin.
pub type LoadModule<T> = Box<dyn Fn() -> LocalBoxFuture<'static, Result<T>>>;

/// How a Wasm plugin loads its modules.
pub struct WasmPluginModules {
  /// Loads the module the interpreter runs, for the calls that come before
  /// formatting (its resolved configuration, the files it formats, ...) and
  /// to format when compiling doesn't pay off.
  pub load_interpreted: LoadModule<MetadataModule>,
  /// Loads the native module, compiling it first when needed.
  pub load_native: LoadModule<WasmModule>,
  /// Loads existing native code without compiling a missing or unusable cache.
  pub load_cached_native: LoadModule<Option<WasmModule>>,
  /// Where the plugin's module is kept.
  pub wasm_module_path: PathBuf,
  /// Where the native module is kept once it's compiled.
  pub native_module_path: PathBuf,
  /// Where the plugin's formatting rates is kept.
  pub format_rate_path: PathBuf,
}

/// How long a module that failed to load isn't tried again, as loading it
/// again can mean downloading and compiling the plugin. A CLI run is over
/// well before then, so it doesn't try again, while a long running process
/// such as `dprint lsp` gets over a failure that was temporary (ex. no
/// network while the plugin needed downloading).
const LOAD_FAILURE_RETRY_AFTER: Duration = Duration::from_secs(30);

enum ModuleLoad<T> {
  Loaded(T),
  Failed { message: String, at: Instant },
}

/// What `choose_format_engine` chose for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Choice {
  engine: FormatEngine,
  /// Initial estimate for revisiting the decision as files finish.
  bytes_to_format: u64,
  /// Set only after the planner has reserved a spare compile slot.
  promotion: Option<Promotion>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Promotion {
  /// Only compile if measurements show a benefit for this run.
  Adaptive { compiler_threads: usize },
  /// An uncached full run is repeating with no detached worker available.
  OnReuse,
  /// A detached worker can also warm the cache for later runs.
  Detached,
}

/// A module that's loaded the first time it's needed.
struct LazyModule<T: Clone> {
  load: LoadModule<T>,
  module: tokio::sync::Mutex<Option<ModuleLoad<T>>>,
  load_failure_retry_after: Duration,
}

impl<T: Clone> LazyModule<T> {
  fn new(load: LoadModule<T>) -> Self {
    Self {
      load,
      module: Default::default(),
      load_failure_retry_after: LOAD_FAILURE_RETRY_AFTER,
    }
  }

  fn is_loaded(&self) -> bool {
    self.module.try_lock().is_ok_and(|module| matches!(&*module, Some(ModuleLoad::Loaded(_))))
  }

  async fn set(&self, loaded: T) {
    *self.module.lock().await = Some(ModuleLoad::Loaded(loaded));
  }

  /// The module, loaded the first time it's needed. A failure is returned
  /// again until `load_failure_retry_after` passed.
  async fn get(&self) -> Result<T> {
    let mut module = self.module.lock().await;
    match &*module {
      Some(ModuleLoad::Loaded(module)) => return Ok(module.clone()),
      Some(ModuleLoad::Failed { message, at }) if at.elapsed() < self.load_failure_retry_after => return Err(anyhow!("{}", message)),
      _ => {}
    }
    match (self.load)().await {
      Ok(loaded) => {
        *module = Some(ModuleLoad::Loaded(loaded.clone()));
        Ok(loaded)
      }
      Err(err) => {
        let message = format!("{:#}", err);
        *module = Some(ModuleLoad::Failed {
          message: message.clone(),
          at: Instant::now(),
        });
        Err(anyhow!(message))
      }
    }
  }
}

pub struct WasmPlugin<TEnvironment: Environment> {
  interpreted: LazyModule<MetadataModule>,
  formatting: Rc<Formatting<TEnvironment>>,
  wasm_module_path: PathBuf,
  resolution_cache: PluginResolutionCache,
  environment: TEnvironment,
  plugin_info: Rc<PluginInfo>,
}

/// How a Wasm plugin formats, shared by the plugin and its initialized
/// plugin.
struct Formatting<TEnvironment: Environment> {
  native: Rc<LazyModule<WasmModule>>,
  load_cached_native: LoadModule<Option<WasmModule>>,
  /// A cached module failed preflight and needs compiling again.
  invalid_native: Cell<bool>,
  native_module_path: PathBuf,
  native_exists: Cell<Option<bool>>,
  costs: std::cell::OnceCell<engine_choice::Costs>,
  format_rate_path: PathBuf,
  /// What `choose_format_engine` chose for this run. A process that formats
  /// without choosing first (ex. `dprint lsp`) has none.
  chosen: Cell<Option<Choice>>,
  environment: TEnvironment,
}

impl<TEnvironment: Environment> Formatting<TEnvironment> {
  fn costs(&self) -> &engine_choice::Costs {
    self.costs.get_or_init(|| engine_choice::Costs::read(&self.environment, &self.format_rate_path))
  }

  fn has_native_code(&self) -> bool {
    self.native.is_loaded()
      || (!self.invalid_native.get()
        && self.native_exists.get().unwrap_or_else(|| {
          let exists = self.environment.path_exists(&self.native_module_path);
          self.native_exists.set(Some(exists));
          exists
        }))
  }

  /// How the plugin's next instance formats. Native code that exists is
  /// always used, as loading it takes milliseconds.
  fn engine(&self) -> FormatEngine {
    if self.has_native_code() {
      FormatEngine::Native
    } else {
      self
        .chosen
        .get()
        .map(|choice| choice.engine)
        .or_else(|| engine_choice::forced(&self.environment))
        .unwrap_or(FormatEngine::Interpreter)
    }
  }
}

impl<TEnvironment: Environment> WasmPlugin<TEnvironment> {
  /// Creates the plugin, which loads its modules once it's used.
  pub fn new(plugin_info: PluginInfo, modules: WasmPluginModules, resolution_cache: PluginResolutionCache, environment: TEnvironment) -> Self {
    WasmPlugin {
      interpreted: LazyModule::new(modules.load_interpreted),
      formatting: Rc::new(Formatting {
        native: Rc::new(LazyModule::new(modules.load_native)),
        load_cached_native: modules.load_cached_native,
        invalid_native: Cell::new(false),
        native_module_path: modules.native_module_path,
        native_exists: Cell::new(None),
        costs: Default::default(),
        format_rate_path: modules.format_rate_path,
        chosen: Cell::new(None),
        environment: environment.clone(),
      }),
      wasm_module_path: modules.wasm_module_path,
      resolution_cache,
      environment,
      plugin_info: Rc::new(plugin_info),
    }
  }
}

#[async_trait(?Send)]
impl<TEnvironment: Environment> Plugin for WasmPlugin<TEnvironment> {
  fn info(&self) -> &PluginInfo {
    &self.plugin_info
  }

  fn is_process_plugin(&self) -> bool {
    false
  }

  fn is_sandboxed(&self) -> bool {
    true
  }

  fn resolution_cache(&self) -> Option<&PluginResolutionCache> {
    Some(&self.resolution_cache)
  }

  async fn prepare_format_engine(&self) -> Result<()> {
    if self.formatting.native.is_loaded() {
      return Ok(());
    }
    match (self.formatting.load_cached_native)().await {
      Ok(Some(module)) => {
        self.formatting.native.set(module).await;
        self.formatting.invalid_native.set(false);
      }
      Ok(None) => {
        self.formatting.native_exists.set(Some(false));
      }
      Err(err) => {
        log_debug!(self.environment, "Error loading cached native code for {}: {:#}", self.plugin_info.name, err);
        self.formatting.invalid_native.set(true);
        return Err(err);
      }
    }
    Ok(())
  }

  fn chooses_format_engine(&self) -> bool {
    !self.formatting.has_native_code()
  }

  fn choose_format_engine(&self, bytes_to_format: u64) {
    let forced = engine_choice::forced(&self.environment);
    let engine = if self.formatting.invalid_native.get() {
      // Preserve native cache recovery, but include it in the compile budget.
      if bytes_to_format == 0 {
        FormatEngine::Interpreter
      } else {
        FormatEngine::Native
      }
    } else {
      forced.unwrap_or_else(|| {
        let module_len = match self.environment.fs_metadata(&self.wasm_module_path) {
          Ok(metadata) => metadata.len(),
          // it's set up again when it's loaded, so this is a guess
          Err(_) => 0,
        };
        self.formatting.costs().choose(module_len, bytes_to_format)
      })
    };
    log_debug!(self.environment, "{} formats {} bytes: {:?}", self.plugin_info.name, bytes_to_format, engine);
    self.formatting.chosen.set(Some(Choice {
      engine,
      bytes_to_format,
      promotion: None,
    }));
  }

  fn allow_optional_compile(&self, max_threads: usize, full_run: bool) -> Option<&std::path::Path> {
    let mut choice = self.formatting.chosen.get()?;
    if choice.engine != FormatEngine::Interpreter || choice.bytes_to_format == 0 || engine_choice::forced(&self.environment).is_some() {
      return None;
    }
    // A previous successful interpretation is enough evidence of reuse,
    // even if the sample is too small to estimate throughput.
    let detached = self.environment.background_wasm_enabled();
    let explicit = self.environment.env_var("KPRINT_WASM_BACKGROUND_COMPILE").is_some();
    let rates = self.formatting.costs().rates;
    let warm = detached && (rates.interpreted.bytes > 0 || explicit);
    choice.promotion = Some(if warm {
      Promotion::Detached
    } else if !detached
      && !explicit
      && full_run
      && crate::background::in_ci(|key| self.environment.env_var(key))
      && self
        .environment
        .fs_metadata(&self.wasm_module_path)
        .is_ok_and(|metadata| self.formatting.costs().repeated_work(metadata.len(), choice.bytes_to_format))
    {
      // CI cannot rely on a detached worker surviving the step. Use a
      // spare slot only when a full workload has actually recurred.
      Promotion::OnReuse
    } else {
      let (_, compiler_threads) = super::compile_worker::worker_parallelism(max_threads);
      Promotion::Adaptive { compiler_threads }
    });
    self.formatting.chosen.set(Some(choice));
    warm.then_some(&self.wasm_module_path)
  }

  fn compiles_to_format(&self) -> bool {
    self.formatting.chosen.get().is_some_and(|choice| choice.engine == FormatEngine::Native) && !self.formatting.has_native_code()
  }

  fn format_engine(&self) -> Option<FormatEngine> {
    Some(self.formatting.engine())
  }

  async fn initialize(&self) -> Result<Rc<dyn InitializedPlugin>> {
    // The planner has already validated and loaded a warm module. Reuse
    // it for metadata instead of parsing the same plugin again with Wasmi.
    let metadata = if self.formatting.native.is_loaded() {
      MetadataModule::Native(self.formatting.native.get().await?)
    } else {
      let metadata = self.interpreted.get().await?;
      if let Some(module) = metadata.native_module() {
        self.formatting.native.set(module.clone()).await;
        self.formatting.invalid_native.set(false);
      }
      metadata
    };
    let environment = self.environment.clone();
    let plugin_name = self.info().name.clone();
    let log: LogFn = {
      let environment = environment.clone();
      let plugin_name = plugin_name.clone();
      Arc::new(move |text: &str| environment.log_stderr_with_context(text, &plugin_name))
    };
    let plugin: Rc<dyn InitializedPlugin> = Rc::new(InitializedWasmPlugin::new(
      self.plugin_info.clone(),
      Arc::new(Interpreter::new(metadata, log)),
      self.formatting.clone(),
      environment,
    ));

    Ok(plugin)
  }
}

/// Runs metadata calls using the prepared native module or the interpreter.
struct Interpreter {
  module: MetadataModule,
  /// Gets what the plugin prints.
  log: LogFn,
  instance: parking_lot::Mutex<Option<Box<dyn InitializedWasmPluginInstance + Send>>>,
}

impl Interpreter {
  fn new(module: impl Into<MetadataModule>, log: LogFn) -> Self {
    Self {
      module: module.into(),
      log,
      instance: Default::default(),
    }
  }

  fn run<T>(&self, call: impl FnOnce(&mut dyn InitializedWasmPluginInstance) -> Result<T>) -> Result<T> {
    let mut instance = self.instance.lock();
    let result = match &mut *instance {
      Some(instance) => call(instance.as_mut()),
      None => call(instance.insert(self.module.instantiate(self.log.clone())?).as_mut()),
    };
    if result.is_err() {
      // a call that failed (ex. the plugin panicked) can leave the instance
      // broken, so the next call gets a new one
      *instance = None;
    }
    result
  }
}

struct WasmPluginFormatMessage {
  file_path: PathBuf,
  file_bytes: Vec<u8>,
  range: FormatRange,
  config: Arc<FormatConfig>,
  override_config: ConfigKeyMap,
  token: Arc<dyn CancellationToken>,
}

type WasmResponseSender<T> = tokio::sync::oneshot::Sender<T>;

enum WasmPluginRequest {
  Format(Arc<WasmPluginFormatMessage>, WasmResponseSender<FormatResult>),
  ReleaseConfig(FormatConfigId),
}

type WasmPluginSender = std::sync::mpsc::Sender<WasmPluginRequest>;

#[derive(Clone)]
struct InstanceState {
  host_format_callback: HostFormatCallback,
}

struct WasmPluginSenderWithState {
  sender: Rc<WasmPluginSender>,
  instance_state_cell: Rc<RefCell<Option<InstanceState>>>,
  engine: FormatEngine,
}

/// Creates an instance that formats, on the thread it formats on.
type CreateFormatInstance = Box<dyn FnOnce(WasmHostFormatSender) -> Result<Box<dyn InitializedWasmPluginInstance + Send>> + Send>;

pub struct InitializedWasmPlugin<TEnvironment: Environment> {
  info: Rc<PluginInfo>,
  interpreter: Arc<Interpreter>,
  pending_instances: RefCell<Vec<WasmPluginSenderWithState>>,
  /// Every instance that formats, including the ones formatting right now.
  instance_senders: RefCell<Vec<Weak<WasmPluginSender>>>,
  formatting: Rc<Formatting<TEnvironment>>,
  interpreted: Arc<parking_lot::Mutex<Run>>,
  native: Arc<parking_lot::Mutex<Run>>,
  last_probe: Cell<Option<Instant>>,
  /// This task belongs to the current run. It never waits at shutdown.
  adaptive_compile: std::cell::OnceCell<kprint_async_runtime::JoinHandle<()>>,
  /// Avoid repeated launches while a worker is busy.
  last_warm_request: Cell<Option<Instant>>,
  /// How long the plugin formats in the interpreter before it compiles in
  /// the background: about as long as compiling it takes.
  compile_after: Duration,
  environment: TEnvironment,
}

#[derive(Clone, Copy, Default)]
struct Run {
  rate: FormatRate,
  startup: FormatRate,
  calls: u64,
}

impl Run {
  fn record(&mut self, sample: FormatRate, first_on_instance: bool) {
    self.calls += 1;
    self.rate.record(sample);
    if first_on_instance {
      self.startup.record(sample);
    }
  }

  /// Wasmi lazily translates functions on the first call of each instance.
  /// That work is sunk. Count the bytes as progress without projecting
  /// translation overhead onto every remaining file.
  fn steady_rate(&self) -> FormatRate {
    FormatRate {
      bytes: self.rate.bytes.saturating_sub(self.startup.bytes),
      nanos: self.rate.nanos.saturating_sub(self.startup.nanos),
    }
  }
}

impl<TEnvironment: Environment> Drop for InitializedWasmPlugin<TEnvironment> {
  fn drop(&mut self) {
    self.cancel_adaptive_compile();
    let start = Instant::now();
    let len = {
      let instances = {
        let mut instances = self.pending_instances.borrow_mut();
        std::mem::take(&mut *instances)
      };

      instances.len()
    };
    let interpreted = self.interpreted.lock();
    let native = self.native.lock();
    if interpreted.calls + native.calls > 0 {
      log_debug!(
        self.environment,
        "{} format calls: {} interpreted, {} native",
        self.info.name,
        interpreted.calls,
        native.calls
      );
      engine_choice::add_to_rates(&self.environment, &self.formatting.format_rate_path, interpreted.rate, native.rate);
    }
    log_debug!(
      self.environment,
      "Dropped {} ({} instances) in {}ms",
      self.info.name,
      len,
      start.elapsed().as_millis()
    );
  }
}

impl<TEnvironment: Environment> InitializedWasmPlugin<TEnvironment> {
  fn new(info: Rc<PluginInfo>, interpreter: Arc<Interpreter>, formatting: Rc<Formatting<TEnvironment>>, environment: TEnvironment) -> Self {
    let compile_after = match &interpreter.module {
      MetadataModule::Interpreted(module) => formatting.costs().compile_time(module.wasm_len() as u64),
      MetadataModule::Native(_) => Duration::MAX,
    };
    Self {
      info,
      interpreter,
      pending_instances: Default::default(),
      instance_senders: Default::default(),
      formatting,
      interpreted: Default::default(),
      native: Default::default(),
      last_probe: Cell::new(None),
      adaptive_compile: Default::default(),
      last_warm_request: Cell::new(None),
      compile_after,
      environment,
    }
  }

  /// Runs a call that comes before formatting in the interpreter, on a
  /// blocking thread so several plugins run their calls at once.
  async fn interpret<T: Send + 'static>(&self, call: impl FnOnce(&mut dyn InitializedWasmPluginInstance) -> Result<T> + Send + 'static) -> Result<T> {
    let interpreter = self.interpreter.clone();
    kprint_async_runtime::spawn_blocking(move || interpreter.run(call)).await?
  }

  async fn interpret_config<T: Send + 'static>(
    &self,
    operation: &str,
    config: Arc<FormatConfig>,
    call: impl FnOnce(&mut dyn InitializedWasmPluginInstance, &FormatConfig) -> Result<T> + Send + 'static,
  ) -> Result<T> {
    let call_config = config.clone();
    self.interpret(move |instance| call(instance, &call_config)).await.with_context(|| {
      let PluginInfo { name, version, config_key, .. } = self.info.as_ref();
      let path = config
        .plugin
        .get(CONFIG_FILE_CONTENT_PROPERTY)
        .and_then(|value| value.as_object())
        .and_then(|file| file.get("path"))
        .and_then(|path| path.as_string());
      match path {
        Some(path) => format!("Wasm plugin {name} v{version} failed while {operation} ({config_key}.{CONFIG_FILE_PROPERTY}: {path})"),
        None => format!("Wasm plugin {name} v{version} failed while {operation} (plugin configuration key '{config_key}')"),
      }
    })
  }

  async fn with_instance<T>(
    &self,
    instance_state: Option<InstanceState>,
    action: impl Fn(Rc<WasmPluginSender>) -> LocalBoxFuture<'static, Result<T>>,
  ) -> Result<T> {
    let plugin = match self.get_or_create_instance(instance_state.clone()).await {
      Ok(instance) => instance,
      Err(err) => return Err(CriticalFormatError(FormatError::new(err)).into()),
    };
    let result = action(plugin.sender.clone()).await;
    match result {
      Ok(result) => {
        self.release_instance(plugin);
        Ok(result)
      }
      Err(err) if is_stack_overflow(&err) => Err(stack_overflow_message(&self.info.name)),
      Err(original_err) if crate::plugins::maybe_critical_format_error(&original_err).is_some() => {
        let plugin = match self.get_or_create_instance(instance_state).await {
          Ok(plugin) => plugin,
          Err(err) => return Err(CriticalFormatError(FormatError::new(err)).into()),
        };

        // try again
        let result = action(plugin.sender.clone()).await;
        match result {
          Ok(result) => {
            self.release_instance(plugin);
            Ok(result)
          }
          Err(err) if is_stack_overflow(&err) => Err(stack_overflow_message(&self.info.name)),
          Err(restart_err) if crate::plugins::maybe_critical_format_error(&restart_err).is_some() => Err(
            CriticalFormatError(FormatError::new(anyhow!(
              concat!(
                "{} failed, then failed again after a restart. ",
                "This may be a bug in the plugin, the kprint cli is out of date, or the ",
                "plugin is out of date.\nOriginal error: {}\nError after restart: {}",
              ),
              self.info.name,
              original_err,
              restart_err,
            )))
            .into(),
          ),
          Err(err) => {
            self.release_instance(plugin);
            Err(err)
          }
        }
      }
      Err(err) => {
        self.release_instance(plugin);
        Err(err)
      }
    }
  }

  async fn get_or_create_instance(&self, instance_state: Option<InstanceState>) -> Result<WasmPluginSenderWithState> {
    // Only spend a reuse slot if a file actually reaches the formatter.
    // The lazy loader shares the attempt across concurrent calls. A missing
    // compiler or failed optional compile must leave interpretation usable.
    let engine = if let Some(mut choice) = self.formatting.chosen.get()
      && choice.promotion == Some(Promotion::OnReuse)
    {
      choice.promotion = None;
      match self.formatting.native.get().await {
        Ok(_) => choice.engine = FormatEngine::Native,
        Err(err) => log_debug!(self.environment, "Skipping optional compile for {}: {:#}", self.info.name, err),
      }
      self.formatting.chosen.set(Some(choice));
      choice.engine
    } else {
      self.formatting.engine()
    };
    let maybe_instance = {
      let mut instances = self.pending_instances.borrow_mut();
      // an instance of the other engine isn't used again (ex. interpreted
      // ones once the native code is there)
      instances.retain(|instance| instance.engine == engine);
      instances.pop()
    };
    let plugin_sender = match maybe_instance {
      Some(instance) => instance,
      None => self.create_instance(engine).await?,
    };
    *plugin_sender.instance_state_cell.borrow_mut() = instance_state;
    Ok(plugin_sender)
  }

  fn release_instance(&self, plugin_sender: WasmPluginSenderWithState) {
    *plugin_sender.instance_state_cell.borrow_mut() = None;
    self.pending_instances.borrow_mut().push(plugin_sender);
  }

  async fn create_instance(&self, engine: FormatEngine) -> Result<WasmPluginSenderWithState> {
    let create: CreateFormatInstance = match engine {
      FormatEngine::Native => {
        // compiled the first time the plugin formats natively
        let module = self.formatting.native.get().await?;
        let log = self.interpreter.log.clone();
        Box::new(move |host_format_sender| {
          let (linker, host_state) = create_pools_import_object(log, module.version(), module.engine(), host_format_sender)?;
          let mut store = module.new_store(host_state);
          let instance = load_instance(&mut store, &module, &linker)?;
          create_wasm_plugin_instance(store, instance)
        })
      }
      FormatEngine::Interpreter => {
        let module = self.interpreter.module.clone();
        let log = self.interpreter.log.clone();
        Box::new(move |host_format_sender| module.instantiate_to_format(create_host_state(module.version(), log, host_format_sender)))
      }
    };
    let start_instant = Instant::now();
    log_debug!(self.environment, "Creating instance of {} ({:?})", self.info.name, engine);

    let (host_format_tx, mut host_format_rx) = tokio::sync::mpsc::unbounded_channel::<(HostFormatRequest, std::sync::mpsc::Sender<FormatResult>)>();
    let instance_state_cell: Rc<RefCell<Option<InstanceState>>> = Default::default();
    // the time the instance waited for other plugins to format for it (ex.
    // markdown's code blocks), which isn't its own formatting
    let host_format_nanos = Arc::new(AtomicU64::new(0));

    kprint_async_runtime::spawn({
      let instance_state_cell = instance_state_cell.clone();
      let host_format_nanos = host_format_nanos.clone();
      async move {
        while let Some((request, sender)) = host_format_rx.recv().await {
          let instance_state = instance_state_cell.borrow().clone();
          match instance_state {
            Some(instance_state) => {
              let start = Instant::now();
              let message = (instance_state.host_format_callback)(request).await;
              host_format_nanos.fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
              if sender.send(message).is_err() {
                return; // disconnected
              }
            }
            None => {
              if sender.send(Err(FormatError::new("Host format callback was not set."))).is_err() {
                return; // disconnected
              }
            }
          }
        }
      }
    });

    let (tx, rx) = std::sync::mpsc::channel::<WasmPluginRequest>();
    let (initialize_tx, initialize_rx) = tokio::sync::oneshot::channel::<Result<(), anyhow::Error>>();
    // Attribute each completed call to the instance that actually ran it,
    // including interpreter calls still in flight during a switch.
    let run = match engine {
      FormatEngine::Interpreter => self.interpreted.clone(),
      FormatEngine::Native => self.native.clone(),
    };
    let log = self.interpreter.log.clone();

    // spawn the wasm instance on a dedicated blocking thread to reduce issues.
    // the runtime gives its blocking threads a large stack (see
    // WASM_PLUGIN_THREAD_STACK_SIZE) so wasmtime can run wasm on this native
    // stack, up to MAX_WASM_STACK_SIZE.
    kprint_async_runtime::spawn_blocking(move || {
      let mut instance = match create(host_format_tx) {
        Ok(instance) => {
          if initialize_tx.send(Ok(())).is_err() {
            return; // disconnected
          }
          instance
        }
        Err(err) => {
          let _ = initialize_tx.send(Err(err));
          return; // quit
        }
      };
      let mut first_on_instance = true;
      while let Ok(message) = rx.recv() {
        let (request, response) = match message {
          WasmPluginRequest::Format(request, response) => (request, response),
          WasmPluginRequest::ReleaseConfig(config_id) => {
            if let Err(err) = instance.release_config(config_id) {
              log(&format!("Error releasing config {:?}: {:#}", config_id, err));
            }
            continue;
          }
        };
        let start = Instant::now();
        // the work interpreting takes, which compiling is weighed against,
        // rather than how long it took, which includes waiting for a CPU
        // (ex. on a busy machine) and for the other plugins it asks to format
        let start_cpu = thread_cpu_time();
        let host_format_start = host_format_nanos.load(Ordering::Relaxed);
        let result = instance.format_text(
          &request.file_path,
          &request.file_bytes,
          request.range.clone(),
          &request.config,
          &request.override_config,
          request.token.clone(),
        );
        if result.is_ok() && !request.token.is_cancelled() {
          let nanos = match start_cpu.zip(thread_cpu_time()) {
            Some((start_cpu, end_cpu)) => end_cpu.saturating_sub(start_cpu).as_nanos() as u64,
            None => {
              let host_format = host_format_nanos.load(Ordering::Relaxed) - host_format_start;
              (start.elapsed().as_nanos() as u64).saturating_sub(host_format)
            }
          };
          run.lock().record(
            FormatRate {
              bytes: request.file_bytes.len() as u64,
              nanos,
            },
            first_on_instance,
          );
          first_on_instance = false;
        }
        if response.send(result).is_err() {
          break; // disconnected
        }
      }
    });

    // wait for initialization
    initialize_rx.await??;

    log_debug!(
      self.environment,
      "Created instance of {} in {}ms",
      self.info.name,
      start_instant.elapsed().as_millis() as u64
    );
    let sender = Rc::new(tx);
    let mut senders = self.instance_senders.borrow_mut();
    senders.retain(|sender| sender.strong_count() > 0);
    senders.push(Rc::downgrade(&sender));
    Ok(WasmPluginSenderWithState {
      sender,
      instance_state_cell,
      engine,
    })
  }

  fn cancel_adaptive_compile(&self) {
    if let Some(task) = self.adaptive_compile.get() {
      task.abort();
    }
  }

  /// An already compiled module costs nothing to compile, even near the
  /// end of a run or with no remaining compile slots. Probe at most every
  /// 10 ms and use the cache-only loader so a miss cannot start compilation.
  async fn adopt_cached_native(&self) {
    if self.formatting.engine() != FormatEngine::Interpreter
      || self.adaptive_compile.get().is_some()
      || self.last_probe.get().is_some_and(|at| at.elapsed() < Duration::from_millis(10))
      || engine_choice::forced(&self.environment).is_some()
    {
      return;
    }
    self.last_probe.set(Some(Instant::now()));
    match (self.formatting.load_cached_native)().await {
      Ok(Some(module)) => {
        self.formatting.native.set(module).await;
        log_debug!(self.environment, "Using newly cached native code for {}", self.info.name);
      }
      Ok(None) => {}
      Err(err) => log_debug!(self.environment, "Ignoring invalid native code for {}: {:#}", self.info.name, err),
    }
  }

  /// Revisit the estimate using this run's measured interpreter speed. A CLI
  /// batch may already be compiling or may have missed a busy worker. Look
  /// for published code before retrying through the same admission lock.
  fn compile_once_it_pays_off(&self) {
    let choice = self.formatting.chosen.get();
    if self.adaptive_compile.get().is_some() || self.formatting.has_native_code() {
      return;
    }
    let interpreted = *self.interpreted.lock();
    let pays_off = match choice {
      Some(choice) => {
        let compiler_threads = match choice.promotion {
          Some(Promotion::Adaptive { compiler_threads }) => compiler_threads,
          // Detached warming has one low-priority thread.
          Some(Promotion::Detached) => 1,
          Some(Promotion::OnReuse) | None => return,
        };
        let MetadataModule::Interpreted(module) = &self.interpreter.module else {
          return;
        };
        // Instances are created on demand and pooled. Use the observed
        // concurrency, not a dip when several files finish together.
        let formatters = self.instance_senders.borrow().len().max(1);
        self.formatting.costs().compiling_pays_off(
          module.wasm_len() as u64,
          choice.bytes_to_format.saturating_sub(interpreted.rate.bytes),
          &interpreted.steady_rate(),
          formatters,
          compiler_threads,
        )
      }
      // Editors have no file list. Use the time spent interpreting instead.
      None => Duration::from_nanos(interpreted.rate.nanos) >= self.compile_after,
    };
    if !pays_off {
      return;
    }
    if engine_choice::forced(&self.environment).is_some() {
      return;
    }
    if choice.is_some_and(|choice| matches!(choice.promotion, Some(Promotion::Adaptive { .. }))) {
      // Reuse the supervised loader while formatting continues. Dropping
      // its future cancels compilation when the run finishes first.
      log_debug!(
        self.environment,
        "Compiling {} while formatting after {} interpreted bytes",
        self.info.name,
        interpreted.rate.bytes
      );
      let native = self.formatting.native.clone();
      let environment = self.environment.clone();
      let name = self.info.name.clone();
      self.adaptive_compile.get_or_init(|| {
        kprint_async_runtime::spawn(async move {
          if let Err(err) = native.get().await {
            log_debug!(environment, "Error compiling {} during formatting: {:#}", name, err);
          }
        })
      });
      return;
    }
    if !self.environment.background_wasm_enabled() || self.last_warm_request.get().is_some_and(|at| at.elapsed() < Duration::from_secs(60)) {
      return;
    }
    self.last_warm_request.set(Some(Instant::now()));
    self.environment.warm_wasm_cache(&[&self.formatting.native_module_path.with_extension("wasm")]);
  }
}

#[async_trait(?Send)]
impl<TEnvironment: Environment> InitializedPlugin for InitializedWasmPlugin<TEnvironment> {
  async fn license_text(&self) -> Result<String> {
    self.interpret(|instance| instance.license_text()).await
  }

  async fn resolved_config(&self, config: Arc<FormatConfig>) -> Result<String> {
    self
      .interpret_config("resolving configuration", config, |instance, config| instance.resolved_config(config))
      .await
  }

  async fn file_matching_info(&self, config: Arc<FormatConfig>) -> Result<FileMatchingInfo> {
    self
      .interpret_config("resolving file matching", config, |instance, config| instance.file_matching_info(config))
      .await
  }

  async fn config_diagnostics(&self, config: Arc<FormatConfig>) -> Result<Vec<ConfigurationDiagnostic>> {
    self
      .interpret_config("resolving configuration diagnostics", config, |instance, config| {
        instance.config_diagnostics(config)
      })
      .await
  }

  async fn check_config_updates(&self, message: CheckConfigUpdatesMessage) -> Result<Vec<ConfigChange>> {
    self.interpret(move |instance| instance.check_config_updates(&message)).await
  }

  async fn format_text(&self, request: InitializedPluginFormatRequest) -> FormatResult {
    if request.token.is_cancelled() {
      return Ok(None);
    }
    self.adopt_cached_native().await;
    let message = Arc::new(WasmPluginFormatMessage {
      file_path: request.file_path,
      file_bytes: request.file_text,
      range: request.range,
      config: request.config,
      override_config: request.override_config,
      token: request.token,
    });
    let instance_state = InstanceState {
      host_format_callback: request.on_host_format,
    };
    let result = self
      .with_instance(Some(instance_state), move |plugin_sender| {
        let message = message.clone();
        async move {
          let (tx, rx) = tokio::sync::oneshot::channel();
          plugin_sender.send(WasmPluginRequest::Format(message, tx))?;
          rx.await?.map_err(anyhow::Error::from)
        }
        .boxed_local()
      })
      .await
      .map_err(crate::plugins::anyhow_to_format_error);
    self.compile_once_it_pays_off();
    result
  }

  async fn release_config(&self, config_id: FormatConfigId) -> Result<()> {
    self.interpret(move |instance| instance.release_config(config_id)).await?;
    let mut senders = self.instance_senders.borrow_mut();
    senders.retain(|sender| match sender.upgrade() {
      Some(sender) => sender.send(WasmPluginRequest::ReleaseConfig(config_id)).is_ok(),
      None => false,
    });
    Ok(())
  }

  async fn shutdown(&self) {
    self.cancel_adaptive_compile();
  }
}

#[cfg(test)]
mod test {

  use std::cell::Cell;
  use std::path::Path;

  use kprint_async_runtime::FutureExt;

  use super::*;
  use crate::environment::TestEnvironment;
  use crate::test_helpers::WASM_PLUGIN_BYTES;

  fn test_plugin_info() -> Rc<PluginInfo> {
    Rc::new(
      serde_json::from_value(serde_json::json!({
        "name": "test-plugin",
        "version": "1.2.3",
        "configKey": "test-plugin",
        "helpUrl": "",
        "configSchemaUrl": "",
      }))
      .unwrap(),
    )
  }

  #[tokio::test]
  async fn configuration_trap_reports_the_plugin_operation_and_config_file() {
    let wasm = wat::parse_str(
      r#"(module
      (memory (export "memory") 1)
      (func (export "dprint_plugin_version_4"))
      (func (export "clear_shared_bytes") (param i32) (result i32) (i32.const 0))
      (func (export "register_config") (param i32))
      (func (export "get_config_diagnostics") (param i32) (result i32) unreachable))"#,
    )
    .unwrap();
    let mut plugin = interpreting_plugin(&TestEnvironment::new());
    plugin.interpreter = Arc::new(Interpreter::new(InterpretedModule::new(&wasm).unwrap(), Arc::new(|_| {})));
    let config = Arc::new(FormatConfig {
      id: FormatConfigId::from_raw(1),
      global: Default::default(),
      plugin: serde_json::from_value(serde_json::json!({
        "$configFile": { "path": "https://example.com/test.toml" }
      }))
      .unwrap(),
      base_dir: crate::environment::CanonicalizedPathBuf::new_for_testing("/"),
    });

    let err = plugin.config_diagnostics(config).await.unwrap_err();
    assert_eq!(
      format!("{err:#}"),
      "Wasm plugin test-plugin v1.2.3 failed while resolving configuration diagnostics (test-plugin.configFile: https://example.com/test.toml): wasm `unreachable` instruction executed"
    );
  }

  async fn format_text(plugin: &InitializedWasmPlugin<TestEnvironment>) -> FormatResult {
    plugin
      .format_text(InitializedPluginFormatRequest {
        real_file_path: PathBuf::from("/file.txt"),
        file_path: PathBuf::from("/file.txt"),
        file_text: b"text".to_vec(),
        range: None,
        config: Arc::new(FormatConfig {
          id: kprint_plugin_types::FormatConfigId::from_raw(1),
          global: Default::default(),
          plugin: Default::default(),
          base_dir: crate::environment::CanonicalizedPathBuf::new_for_testing("/"),
        }),
        override_config: Default::default(),
        on_host_format: Rc::new(|_| async { Ok(None) }.boxed_local()),
        token: Arc::new(kprint_plugin_types::NullCancellationToken),
      })
      .await
  }

  fn slow_plugin(environment: &TestEnvironment, promotion: Option<Promotion>) -> InitializedWasmPlugin<TestEnvironment> {
    let plugin = interpreting_plugin(environment);
    plugin.formatting.chosen.set(Some(Choice {
      engine: FormatEngine::Interpreter,
      bytes_to_format: 100 * 1024,
      promotion,
    }));
    plugin.interpreted.lock().rate = FormatRate {
      bytes: 1024,
      nanos: 10_000_000_000,
    };
    plugin
  }

  #[test]
  fn startup_on_each_instance_counts_as_progress_but_does_not_inflate_the_rate() {
    let mut run = Run::default();
    for _ in 0..3 {
      run.record(FormatRate { bytes: 400, nanos: 30_000_000 }, true);
      run.record(
        FormatRate {
          bytes: 32_000,
          nanos: 64_000_000,
        },
        false,
      );
    }
    assert_eq!(run.calls, 6);
    assert_eq!(run.rate.bytes, 97_200);
    assert_eq!(run.steady_rate().nanos_per_byte(), Some(2000));
    let costs = engine_choice::Costs::default();
    assert!(costs.compiling_pays_off(3_600_000, 2_300_000, &run.rate, 3, 4));
    assert!(!costs.compiling_pays_off(3_600_000, 2_300_000, &run.steady_rate(), 3, 4));
  }

  #[tokio::test]
  async fn optional_compile_failure_keeps_interpreting() {
    let environment = TestEnvironment::new();
    let plugin = slow_plugin(&environment, Some(Promotion::OnReuse));
    for _ in 0..2 {
      assert_eq!(format_text(&plugin).await.unwrap(), Some(b"text_formatted".to_vec()));
      assert_eq!(plugin.formatting.engine(), FormatEngine::Interpreter);
      assert!(plugin.formatting.chosen.get().unwrap().promotion.is_none());
    }
    assert!(environment.take_background_modules().is_empty());
  }

  #[tokio::test]
  async fn slow_interpretation_promotes_without_a_detached_worker() {
    let environment = TestEnvironment::new();
    let mut plugin = slow_plugin(&environment, Some(Promotion::Adaptive { compiler_threads: 4 }));
    let state = Rc::get_mut(&mut plugin.formatting).unwrap();
    state.native = Rc::new(LazyModule::new(Box::new(|| {
      async {
        let compiled = super::super::compile(WASM_PLUGIN_BYTES)?;
        super::super::WasmModuleCreator::default().create_from_serialized(&compiled.bytes)
      }
      .boxed_local()
    })));
    assert_eq!(plugin.formatting.engine(), FormatEngine::Interpreter);
    format_text(&plugin).await.unwrap();
    tokio::task::yield_now().await;
    assert_eq!(plugin.formatting.engine(), FormatEngine::Native);
    assert_eq!(format_text(&plugin).await.unwrap(), Some(b"text_formatted".to_vec()));
    assert!(environment.take_background_modules().is_empty());
  }

  #[tokio::test]
  async fn unfinished_adaptive_compile_is_cancelled_at_shutdown() {
    let environment = TestEnvironment::new();
    let mut plugin = slow_plugin(&environment, Some(Promotion::Adaptive { compiler_threads: 4 }));
    let state = Rc::get_mut(&mut plugin.formatting).unwrap();
    state.native = Rc::new(LazyModule::new(Box::new(|| std::future::pending().boxed_local())));
    format_text(&plugin).await.unwrap();
    tokio::task::yield_now().await;
    assert!(plugin.formatting.native.module.try_lock().is_err());
    plugin.shutdown().await;
    tokio::task::yield_now().await;
    assert!(plugin.formatting.native.module.try_lock().is_ok());
    assert!(environment.take_background_modules().is_empty());
  }

  #[tokio::test]
  async fn slow_interpretation_cannot_bypass_a_zero_compile_budget() {
    let environment = TestEnvironment::new();
    let plugin = slow_plugin(&environment, None);
    format_text(&plugin).await.unwrap();
    assert!(plugin.adaptive_compile.get().is_none());
    assert!(environment.take_background_modules().is_empty());
  }

  #[tokio::test]
  async fn slow_interpretation_rechecks_the_worker_cache_during_the_run() {
    use crate::environment::FileSystemEnvironment;
    let environment = TestEnvironment::new();
    let mut plugin = slow_plugin(&environment, Some(Promotion::Detached));
    let state = Rc::get_mut(&mut plugin.formatting).unwrap();
    let env = environment.clone();
    state.load_cached_native = Box::new(move || {
      let env = env.clone();
      async move {
        if !env.path_exists("/plugin.cwasm") {
          return Ok(None);
        }
        let bytes = env.read_file_bytes("/plugin.cwasm")?;
        super::super::WasmModuleCreator::default().create_from_serialized(&bytes).map(Some)
      }
      .boxed_local()
    });
    // The initial batch missed a busy worker. Retry once when the estimate changes.
    format_text(&plugin).await.unwrap();
    format_text(&plugin).await.unwrap();
    assert_eq!(environment.take_background_modules(), vec![PathBuf::from("/plugin.wasm")]);
    assert_eq!(plugin.formatting.engine(), FormatEngine::Interpreter);
    environment.write_file_bytes("/plugin.wasm", WASM_PLUGIN_BYTES).unwrap();
    environment.compile_cached_module(Path::new("/plugin.wasm"));
    plugin.last_probe.set(None);
    format_text(&plugin).await.unwrap();
    assert_eq!(plugin.formatting.engine(), FormatEngine::Native);
    assert_eq!(format_text(&plugin).await.unwrap(), Some(b"text_formatted".to_vec()));
    assert!(plugin.formatting.native.is_loaded());
    assert!(environment.take_background_modules().is_empty());
  }

  #[tokio::test]
  async fn uses_published_code_even_when_no_new_compile_would_pay_off_or_be_allowed() {
    let environment = TestEnvironment::new();
    let mut plugin = interpreting_plugin(&environment);
    // One four-byte file, no spare compile slots and a cached negative lookup.
    assert_eq!(plugin.formatting.engine(), FormatEngine::Interpreter);
    format_text(&plugin).await.unwrap();
    assert_eq!(plugin.interpreted.lock().calls, 1);
    let state = Rc::get_mut(&mut plugin.formatting).unwrap();
    state.load_cached_native = Box::new(|| {
      async {
        let compiled = super::super::compile(WASM_PLUGIN_BYTES)?;
        super::super::WasmModuleCreator::default().create_from_serialized(&compiled.bytes).map(Some)
      }
      .boxed_local()
    });
    plugin.last_probe.set(None);
    assert_eq!(format_text(&plugin).await.unwrap(), Some(b"text_formatted".to_vec()));
    assert_eq!(plugin.native.lock().calls, 1);
    assert_eq!(plugin.interpreted.lock().calls, 1);
    assert!(plugin.adaptive_compile.get().is_none());
    assert!(environment.take_background_modules().is_empty());
  }

  #[tokio::test]
  async fn fast_interpretation_does_not_retry_the_initial_batch() {
    let environment = TestEnvironment::new();
    let mut plugin = interpreting_plugin(&environment);
    plugin.formatting.chosen.set(Some(Choice {
      engine: FormatEngine::Interpreter,
      bytes_to_format: 33 * 1024 * 1024,
      promotion: Some(Promotion::Detached),
    }));
    // Even if the editor threshold was crossed, the remaining megabyte is cheap.
    plugin.compile_after = Duration::ZERO;
    plugin.interpreted.lock().rate = FormatRate {
      bytes: 32 * 1024 * 1024,
      nanos: 32 * 1024 * 1024 * 100,
    };
    format_text(&plugin).await.unwrap();
    assert!(environment.take_background_modules().is_empty());
    assert_eq!(plugin.formatting.engine(), FormatEngine::Interpreter);
  }

  #[tokio::test]
  async fn editor_requests_one_detached_compile_after_its_threshold() {
    let environment = TestEnvironment::new();
    let mut plugin = interpreting_plugin(&environment);
    plugin.formatting.chosen.set(None);
    plugin.compile_after = Duration::from_secs(3600);
    format_text(&plugin).await.unwrap();
    assert!(environment.take_background_modules().is_empty());
    plugin.compile_after = Duration::ZERO;
    format_text(&plugin).await.unwrap();
    format_text(&plugin).await.unwrap();
    plugin.shutdown().await;
    assert_eq!(environment.take_background_modules(), vec![PathBuf::from("/plugin.wasm")]);
    assert!(!plugin.formatting.native.is_loaded());
  }

  #[tokio::test]
  async fn a_forced_interpreter_is_kept_for_the_run() {
    let environment = TestEnvironment::new();
    environment.set_env_var("KPRINT_WASM_FORMAT_ENGINE", Some("interpreter"));
    let load_native: LoadModule<WasmModule> = Box::new(|| async { Err(anyhow!("not compiled in this test")) }.boxed_local());
    let formatting = Rc::new(Formatting {
      native: Rc::new(LazyModule::new(load_native)),
      load_cached_native: Box::new(|| async { Ok(None) }.boxed_local()),
      invalid_native: Cell::new(false),
      native_module_path: PathBuf::from("/plugin.cwasm"),
      native_exists: Cell::new(None),
      costs: Default::default(),
      format_rate_path: PathBuf::from("/plugin.rate.json"),
      chosen: Cell::new(Some(Choice {
        engine: FormatEngine::Interpreter,
        bytes_to_format: 4,
        promotion: None,
      })),
      environment: environment.clone(),
    });
    let log: LogFn = Arc::new(|_| {});
    let interpreter = Arc::new(Interpreter::new(InterpretedModule::new(WASM_PLUGIN_BYTES).unwrap(), log));
    let mut plugin = InitializedWasmPlugin::new(test_plugin_info(), interpreter, formatting.clone(), environment.clone());
    plugin.compile_after = Duration::ZERO;
    assert_eq!(format_text(&plugin).await.unwrap(), Some(b"text_formatted".to_vec()));
    tokio::task::yield_now().await;
    // the interpreter was asked for, so it doesn't compile in the background
    assert!(environment.take_background_modules().is_empty());
    assert_eq!(formatting.engine(), FormatEngine::Interpreter);
    drop(plugin);
    // and it keeps how fast the plugin formatted
    let rate = engine_choice::read_rates(&environment, Path::new("/plugin.rate.json")).interpreted;
    assert_eq!(rate.bytes, 4);
  }

  #[tokio::test]
  async fn a_released_config_is_registered_again_in_every_instance() {
    let environment = TestEnvironment::new();
    let load_native: LoadModule<WasmModule> = Box::new(|| async { Err(anyhow!("not compiled in this test")) }.boxed_local());
    let formatting = Rc::new(Formatting {
      native: Rc::new(LazyModule::new(load_native)),
      load_cached_native: Box::new(|| async { Ok(None) }.boxed_local()),
      invalid_native: Cell::new(false),
      native_module_path: PathBuf::from("/plugin.cwasm"),
      native_exists: Cell::new(None),
      costs: Default::default(),
      format_rate_path: PathBuf::from("/plugin.rate.json"),
      chosen: Cell::new(Some(Choice {
        engine: FormatEngine::Interpreter,
        bytes_to_format: 4,
        promotion: None,
      })),
      environment: environment.clone(),
    });
    let log: LogFn = Arc::new(|_| {});
    let interpreter = Arc::new(Interpreter::new(InterpretedModule::new(WASM_PLUGIN_BYTES).unwrap(), log));
    let plugin = InitializedWasmPlugin::new(test_plugin_info(), interpreter, formatting.clone(), environment.clone());
    let config = Arc::new(FormatConfig {
      id: FormatConfigId::from_raw(1),
      global: Default::default(),
      plugin: Default::default(),
      base_dir: crate::environment::CanonicalizedPathBuf::new_for_testing("/"),
    });
    assert_eq!(
      plugin.resolved_config(config.clone()).await.unwrap(),
      r#"{"ending":"formatted","lineWidth":120}"#
    );
    assert_eq!(format_text(&plugin).await.unwrap(), Some(b"text_formatted".to_vec()));
    assert_eq!(plugin.pending_instances.borrow().len(), 1);
    assert_eq!(plugin.instance_senders.borrow().len(), 1);
    plugin.release_config(config.id).await.unwrap();
    assert_eq!(
      plugin.resolved_config(config.clone()).await.unwrap(),
      r#"{"ending":"formatted","lineWidth":120}"#
    );
    assert_eq!(format_text(&plugin).await.unwrap(), Some(b"text_formatted".to_vec()));
    assert_eq!(plugin.pending_instances.borrow().len(), 1);
    plugin.pending_instances.borrow_mut().clear();
    plugin.release_config(config.id).await.unwrap();
    assert_eq!(plugin.instance_senders.borrow().len(), 0);
  }

  /// A module that fails to load the first time, and the count of times it
  /// was loaded.
  fn module_failing_to_load_once(load_failure_retry_after: Duration) -> (LazyModule<u32>, Rc<Cell<usize>>) {
    let loads = Rc::new(Cell::new(0));
    let load: LoadModule<u32> = Box::new({
      let loads = loads.clone();
      move || {
        loads.set(loads.get() + 1);
        let result = if loads.get() == 1 { Err(anyhow!("no network")) } else { Ok(1) };
        async move { result }.boxed_local()
      }
    });
    let mut module = LazyModule::new(load);
    module.load_failure_retry_after = load_failure_retry_after;
    (module, loads)
  }

  #[tokio::test]
  async fn returns_a_load_failure_again_until_it_may_be_retried() {
    let (module, loads) = module_failing_to_load_once(LOAD_FAILURE_RETRY_AFTER);
    assert_eq!(module.get().await.err().unwrap().to_string(), "no network");
    assert_eq!(module.get().await.err().unwrap().to_string(), "no network");
    assert!(!module.is_loaded());
    assert_eq!(loads.get(), 1);

    // once it may be retried, ex. in a long running `dprint lsp`
    let (module, loads) = module_failing_to_load_once(Duration::ZERO);
    assert!(module.get().await.is_err());
    assert!(module.get().await.is_ok());
    assert!(module.get().await.is_ok());
    assert!(module.is_loaded());
    assert_eq!(loads.get(), 2);
  }

  fn interpreting_plugin(environment: &TestEnvironment) -> InitializedWasmPlugin<TestEnvironment> {
    let load_native: LoadModule<WasmModule> = Box::new(|| async { Err(anyhow!("not compiled in this test")) }.boxed_local());
    let formatting = Rc::new(Formatting {
      native: Rc::new(LazyModule::new(load_native)),
      load_cached_native: Box::new(|| async { Ok(None) }.boxed_local()),
      invalid_native: Cell::new(false),
      native_module_path: PathBuf::from("/plugin.cwasm"),
      native_exists: Cell::new(None),
      costs: Default::default(),
      format_rate_path: PathBuf::from("/plugin.rate.json"),
      chosen: Cell::new(Some(Choice {
        engine: FormatEngine::Interpreter,
        bytes_to_format: 4,
        promotion: None,
      })),
      environment: environment.clone(),
    });
    let log: LogFn = Arc::new(|_| {});
    let interpreter = Arc::new(Interpreter::new(InterpretedModule::new(WASM_PLUGIN_BYTES).unwrap(), log));
    InitializedWasmPlugin::new(test_plugin_info(), interpreter, formatting, environment.clone())
  }

  fn critical_error(message: &'static str) -> anyhow::Error {
    CriticalFormatError(FormatError::new(message)).into()
  }

  async fn retry_after_a_critical_error(plugin: &InitializedWasmPlugin<TestEnvironment>, after_restart: fn() -> anyhow::Error) -> (anyhow::Error, usize) {
    let attempts = Rc::new(Cell::new(0));
    let err = plugin
      .with_instance(None, {
        let attempts = attempts.clone();
        move |_| {
          attempts.set(attempts.get() + 1);
          let err = if attempts.get() == 1 { critical_error("trapped") } else { after_restart() };
          async move { Err::<(), _>(err) }.boxed_local()
        }
      })
      .await
      .err()
      .unwrap();
    (err, attempts.get())
  }

  #[tokio::test]
  async fn an_ordinary_error_after_a_restart_stays_ordinary() {
    let environment = TestEnvironment::new();
    let plugin = interpreting_plugin(&environment);
    let (err, attempts) = retry_after_a_critical_error(&plugin, || anyhow!("Did error.")).await;
    assert_eq!(attempts, 2);
    assert!(crate::plugins::maybe_critical_format_error(&err).is_none());
    assert_eq!(err.to_string(), "Did error.");
    assert_eq!(plugin.pending_instances.borrow().len(), 1);
  }

  #[tokio::test]
  async fn a_critical_error_after_a_restart_reports_both_failures() {
    let environment = TestEnvironment::new();
    let plugin = interpreting_plugin(&environment);
    let (err, attempts) = retry_after_a_critical_error(&plugin, || critical_error("trapped again")).await;
    assert_eq!(attempts, 2);
    assert!(crate::plugins::maybe_critical_format_error(&err).is_some());
    assert_eq!(
      err.to_string(),
      concat!(
        "test-plugin failed, then failed again after a restart. ",
        "This may be a bug in the plugin, the kprint cli is out of date, or the plugin is out of date.\n",
        "Original error: trapped\n",
        "Error after restart: trapped again",
      )
    );
    assert!(plugin.pending_instances.borrow().is_empty());
  }
  #[tokio::test]
  async fn a_stack_overflow_drops_the_instance_without_retrying() {
    let environment = TestEnvironment::new();
    let plugin = interpreting_plugin(&environment);
    let attempts = Rc::new(Cell::new(0));
    let err = plugin
      .with_instance(None, {
        let attempts = attempts.clone();
        move |_| {
          attempts.set(attempts.get() + 1);
          async { Err::<(), _>(CriticalFormatError(FormatError::new(super::super::instance::WasmStackOverflowError)).into()) }.boxed_local()
        }
      })
      .await
      .err()
      .unwrap();
    assert_eq!(attempts.get(), 1);
    assert!(crate::plugins::maybe_critical_format_error(&err).is_none());
    assert_eq!(
      err.to_string(),
      "test-plugin ran out of stack, which happens when the code is nested too deeply."
    );
    assert!(plugin.pending_instances.borrow().is_empty());
    let result = plugin.with_instance(None, |_| async { Ok(()) }.boxed_local()).await;
    assert!(result.is_ok());
    assert_eq!(plugin.pending_instances.borrow().len(), 1);
  }

  #[tokio::test]
  async fn a_stack_overflow_after_restart_stays_a_file_error() {
    let environment = TestEnvironment::new();
    let plugin = interpreting_plugin(&environment);
    let (err, attempts) = retry_after_a_critical_error(&plugin, || {
      CriticalFormatError(FormatError::new(super::super::instance::WasmStackOverflowError)).into()
    })
    .await;
    assert_eq!(attempts, 2);
    assert!(crate::plugins::maybe_critical_format_error(&err).is_none());
    assert!(plugin.pending_instances.borrow().is_empty());
  }
}
