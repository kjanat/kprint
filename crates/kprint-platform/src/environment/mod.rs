pub use kprint_host_api::environment::*;
pub use native::HeadlessServices;
pub use native::NativeEnvironment;
pub use native::NativeServices;
/// Prefer the kprint spelling, even when explicitly set to an empty value.
pub fn read_env<T>(name: &str, get: impl Fn(&str) -> Option<T>) -> Option<T> {
  lookup(name, get).map(|(_, value)| value)
}

fn lookup<T>(name: &str, get: impl Fn(&str) -> Option<T>) -> Option<(bool, T)> {
  get(name)
    .map(|v| (false, v))
    .or_else(|| get(&format!("DPRINT_{}", name.strip_prefix("KPRINT_")?)).map(|v| (true, v)))
}

pub fn read_env_with_label<T>(name: &'static str, get: impl Fn(&str) -> Option<T>) -> Option<(std::borrow::Cow<'static, str>, T)> {
  let (legacy, value) = lookup(name, get)?;
  let label = if legacy { format!("legacy fallback for {name}").into() } else { name.into() };
  Some((label, value))
}

mod cache_dir;
mod file_change_id;
mod native;
#[cfg(test)]
pub type RealEnvironment = NativeEnvironment<HeadlessServices>;
#[cfg(test)]
pub use kprint_test_support::environment::TestEnvironment;
#[cfg(test)]
pub use kprint_test_support::environment::TestEnvironmentBuilder;
