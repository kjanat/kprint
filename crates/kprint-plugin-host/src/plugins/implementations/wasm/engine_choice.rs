//! Chooses how a Wasm plugin formats: interpreted, or compiled to native code.
//!
//! Compiling a plugin costs time in proportion to its module's size, and it
//! pays off when interpreting what the plugin formats would take longer.
//! Before a run formats anything, it adds up the bytes of the files each
//! plugin will format and chooses with `choose` (see `resolution.rs`). A
//! plugin compiled before formats natively, as loading its native code takes
//! milliseconds.
//!
//! The numbers are from formatting and compiling the plugins of
//! plugins.dprint.dev with wasmtime 43 (Cranelift) and wasmi 2:
//!
//! | plugin | module | compile, one thread | interpreted | native |
//! | --- | --- | --- | --- | --- |
//! | typescript 0.96.1 | 4.2 MB | 3.64s | 5.8 µs/byte | 0.74 µs/byte |
//! | json 0.23.0 | 0.5 MB | 0.63s | 2.1 µs/byte | 0.28 µs/byte |
//! | markdown 0.23.0 | 0.7 MB | 0.73s | 0.36 µs/byte | 0.07 µs/byte |

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;

use crate::environment::PluginEnvironment as Environment;

/// How a plugin formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatEngine {
  Interpreter,
  Native,
}

/// The CPU time Cranelift takes to compile one byte of a module: 0.80 to
/// 1.26 µs for the plugins measured.
const COMPILE_NANOS_PER_MODULE_BYTE: u64 = 900;

/// The CPU time the interpreter takes to format one byte, for a plugin that
/// hasn't formatted in the interpreter yet. Plugins differ a lot (0.36 to
/// 5.8 µs a byte), so after a run a plugin's own rate is kept (see
/// `FormatRate`). This is about the geometric mean of the measured ones,
/// which keeps the cost of a wrong guess about the same either way.
const DEFAULT_INTERPRETED_NANOS_PER_BYTE: u64 = 1600;

/// How many times faster native code formats than the interpreter: 5.4 to
/// 7.8 times for the plugins measured. Taking the low end only makes the
/// choice compile a little later.
const NATIVE_SPEEDUP: u64 = 6;

/// How every Wasm plugin without native code formats, when
/// `KPRINT_WASM_FORMAT_ENGINE` is set to `interpreter` or `native`.
pub fn forced(environment: &impl Environment) -> Option<FormatEngine> {
  let (label, value) = environment.env_var_with_label("KPRINT_WASM_FORMAT_ENGINE")?;
  match value.to_str().map(str::trim) {
    Some("interpreter") => Some(FormatEngine::Interpreter),
    Some("native") => Some(FormatEngine::Native),
    Some("auto" | "") => None,
    _ => {
      log_warn!(
        environment,
        "Ignoring {label}={}: expected auto, interpreter or native.",
        value.to_string_lossy()
      );
      None
    }
  }
}

/// CPU costs in ns/byte. Compilation is calibrated across modules on this
/// machine so the next *new* plugin benefits. Formatting is per plugin build.
#[derive(Clone, Copy, Debug, Default)]
pub struct Costs {
  pub rates: Rates,
  pub compile: Option<u64>,
}

impl Costs {
  pub fn read(environment: &impl Environment, path: &Path) -> Self {
    let rates = read_rates(environment, path);
    let compile = read_sample(environment, &compiler_path(path.parent().unwrap_or(Path::new(".")))).and_then(|sample| sample.nanos_per_byte());
    Self { rates, compile }
  }

  pub fn choose(&self, module_len: u64, bytes: u64) -> FormatEngine {
    let interpreted = self.rates.interpreted.nanos_per_byte().unwrap_or(DEFAULT_INTERPRETED_NANOS_PER_BYTE);
    if self.saves_time(module_len, bytes, interpreted) {
      FormatEngine::Native
    } else {
      FormatEngine::Interpreter
    }
  }

  /// While the compiler runs, the interpreter keeps consuming the input.
  /// With F active formatter threads and C compiler threads sharing CPU
  /// time, F/C units of interpreting finish per unit of compilation. Only
  /// the tail after publication can benefit from native code. Charge the
  /// full CPU cost of compiling against that tail, even on a busy machine.
  pub fn compiling_pays_off(&self, module_len: u64, remaining: u64, measured: &FormatRate, formatters: usize, compilers: usize) -> bool {
    let Some(rate) = measured.nanos_per_byte().filter(|rate| *rate > 0) else {
      return false;
    };
    let overlap = self.compile_time(module_len).as_nanos() * formatters as u128 / compilers.max(1) as u128;
    let consumed = overlap.div_ceil(rate as u128).min(remaining as u128) as u64;
    self.saves_time(module_len, remaining - consumed, rate)
  }

  fn saves_time(&self, module_len: u64, bytes: u64, interpreted: u64) -> bool {
    let native = self.rates.native.nanos_per_byte().unwrap_or(interpreted / NATIVE_SPEEDUP);
    bytes.saturating_mul(interpreted.saturating_sub(native)) > self.compile_time(module_len).as_nanos() as u64
  }

  pub fn compile_time(&self, module_len: u64) -> Duration {
    Duration::from_nanos(module_len.saturating_mul(self.compile.unwrap_or(COMPILE_NANOS_PER_MODULE_BYTE)))
  }
}

/// Keep old interpreter samples readable. A shared cache may contain timings
/// from another host even when the compiled code itself is compatible.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Rates {
  #[serde(flatten)]
  pub interpreted: FormatRate,
  #[serde(default)]
  pub native: FormatRate,
  #[serde(default)]
  machine: Option<u64>,
}

impl Rates {
  /// With no incremental cache, each full check repeats the formatter work.
  /// Require two substantial batches, even if a single one is too small to
  /// estimate throughput. Never credit more than the smaller batch twice.
  pub fn repeated_work(&self, bytes: u64) -> bool {
    let repeated = bytes.min(self.interpreted.bytes);
    if repeated < FormatRate::MIN_BYTES / 2 {
      return false;
    }
    match (self.interpreted.nanos_per_byte(), self.native.nanos_per_byte()) {
      (Some(interpreted), Some(native)) => native < interpreted,
      _ => true,
    }
  }
}

fn machine() -> u64 {
  use std::hash::Hash;
  static MACHINE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
  *MACHINE.get_or_init(|| {
    let mut hash = crate::utils::FastInsecureHasher::default();
    sysinfo::System::host_name().ok().hash(&mut hash);
    std::thread::available_parallelism().ok().hash(&mut hash);
    hash.finish()
  })
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormatRate {
  pub bytes: u64,
  pub nanos: u64,
}

impl FormatRate {
  /// Once this many bytes are counted, older runs count half, so the rate
  /// follows the files the plugin formats now.
  const MAX_BYTES: u64 = 64 * 1024 * 1024;

  /// The rate needs this many bytes before it's used, as the first files a
  /// plugin formats also pay for translating its functions.
  const MIN_BYTES: u64 = 64 * 1024;

  /// Or this much time: translating takes milliseconds, so a second of
  /// formatting is mostly the plugin's own work, however few bytes that was
  /// (ex. a plugin that sets up a lot for every file).
  const MIN_NANOS: u64 = 1_000_000_000;

  pub fn nanos_per_byte(&self) -> Option<u64> {
    (self.bytes > 0 && (self.bytes >= Self::MIN_BYTES || self.nanos >= Self::MIN_NANOS)).then(|| self.nanos / self.bytes)
  }

  /// Keep progress exact until the end of the run.
  pub fn record(&mut self, other: FormatRate) {
    self.bytes = self.bytes.saturating_add(other.bytes);
    self.nanos = self.nanos.saturating_add(other.nanos);
  }

  fn add(&mut self, other: FormatRate) {
    self.record(other);
    while self.bytes > Self::MAX_BYTES {
      self.bytes /= 2;
      self.nanos /= 2;
    }
  }
}

fn read_sample(environment: &impl Environment, path: &Path) -> Option<FormatRate> {
  serde_json::from_slice(&environment.read_file_bytes(path).ok()?).ok()
}

fn compiler_path(dir: &Path) -> std::path::PathBuf {
  dir.join(format!("compiler-{:016x}.json", machine()))
}

/// The compiler and the formatting process can finish in either order. Keep
/// their samples in separate files so neither overwrites the other's work.
pub fn record_compile(environment: &impl Environment, dir: &Path, len: usize, cpu: Duration) {
  if len == 0 || cpu.is_zero() {
    return;
  }
  let path = compiler_path(dir);
  let mut rate = read_sample(environment, &path).unwrap_or_default();
  rate.add(FormatRate {
    bytes: len as u64,
    nanos: cpu.as_nanos() as u64,
  });
  save(environment, &path, &rate);
}

pub fn read_rates(environment: &impl Environment, path: &Path) -> Rates {
  environment
    .read_file_bytes(path)
    .ok()
    .and_then(|bytes| serde_json::from_slice::<Rates>(&bytes).ok())
    .filter(|rates| rates.machine.is_none_or(|id| id == machine()))
    .unwrap_or_default()
}

pub fn add_to_rates(environment: &impl Environment, path: &Path, interpreted: FormatRate, native: FormatRate) {
  let mut rates = read_rates(environment, path);
  rates.machine = Some(machine());
  rates.interpreted.add(interpreted);
  rates.native.add(native);
  save(environment, path, &rates);
}

fn save(environment: &impl Environment, path: &Path, sample: &impl Serialize) {
  let Ok(bytes) = serde_json::to_vec(sample) else {
    return;
  };
  if let Err(err) = environment.atomic_write_file_bytes(path, &bytes) {
    log_debug!(environment, "Error writing {}: {:#}", path.display(), err);
  }
}

#[cfg(test)]
mod test {
  use super::*;

  const MB: u64 = 1024 * 1024;

  fn choose(module_len: u64, bytes: u64, rate: Option<&FormatRate>) -> FormatEngine {
    let mut costs = Costs::default();
    costs.rates.interpreted = rate.copied().unwrap_or_default();
    costs.choose(module_len, bytes)
  }

  #[test]
  fn compiles_once_interpreting_would_take_longer() {
    // a 4 MB module compiles in about 3.8s
    assert_eq!(choose(4 * MB, 0, None), FormatEngine::Interpreter);
    assert_eq!(choose(4 * MB, 100 * 1024, None), FormatEngine::Interpreter);
    // compiling saves about 2.8s of interpreting 2 MB
    assert_eq!(choose(4 * MB, 2 * MB, None), FormatEngine::Interpreter);
    // and about 5.6s of interpreting 4 MB
    assert_eq!(choose(4 * MB, 4 * MB, None), FormatEngine::Native);
  }

  #[test]
  fn a_plugin_slow_in_the_interpreter_compiles_sooner() {
    let slow = FormatRate { bytes: MB, nanos: MB * 5800 };
    assert_eq!(choose(4 * MB, MB, Some(&slow)), FormatEngine::Native);
    let fast = FormatRate { bytes: MB, nanos: MB * 360 };
    assert_eq!(choose(4 * MB, 4 * MB, Some(&fast)), FormatEngine::Interpreter);
  }

  #[test]
  fn a_rate_of_few_bytes_is_not_used() {
    let few = FormatRate {
      bytes: 1024,
      nanos: 1024 * 100_000,
    };
    assert_eq!(few.nanos_per_byte(), None);
    assert_eq!(choose(4 * MB, MB, Some(&few)), choose(4 * MB, MB, None));
  }

  #[test]
  fn a_rate_of_few_bytes_that_took_long_is_used() {
    // ex. dprint-plugin-tombi, which sets up a schema store for every file:
    // 39 files of 40 KB took 200s in the interpreter
    let slow = FormatRate {
      bytes: 40 * 1024,
      nanos: 200_000_000_000,
    };
    assert_eq!(slow.nanos_per_byte(), Some(200_000_000_000 / (40 * 1024)));
    // so formatting them again compiles, though the default rate wouldn't
    assert_eq!(choose(4 * MB, 40 * 1024, None), FormatEngine::Interpreter);
    assert_eq!(choose(4 * MB, 40 * 1024, Some(&slow)), FormatEngine::Native);
    // a rate of nothing has no rate
    assert_eq!(
      FormatRate {
        bytes: 0,
        nanos: 2_000_000_000
      }
      .nanos_per_byte(),
      None
    );
  }

  #[test]
  fn compiling_pays_off_for_what_is_left_at_the_measured_rate() {
    let slow = FormatRate {
      bytes: 1024,
      nanos: 10_000_000_000,
    };
    // 38 KB left, at 10s a KB
    assert!(Costs::default().compiling_pays_off(4 * MB, 38 * 1024, &slow, 1, 4));
    // nothing left
    assert!(!Costs::default().compiling_pays_off(4 * MB, 0, &slow, 1, 4));
    // too little measured to go by
    let short = FormatRate { bytes: 1024, nanos: 1_000_000 };
    assert!(!Costs::default().compiling_pays_off(4 * MB, 38 * 1024, &short, 1, 4));
    // at a rate the interpreter is fine for
    let fast = FormatRate { bytes: MB, nanos: MB * 360 };
    assert!(!Costs::default().compiling_pays_off(4 * MB, 38 * 1024, &fast, 1, 4));
  }

  #[test]
  fn repeated_full_checks_need_substantial_work_in_both_batches() {
    let mut costs = Costs::default();
    assert!(!costs.rates.repeated_work(MB));
    costs.rates.interpreted = FormatRate { bytes: 100, nanos: 100_000 };
    assert!(!costs.rates.repeated_work(MB));
    costs.rates.interpreted = FormatRate {
      bytes: 48 * 1024,
      nanos: 30_000_000,
    };
    assert!(!costs.rates.repeated_work(0));
    assert!(!costs.rates.repeated_work(1024));
    assert!(costs.rates.repeated_work(48 * 1024));
    // A large plugin can be worth caching even if three runs wouldn't
    // recoup its compile cost. Cold selection must remain unchanged.
    costs.rates.interpreted = FormatRate {
      bytes: 200 * 1024,
      nanos: 300_000_000,
    };
    assert_eq!(costs.choose(4 * MB, 200 * 1024), FormatEngine::Interpreter);
    assert!(costs.rates.repeated_work(200 * 1024));
    costs.rates.native = FormatRate { bytes: MB, nanos: MB * 1600 };
    assert!(!costs.rates.repeated_work(200 * 1024));
  }

  #[test]
  fn promotion_accounts_for_interpreters_sharing_the_cpu_with_the_compiler() {
    let mut costs = Costs::default();
    let rate = FormatRate { bytes: MB, nanos: MB * 2200 };
    costs.rates.interpreted = rate;
    // Compiling up front pays, as does overlapping with one interpreter.
    assert_eq!(costs.choose(4 * MB, 5 * MB / 2), FormatEngine::Native);
    assert!(costs.compiling_pays_off(4 * MB, 5 * MB / 2, &rate, 1, 4));
    // With three interpreters there's too little work after publication.
    assert!(!costs.compiling_pays_off(4 * MB, 5 * MB / 2, &rate, 3, 4));
    assert!(!costs.compiling_pays_off(4 * MB, 5 * MB / 2, &rate, 1, 1));
    let expensive = FormatRate { bytes: MB, nanos: MB * 3800 };
    assert!(costs.compiling_pays_off(4 * MB, 5 * MB / 2, &expensive, 3, 4));
    assert!(!costs.compiling_pays_off(4 * MB, MB, &FormatRate { bytes: MB, nanos: 1 }, 3, 4));
  }

  #[test]
  fn machine_and_plugin_samples_steer_both_choices() {
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let path = Path::new("/cache/plugin.rate.json");
    let sample = FormatRate { bytes: MB, nanos: MB * 1600 };
    let initial = Costs::read(&environment, path);
    assert_eq!(initial.choose(2 * MB, MB), FormatEngine::Interpreter);
    assert!(!initial.compiling_pays_off(2 * MB, MB, &sample, 1, 4));

    record_compile(&environment, Path::new("/cache"), MB as usize, Duration::from_nanos(MB * 400));
    let faster = Costs::read(&environment, path);
    assert_eq!(faster.choose(2 * MB, MB), FormatEngine::Native);
    assert!(faster.compiling_pays_off(2 * MB, MB, &sample, 1, 4));

    // The native runtime saves too little on this particular plugin.
    add_to_rates(&environment, path, sample, FormatRate { bytes: MB, nanos: MB * 1200 });
    let measured = Costs::read(&environment, path);
    assert_eq!(measured.choose(2 * MB, MB), FormatEngine::Interpreter);
    assert!(!measured.compiling_pays_off(2 * MB, MB, &sample, 1, 4));
    let other = Costs::read(&environment, Path::new("/cache/other.rate.json"));
    assert_eq!(other.choose(2 * MB, MB), FormatEngine::Native);
    assert_eq!(other.rates.interpreted.bytes, 0);
  }

  #[test]
  fn ignore_foreign_and_broken_samples_but_read_legacy_rates() {
    use crate::environment::FileSystemEnvironment;
    use crate::environment::TestEnvironment;
    let environment = TestEnvironment::new();
    let path = Path::new("/cache/plugin.rate.json");
    environment.mk_dir_all("/cache").unwrap();
    environment.write_file(path, r#"{"bytes":17,"nanos":30}"#).unwrap();
    let mut rates = read_rates(&environment, path);
    assert_eq!(rates.interpreted.bytes, 17);
    rates.machine = Some(!machine());
    save(&environment, path, &rates);
    assert_eq!(read_rates(&environment, path).interpreted.bytes, 0);
    environment.write_file(path, "{").unwrap();
    assert_eq!(read_rates(&environment, path).interpreted.bytes, 0);
  }

  #[test]
  fn progress_is_not_decayed_until_persisted() {
    let mut rate = FormatRate::default();
    rate.record(FormatRate {
      bytes: 100 * MB,
      nanos: 120 * MB,
    });
    assert_eq!(rate.bytes, 100 * MB);
  }

  #[test]
  fn older_runs_count_less_once_the_rate_is_large() {
    let mut rate = FormatRate {
      bytes: 60 * MB,
      nanos: 60 * MB * 1000,
    };
    rate.add(FormatRate {
      bytes: 10 * MB,
      nanos: 10 * MB * 3000,
    });
    assert!(rate.bytes <= FormatRate::MAX_BYTES);
    // (60 * 1000 + 10 * 3000) / 70
    assert_eq!(rate.nanos_per_byte(), Some(1285));
  }
}
