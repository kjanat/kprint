pub use kprint_host_api::environment::*;
pub use native::HeadlessServices;
pub use native::NativeEnvironment;
pub use native::NativeServices;
/// Prefer the kprint spelling, even when explicitly set to an empty value.
pub fn read_env<T>(name: &str, get: impl Fn(&str) -> Option<T>) -> Option<T> {
  get(name).or_else(|| get(&format!("DPRINT_{}", name.strip_prefix("KPRINT_")?)))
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
