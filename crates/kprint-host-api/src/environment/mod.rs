mod canonicalized_path_buf;
#[macro_use]
mod traits;
pub use canonicalized_path_buf::*;
pub use traits::*;

/// Empty configuration overrides are unset. Other variables keep their
/// individual empty-value semantics, including certificate settings.
pub fn read_env<T: AsRef<std::ffi::OsStr>>(name: &str, get: impl Fn(&str) -> Option<T>) -> Option<T> {
  lookup(name, get).map(|(_, value)| value)
}

fn lookup<T: AsRef<std::ffi::OsStr>>(name: &str, get: impl Fn(&str) -> Option<T>) -> Option<(bool, T)> {
  let config = matches!(name, "KPRINT_CONFIG_DIR" | "KPRINT_CONFIG_DISCOVERY");
  let value = |key: &str| get(key).filter(|v| !config || !v.as_ref().as_encoded_bytes().iter().all(u8::is_ascii_whitespace));
  value(name)
    .map(|v| (false, v))
    .or_else(|| value(&format!("DPRINT_{}", name.strip_prefix("KPRINT_")?)).map(|v| (true, v)))
}

pub fn read_env_with_label<T: AsRef<std::ffi::OsStr>>(name: &'static str, get: impl Fn(&str) -> Option<T>) -> Option<(std::borrow::Cow<'static, str>, T)> {
  let (legacy, value) = lookup(name, get)?;
  let label = if legacy { format!("legacy fallback for {name}").into() } else { name.into() };
  Some((label, value))
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::ffi::OsString;

  #[derive(Clone, Debug)]
  struct ExactHost;

  impl EnvironmentVariables for ExactHost {
    fn env_var(&self, name: &str) -> Option<OsString> {
      match name {
        "DPRINT_WASM_COMPILE_TIMEOUT" => Some("45".into()),
        "DPRINT_MAX_THREADS" => Some("1".into()),
        _ => None,
      }
    }
  }

  #[kprint_async_runtime::async_trait]
  impl ConcurrencyEnvironment for ExactHost {
    fn available_parallelism(&self) -> Option<std::num::NonZeroUsize> {
      std::num::NonZeroUsize::new(8)
    }

    async fn cpu_usage(&self) -> u8 {
      0
    }
  }

  #[test]
  fn exact_host_retains_legacy_thread_budget() {
    assert_eq!(ExactHost.max_threads(), 1);
  }

  #[test]
  fn exact_host_retains_legacy_compile_timeout() {
    let (label, value) = ExactHost.env_var_with_label("KPRINT_WASM_COMPILE_TIMEOUT").unwrap();
    assert_eq!(value, "45");
    assert_eq!(label, "legacy fallback for KPRINT_WASM_COMPILE_TIMEOUT");
  }
}
