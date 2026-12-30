//! Best-effort native cache warming. Only the CLI starts a detached worker.
//! The worker compiles cached Wasm bytes without instantiating plugin code.
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::process::ExitCode;
use std::process::Stdio;
use std::time::Duration;

use crate::environment::RealEnvironmentOptions;
use crate::environment::create_real_environment;
use crate::plugins::SerialWasmCompiler;
use crate::plugins::plugin_cache_dir;
use crate::utils::LogLevel;
use crate::utils::get_sha256_checksum;

pub const ARG: &str = "--kprint-warm-wasm-cache";
const MAX_SECONDS: u64 = 60;
const MAX_BYTES: u64 = 32 * 1024 * 1024;

pub(crate) fn allowed() -> bool {
  let ci = [
    "CI",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "TF_BUILD",
    "BUILDKITE",
    "CIRCLECI",
    "CF_PAGES",
    "WORKERS_CI",
  ]
  .iter()
  .any(|key| std::env::var_os(key).is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")));
  enabled(ci, std::env::var_os("KPRINT_WASM_BACKGROUND_COMPILE").as_deref())
}

fn enabled(ci: bool, value: Option<&OsStr>) -> bool {
  match value {
    None => !ci,
    Some(value) => value == "1" || value.eq_ignore_ascii_case("true"),
  }
}

// Separate from KPRINT_CACHE_DIR: two repositories using different caches
// must still share a single compiler. Never unlink an active lock file.
#[allow(clippy::disallowed_methods, reason = "The worker lock lives outside the configurable plugin cache")]
fn lock(name: &str) -> io::Result<File> {
  let dir = dirs::cache_dir().ok_or_else(|| io::Error::other("No user cache directory"))?.join("kprint");
  std::fs::create_dir_all(&dir)?;
  let mut options = File::options();
  #[cfg(windows)]
  {
    use std::os::windows::fs::OpenOptionsExt;
    // The exclusive share mode stays in force through inherited handles.
    options.share_mode(0);
  }
  let file = options.read(true).write(true).create(true).truncate(false).open(dir.join(name))?;
  file.try_lock()?;
  Ok(file)
}

#[allow(clippy::disallowed_methods, reason = "This bounded worker must survive the CLI, unlike an OwnedChild")]
pub(crate) fn launch(modules: &[&Path]) -> io::Result<()> {
  // Pass the admission lock as stdin. On Unix the inherited open file
  // description keeps the lock from spawn to exit. Windows file locks
  // aren't inherited, so the worker also enforces exclusion itself.
  let admission = lock("warm-launch.lock")?;
  let mut command = Command::new(std::env::current_exe()?);
  command.arg(ARG).args(modules.iter().filter_map(|p| p.file_name()));
  command.stdin(Stdio::from(admission)).stdout(Stdio::null()).stderr(Stdio::null());
  #[cfg(windows)]
  {
    use std::os::windows::process::CommandExt;
    // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | IDLE_PRIORITY_CLASS
    command.creation_flags(0x00000008 | 0x00000200 | 0x00000040);
  }
  let mut child = command.spawn()?;
  // Reap the child in long-lived editors. CLI shutdown never joins this thread.
  std::thread::Builder::new().spawn(move || {
    let _ = child.wait();
  })?;
  Ok(())
}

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
  let Ok(_guard) = lock("warm-worker.lock") else {
    return ExitCode::SUCCESS;
  };
  let Ok(environment) = create_real_environment(RealEnvironmentOptions {
    log_level: LogLevel::Silent,
    is_stdout_machine_readable: true,
  }) else {
    return ExitCode::FAILURE;
  };
  if !allowed() {
    return ExitCode::SUCCESS;
  }
  let dir = plugin_cache_dir(&environment);
  let compiler = SerialWasmCompiler::default();
  for name in std::env::args_os().skip(2) {
    let _ = warm(&compiler, &dir, &name);
  }
  ExitCode::SUCCESS
}

#[allow(
  clippy::disallowed_methods,
  reason = "Detached worker checks real cache files and publishes without replacing a concurrent writer"
)]
fn warm(compiler: &SerialWasmCompiler, dir: &Path, name: &OsStr) -> anyhow::Result<()> {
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
  let compiled = compiler.compile(&bytes)?;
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
  fn ci_requires_explicit_opt_in_and_local_runs_can_opt_out() {
    assert!(enabled(false, None));
    assert!(!enabled(true, None));
    for ci in [false, true] {
      for value in ["1", "true", "TRUE"] {
        assert!(enabled(ci, Some(OsStr::new(value))));
      }
      for value in ["0", "false", "", "invalid"] {
        assert!(!enabled(ci, Some(OsStr::new(value))));
      }
    }
  }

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
    let dir = tempfile::tempdir().unwrap();
    let bytes = include_bytes!("../../test-plugin/test_plugin.wasm");
    let name = format!("plugin-{}.wasm", &get_sha256_checksum(bytes)[..16]);
    let source = dir.path().join(&name);
    let dest = source.with_extension("cwasm");
    let compiler = SerialWasmCompiler::default();
    std::fs::write(&source, b"bad input").unwrap();
    warm(&compiler, dir.path(), OsStr::new(&name)).unwrap();
    assert!(!dest.exists());
    std::fs::write(&source, bytes).unwrap();
    warm(&compiler, dir.path(), source.as_os_str()).unwrap();
    assert!(!dest.exists());
    warm(&compiler, dir.path(), OsStr::new(&name)).unwrap();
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
    warm(&compiler, dir.path(), OsStr::new(&name)).unwrap();
    assert_eq!(std::fs::read(dest).unwrap(), b"already published");
  }
}
