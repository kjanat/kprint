//! Launch policy and coordination shared by the CLI and its compiler.
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;

pub fn compiler_path(cli: &Path) -> std::path::PathBuf {
  cli.with_file_name(format!("kprint-compiler{}", std::env::consts::EXE_SUFFIX))
}

pub const ARG: &str = "--kprint-warm-wasm-cache";
pub fn allowed() -> bool {
  enabled(
    in_ci(|key| std::env::var_os(key)),
    std::env::var_os("KPRINT_WASM_BACKGROUND_COMPILE").as_deref(),
  )
}

pub(crate) fn in_ci(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
  [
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
  .any(|key| get(key).is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")))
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

pub fn worker_lock() -> io::Result<File> {
  lock("warm-worker.lock")
}

#[allow(clippy::disallowed_methods, reason = "This bounded worker must survive the CLI, unlike an OwnedChild")]
pub fn launch(modules: &[&Path]) -> io::Result<()> {
  // Pass the admission lock as stdin. On Unix the inherited open file
  // description keeps the lock from spawn to exit. Windows file locks
  // aren't inherited, so the worker also enforces exclusion itself.
  let admission = lock("warm-launch.lock")?;
  let mut command = Command::new(compiler_path(&std::env::current_exe()?));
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
}
