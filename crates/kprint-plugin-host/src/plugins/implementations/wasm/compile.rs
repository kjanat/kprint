use anyhow::Result;

use super::compile_worker::WasmSetupStep;
use super::create_identity_import_object;
use super::create_wasm_plugin_instance;
use super::instance::WasmHostState;
use super::load_instance::WasmModuleCreator;
use super::load_instance::load_instance;
use crate::plugins::CompilationResult;

/// A single-threaded compiler for cache warming. It never instantiates the plugin.
pub struct SerialWasmCompiler(WasmModuleCreator);

impl Default for SerialWasmCompiler {
  fn default() -> Self {
    Self(WasmModuleCreator::new_serial())
  }
}

impl SerialWasmCompiler {
  pub fn compile_for_cache(&self, environment: &impl crate::environment::PluginEnvironment, dir: &std::path::Path, wasm_bytes: &[u8]) -> Result<Vec<u8>> {
    use crate::utils::thread_cpu_time;
    let start = thread_cpu_time();
    let bytes = self.compile(wasm_bytes)?;
    if let Some((start, end)) = start.zip(thread_cpu_time()) {
      super::engine_choice::record_compile(environment, dir, wasm_bytes.len(), end.saturating_sub(start));
    }
    Ok(bytes)
  }

  pub fn compile(&self, wasm_bytes: &[u8]) -> Result<Vec<u8>> {
    let module = self.0.create_from_wasm_bytes(wasm_bytes)?;
    Ok(module.inner().serialize()?)
  }
}

/// Compiles a Wasm module.
pub fn compile(wasm_bytes: &[u8]) -> Result<CompilationResult> {
  compile_with_steps(wasm_bytes, true, &mut |_| {})
}

/// Compiles a Wasm module, calling `on_step` as each step of the setup starts.
/// `optimize: false` compiles without Cranelift's optimizations, which is a
/// fallback for when an optimized compile stalls.
pub fn compile_with_steps(wasm_bytes: &[u8], optimize: bool, on_step: &mut dyn FnMut(WasmSetupStep)) -> Result<CompilationResult> {
  let wasm_module_creator = if optimize {
    WasmModuleCreator::default()
  } else {
    WasmModuleCreator::new_unoptimized()
  };
  on_step(WasmSetupStep::Compile);
  let module = wasm_module_creator.create_from_wasm_bytes(wasm_bytes)?;

  // cache the serialized native artifact so it can be loaded without recompiling
  on_step(WasmSetupStep::Serialize);
  let bytes: Vec<u8> = match module.inner().serialize() {
    Ok(bytes) => bytes,
    Err(err) => anyhow::bail!("Error serializing wasm module: {:#}", err),
  };

  // load the plugin and get the info
  fn plugin_info(module: &super::WasmModule, on_step: &mut dyn FnMut(WasmSetupStep)) -> Result<kprint_plugin_types::PluginInfo> {
    let linker = create_identity_import_object(module.version(), module.engine())?;
    let mut store = module.new_store(WasmHostState::Empty);
    on_step(WasmSetupStep::Instantiate);
    let instance = load_instance(&mut store, module, &linker)?;
    let mut instance = create_wasm_plugin_instance(store, instance)?;
    on_step(WasmSetupStep::PluginInfo);
    instance.plugin_info()
  }
  let plugin_info = match plugin_info(&module, on_step) {
    Ok(info) => info,
    Err(err) => match plugin_info(&module.clone().with_initializes_on_start(true), on_step) {
      Ok(info) if super::load_instance::plugin_initializes_on_start(&info) => info,
      _ => return Err(err),
    },
  };
  Ok(CompilationResult { bytes, plugin_info })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn serial_artifacts_load_in_the_foreground_engine() {
    let bytes = SerialWasmCompiler::default().compile(crate::test_helpers::WASM_PLUGIN_BYTES).unwrap();
    WasmModuleCreator::default().create_from_serialized(&bytes).unwrap();
  }

  #[test]
  fn reports_instantiation_before_plugin_info_on_retry() {
    let wasm = wat::parse_str(
      r#"(module
      (memory (export "memory") 1)
      (func (export "dprint_plugin_version_4"))
      (func (export "_initialize") unreachable))"#,
    )
    .unwrap();
    let mut steps = Vec::new();
    assert!(compile_with_steps(&wasm, true, &mut |step| steps.push(step)).is_err());
    assert_eq!(
      steps,
      vec![
        WasmSetupStep::Compile,
        WasmSetupStep::Serialize,
        WasmSetupStep::Instantiate,
        WasmSetupStep::Instantiate,
        WasmSetupStep::PluginInfo
      ]
    );
  }
}
