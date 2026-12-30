//! Companion for native Wasm compilation. Never search PATH for this executable.
mod background;

use std::process::ExitCode;

use kprint_plugin_host as host;

fn main() -> ExitCode {
  let mut args = std::env::args_os().skip(1);
  let Some(mode) = args.next() else { return ExitCode::FAILURE };
  if mode == host::background::ARG {
    return background::run();
  }
  kprint_process_plugin::setup_exit_process_panic_hook();
  if mode == host::WASM_COMPILE_WORKER_ARG {
    std::process::exit(host::run_wasm_compile_worker(&args.collect::<Vec<_>>()));
  }
  if mode == host::background::CACHE_KEY_ARG {
    println!("{}", host::wasm_precompile_compatibility_hash());
    return ExitCode::SUCCESS;
  }
  ExitCode::FAILURE
}
