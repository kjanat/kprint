use std::cell::RefCell;
use std::rc::Rc;

use anyhow::Result;
use deno_terminal::colors;
use thiserror::Error;

use crate::AppError;
use crate::arg_parser::parse_args;
use crate::environment::TestEnvironment;
use crate::plugins::PluginCache;
use crate::plugins::PluginResolver;
use crate::run_cli::run_cli;
use crate::utils::TestStdInReader;

pub use kprint_test_support::assert_contains;
pub use kprint_test_support::test_helpers::*;

#[derive(Debug, Error)]
#[error("{inner:#}")]
pub struct TestAppError {
  asserted_exit_code: RefCell<bool>,
  inner: AppError,
}

impl TestAppError {
  #[track_caller]
  pub fn assert_exit_code(&self, exit_code: i32) {
    self.asserted_exit_code.replace(true);
    assert_eq!(self.inner.exit_code, exit_code);
  }
}

impl From<AppError> for TestAppError {
  fn from(inner: AppError) -> Self {
    Self {
      asserted_exit_code: Default::default(),
      inner,
    }
  }
}

impl From<anyhow::Error> for TestAppError {
  fn from(inner: anyhow::Error) -> Self {
    Self {
      asserted_exit_code: Default::default(),
      inner: inner.into(),
    }
  }
}

impl Drop for TestAppError {
  fn drop(&mut self) {
    if std::thread::panicking() || self.inner.exit_code <= 1 {
      return;
    }
    if !*self.asserted_exit_code.borrow() {
      panic!("Exit code must be asserted. Was: {}", self.inner.exit_code);
    }
  }
}

pub fn run_test_cli(args: Vec<&str>, environment: &TestEnvironment) -> Result<(), TestAppError> {
  run_test_cli_with_stdin(args, environment, TestStdInReader::default())
}

pub fn run_test_cli_with_stdin(args: Vec<&str>, environment: &TestEnvironment, stdin_reader: TestStdInReader) -> Result<(), TestAppError> {
  let mut args: Vec<String> = args.into_iter().map(String::from).collect();
  args.insert(0, String::from(""));
  let plugin_cache = PluginCache::new(environment.clone());
  let plugin_resolver = Rc::new(PluginResolver::new(environment.clone(), plugin_cache));
  let args = parse_args(args, stdin_reader).map_err(Into::<AppError>::into)?;
  environment.set_stdout_machine_readable(args.is_stdout_machine_readable());
  environment.set_log_level(args.log_level);

  environment.run_in_runtime({
    let environment = environment.clone();
    async move {
      let result = run_cli(&args, &environment, &plugin_resolver).await;
      plugin_resolver.clear_and_shutdown_initialized().await;
      Ok(result?)
    }
  })
}

pub fn get_singular_formatted_text() -> String {
  format!("Formatted {} file.", colors::bold("1"))
}

pub fn get_plural_formatted_text(count: usize) -> String {
  format!("Formatted {} files.", colors::bold(count.to_string()))
}

pub fn get_singular_check_text() -> String {
  format!("Found {} not formatted file. Run {} to fix.", colors::bold("1"), colors::bold("kprint fmt"))
}

pub fn get_plural_check_text(count: usize) -> String {
  format!(
    "Found {} not formatted files. Run {} to fix.",
    colors::bold(count.to_string()),
    colors::bold("kprint fmt")
  )
}

/// The help, which shows the version without the fork's `-kjanat` (see
/// `cli_display_version`).
pub fn get_expected_help_text() -> &'static str {
  static TEXT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    let version = env!("CARGO_PKG_VERSION");
    format!("kprint {}{}", version.strip_suffix("-kjanat").unwrap_or(version), EXPECTED_HELP_BODY)
  });
  &TEXT
}

const EXPECTED_HELP_BODY: &str = r#"

Format source code with plugins.

Usage: kprint <command> [options]

Commands:
  fmt                Format files in place.
  check              Check formatting without writing files.
  init               Create a configuration or add plugins to an existing one.
  add                Add plugins to the configuration.
  install            Download configured plugins without formatting files.
  config             Manage configuration files and plugins.
  file-paths         List files selected for formatting.
  resolved-config    Print resolved plugin settings.
  schema             Print the JSON schema including plugin settings.
  incremental-state  Show the inputs to incremental cache invalidation.
  format-times       Measure formatting time per file.
  clear-cache        Delete cached plugins and formatting data.
  upgrade            Upgrade the kprint executable.
  completions        Generate shell completions.
  license            Print license information.
  lsp                Start the formatting language server.

Global options:
  -h, --help     Show help
  -V, --version  Show version
  -c, --config <config>            Path, URL, inline configuration or - for stdin
  -L, --log-level <level>          debug, info (default), warn, error or silent
  --config-discovery[=<mode>]      true, false, global or ignore-descendants
  --plugins <plugin>...            Override plugins. Use -- before file patterns
  --reload[=<scope>]               Refresh config, plugins or all

Examples
  kprint init                       Create a configuration
  kprint fmt src                    Format a directory
  kprint check --staged             Check staged files
  kprint fmt -c ./kprint.toml       Use a specific configuration
  kprint help fmt                   Show formatting options

Environment
  KPRINT_CONFIG_DIR            Global configuration directory
  KPRINT_CONFIG_DISCOVERY      true, false, global or ignore-descendants
  KPRINT_EDITOR                Editor for configuration files
  KPRINT_CACHE_DIR             Absolute path to a dedicated cache directory
  KPRINT_GLOBAL_GITIGNORE      Set to 0 to ignore Git's global excludes
  KPRINT_MAX_THREADS           Formatting thread limit
  KPRINT_MAX_PLUGIN_COMPILES   Native Wasm compilation limit per run (default 50)
  KPRINT_WASM_FORMAT_ENGINE    auto, interpreter or native
  KPRINT_WASM_COMPILE_TIMEOUT  Compilation timeout in seconds
  KPRINT_WASM_COMPILE_WORKER   Set to 0 to compile in process
  KPRINT_CERT                  PEM certificate authority file
  KPRINT_TLS_CA_STORE          Ordered trust stores (default mozilla,system)
  KPRINT_IGNORE_CERTS          Unsafe. Skip TLS verification for listed hosts or 1 for all
  HTTPS_PROXY, HTTP_PROXY      Proxies for downloads (NO_PROXY for exceptions)
  NO_COLOR, FORCE_COLOR        Disable or force colored output
"#;
