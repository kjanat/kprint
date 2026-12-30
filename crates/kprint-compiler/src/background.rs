//! Bounded, serial native cache warming. Never instantiate plugin code.
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use kprint_plugin_host::SerialWasmCompiler;
use kprint_plugin_host::background::allowed;
use kprint_plugin_host::background::worker_lock;
use kprint_plugin_host::environment::HeadlessServices;
use kprint_plugin_host::environment::NativeEnvironment;
use kprint_plugin_host::utils::get_sha256_checksum;

const MAX_SECONDS: u64 = 60;
const MAX_BYTES: u64 = 32 * 1024 * 1024;

fn timeout(seconds: Option<&str>) -> Duration {
  Duration::from_secs(seconds.and_then(|s| s.parse().ok()).filter(|s| *s > 0).unwrap_or(MAX_SECONDS).min(MAX_SECONDS))
}

pub fn run() -> ExitCode {
  // A hung compiler cannot cooperate with cancellation. Use an independent
  // watchdog for the entire batch, including setup and publication.
  let limit = timeout(std::env::var_os("KPRINT_WASM_COMPILE_TIMEOUT").as_deref().and_then(OsStr::to_str));
  std::thread::spawn(move || {
    std::thread::sleep(limit);
    #[cfg(unix)]
    // SAFETY: exit the entire worker immediately without running destructors.
    unsafe {
      libc::_exit(124);
    }
    #[cfg(not(unix))]
    std::process::exit(124);
  });
  #[cfg(unix)]
  // SAFETY: these calls affect only this single-purpose child process.
  unsafe {
    if libc::setsid() == -1 {
      return ExitCode::FAILURE;
    }
    libc::nice(15);
  }
  let Ok(_guard) = worker_lock() else {
    return ExitCode::SUCCESS;
  };
  if !allowed() {
    return ExitCode::SUCCESS;
  }
  let Ok(environment) = NativeEnvironment::new(HeadlessServices, env!("CARGO_PKG_VERSION")) else {
    return ExitCode::FAILURE;
  };
  let dir = kprint_plugin_host::native_plugin_cache_dir(&environment);
  let compiler = SerialWasmCompiler::default();
  for name in std::env::args_os().skip(2) {
    let _ = warm(&environment, &compiler, &dir, &name);
  }
  ExitCode::SUCCESS
}

#[allow(
  clippy::disallowed_methods,
  reason = "Detached worker checks real cache files and publishes without replacing a concurrent writer"
)]
fn warm(environment: &NativeEnvironment<HeadlessServices>, compiler: &SerialWasmCompiler, dir: &Path, name: &OsStr) -> anyhow::Result<()> {
  // Only accept a single cache filename, never caller-selected output paths.
  let path = Path::new(name);
  if path.file_name() != Some(name) || path.extension() != Some(OsStr::new("wasm")) {
    return Ok(());
  }
  let source = dir.join(path);
  let dest = source.with_extension("cwasm");
  if dest.try_exists()? || !source.symlink_metadata()?.is_file() {
    return Ok(());
  }
  let mut bytes = Vec::new();
  File::open(&source)?.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
  if bytes.len() as u64 > MAX_BYTES
    || !source
      .file_stem()
      .unwrap()
      .to_string_lossy()
      .ends_with(&format!("-{}", &get_sha256_checksum(&bytes)[..16]))
  {
    return Ok(());
  }
  let compiled = compiler.compile_for_cache(environment, dir, &bytes)?;
  let mut builder = tempfile::Builder::new();
  builder.prefix(".kprint-warm-");
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    // Match foreground cache creation, including the process umask.
    builder.permissions(std::fs::Permissions::from_mode(0o644));
  }
  let mut temp = builder.tempfile_in(dir)?;
  temp.write_all(&compiled)?;
  // Foreground recovery or cache clearing may have won during compilation.
  if source.try_exists()? {
    temp.persist_noclobber(dest)?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn timeout_can_only_shorten_the_worker_lifetime() {
    assert_eq!(timeout(Some("2")), Duration::from_secs(2));
    for value in [None, Some("0"), Some("300"), Some("invalid")] {
      assert_eq!(timeout(value), Duration::from_secs(MAX_SECONDS));
    }
  }

  #[test]
  #[allow(clippy::disallowed_methods, reason = "Exercise publication against a real cache directory")]
  fn only_publish_compiled_bytes_for_a_matching_cache_entry() {
    let environment = NativeEnvironment::new(HeadlessServices, env!("CARGO_PKG_VERSION")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let bytes = include_bytes!("../../test-plugin/test_plugin.wasm");
    let name = format!("plugin-{}.wasm", &get_sha256_checksum(bytes)[..16]);
    let source = dir.path().join(&name);
    let dest = source.with_extension("cwasm");
    let compiler = SerialWasmCompiler::default();
    std::fs::write(&source, b"bad input").unwrap();
    warm(&environment, &compiler, dir.path(), OsStr::new(&name)).unwrap();
    assert!(!dest.exists());
    std::fs::write(&source, bytes).unwrap();
    warm(&environment, &compiler, dir.path(), source.as_os_str()).unwrap();
    assert!(!dest.exists());
    warm(&environment, &compiler, dir.path(), OsStr::new(&name)).unwrap();
    assert!(dest.metadata().unwrap().len() > 0);
    #[cfg(unix)]
    {
      use std::os::unix::fs::OpenOptionsExt;
      use std::os::unix::fs::PermissionsExt;
      let reference = File::options()
        .create_new(true)
        .write(true)
        .mode(0o644)
        .open(dir.path().join("foreground"))
        .unwrap();
      assert_eq!(
        dest.metadata().unwrap().permissions().mode(),
        reference.metadata().unwrap().permissions().mode()
      );
    }
    std::fs::write(&dest, b"already published").unwrap();
    warm(&environment, &compiler, dir.path(), OsStr::new(&name)).unwrap();
    assert_eq!(std::fs::read(dest).unwrap(), b"already published");
  }
}
