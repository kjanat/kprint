use std::path::PathBuf;
use std::str::FromStr;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use fujo::arg;
use fujo::cli::Inspection;
use fujo::flag;
use fujo::value;
use thiserror::Error;

use crate::environment::Environment;
use crate::utils::LogLevel;
use crate::utils::MinimumDependencyAgeArg;
use crate::utils::StdInReader;

pub use kprint_discovery::ConfigDiscovery;
pub use kprint_discovery::FilePatternArgs;

mod schema;

pub use kprint_config::options::ConfigArg;
pub use kprint_config::options::ConfigArgText;

/// What `--reload` checks the server for newer versions of instead of using
/// the cached ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReloadArg {
  /// Remote configuration files.
  pub config: bool,
  /// Remote plugins.
  pub plugins: bool,
}

impl std::str::FromStr for ReloadArg {
  type Err = String;

  fn from_str(s: &str) -> Result<Self, Self::Err> {
    match s.to_ascii_lowercase().as_str() {
      "all" => Ok(ReloadArg { config: true, plugins: true }),
      "config" => Ok(ReloadArg { config: true, plugins: false }),
      "plugins" => Ok(ReloadArg { config: false, plugins: true }),
      _ => Err(format!("expected 'config', 'plugins' or 'all', got '{s}'")),
    }
  }
}

pub struct CliArgs {
  pub reload: ReloadArg,
  pub sub_command: SubCommand,
  pub log_level: LogLevel,
  pub plugins: Vec<String>,
  pub config: Option<ConfigArg>,
  config_discovery: Option<ConfigDiscovery>,
}

impl CliArgs {
  #[cfg(test)]
  pub fn empty() -> Self {
    Self {
      sub_command: SubCommand::Help("".to_string()),
      log_level: LogLevel::Info,
      plugins: vec![],
      config: None,
      config_discovery: None,
      reload: ReloadArg::default(),
    }
  }

  pub fn is_stdout_machine_readable(&self) -> bool {
    // these output json or other text that's read by stdout
    matches!(
      self.sub_command,
      SubCommand::StdInFmt(..)
        | SubCommand::EditorInfo
        | SubCommand::OutputResolvedConfig(..)
        | SubCommand::Schema(..)
        | SubCommand::IncrementalState
        | SubCommand::Completions(..)
        | SubCommand::Check(CheckSubCommand { json: true, .. })
    )
  }

  fn new_with_sub_command(sub_command: SubCommand) -> CliArgs {
    CliArgs {
      sub_command,
      log_level: LogLevel::Info,
      config: None,
      plugins: Vec::new(),
      config_discovery: None,
      reload: ReloadArg::default(),
    }
  }

  pub fn config_discovery_arg_set(&self) -> bool {
    self.config_discovery.is_some()
  }

  pub fn config_discovery(&self, env: &impl Environment) -> ConfigDiscovery {
    match self.config_discovery {
      Some(value) => value,
      None => env
        .env_var("KPRINT_CONFIG_DISCOVERY")
        .as_ref()
        .and_then(|value| value.to_str())
        .and_then(|value| ConfigDiscovery::from_str(value).ok())
        .unwrap_or(ConfigDiscovery::Default),
    }
  }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SubCommand {
  Check(CheckSubCommand),
  Fmt(FmtSubCommand),
  Config(ConfigSubCommand),
  ClearCache,
  OutputFilePaths(OutputFilePathsSubCommand),
  OutputResolvedConfig(OutputResolvedConfigSubCommand),
  Schema(SchemaSubCommand),
  IncrementalState,
  OutputFormatTimes(OutputFormatTimesSubCommand),
  Version,
  License,
  Help(String),
  /// The help of a subcommand (ex. `kprint fmt --help`), which is only output.
  SubcommandHelp(String),
  EditorInfo,
  EditorService(EditorServiceSubCommand),
  Lsp,
  StdInFmt(StdInFmtSubCommand),
  Completions(fujo::completion::Shell),
  Upgrade,
  #[cfg(target_os = "windows")]
  Hidden(HiddenSubCommand),
}
impl SubCommand {
  pub fn allow_no_files(&self) -> bool {
    match self {
      SubCommand::Check(a) => a.allow_no_files,
      SubCommand::Fmt(a) => a.allow_no_files,
      SubCommand::OutputFormatTimes(a) => a.allow_no_files,
      _ => false,
    }
  }

  /// Whether a specified path that can't be resolved should be skipped with a
  /// warning instead of erroring (ex. a path outside the config's directory
  /// that has no config file of its own).
  ///
  /// `output-file-paths` always allows this because it's the command users are
  /// pointed at to diagnose which files kprint is finding, so it should show
  /// what it did resolve rather than fail.
  pub fn allow_skipping_paths(&self) -> bool {
    self.allow_no_files() || matches!(self, SubCommand::OutputFilePaths(_))
  }

  pub fn file_patterns(&self) -> Option<&FilePatternArgs> {
    match self {
      SubCommand::Check(a) => Some(&a.patterns),
      SubCommand::Fmt(a) => Some(&a.patterns),
      SubCommand::StdInFmt(a) => Some(&a.patterns),
      SubCommand::OutputFilePaths(a) => Some(&a.patterns),
      SubCommand::OutputFormatTimes(a) => Some(&a.patterns),
      SubCommand::Config(_)
      | SubCommand::ClearCache
      | SubCommand::OutputResolvedConfig(_)
      | SubCommand::Schema(_)
      | SubCommand::IncrementalState
      | SubCommand::Version
      | SubCommand::License
      | SubCommand::Help(_)
      | SubCommand::SubcommandHelp(_)
      | SubCommand::Lsp
      | SubCommand::EditorInfo
      | SubCommand::EditorService(_)
      | SubCommand::Completions(_)
      | SubCommand::Upgrade => None,
      #[cfg(target_os = "windows")]
      SubCommand::Hidden(_) => None,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffFormat {
  /// kprint's own human readable diff with line numbers and colors.
  #[default]
  Pretty,
  /// Standard unified diff that can be piped to other tools or applied with `patch`.
  Unified,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CheckSubCommand {
  pub patterns: FilePatternArgs,
  pub incremental: Option<bool>,
  pub list_different: bool,
  pub json: bool,
  pub diff_format: DiffFormat,
  pub allow_no_files: bool,
  pub only_staged: bool,
  pub only_dirty: bool,
  pub fail_fast: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct FmtSubCommand {
  pub line_ranges: Vec<FileLineRanges>,
  pub diff: bool,
  pub diff_format: DiffFormat,
  pub patterns: FilePatternArgs,
  pub incremental: Option<bool>,
  pub enable_stable_format: bool,
  pub allow_no_files: bool,
  pub fail_on_change: bool,
  pub only_staged: bool,
  pub only_dirty: bool,
}

pub use kprint_host::format::LineRange;

/// Ranges of lines to format and the file they're for (ex. `--lines src/main.ts:10-20,35-40`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLineRanges {
  /// `None` when no file was specified (ex. `--lines 10-20`), which is for
  /// the single file being formatted.
  pub path: Option<String>,
  pub ranges: Vec<LineRange>,
}

impl std::str::FromStr for FileLineRanges {
  type Err = String;

  fn from_str(s: &str) -> Result<Self, Self::Err> {
    fn looks_like_line_ranges(text: &str) -> bool {
      fn is_number(text: &str) -> bool {
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
      }

      text.split(',').all(|range| {
        let (first, last) = range.split_once('-').unwrap_or((range, range));
        is_number(first) && is_number(last)
      })
    }

    fn parse_line_range(text: &str) -> Result<LineRange, String> {
      fn parse_line(text: &str) -> Result<usize, String> {
        match text.parse::<usize>() {
          Ok(0) => Err("line numbers start at 1".to_string()),
          Ok(line) => Ok(line),
          Err(_) => Err(format!("expected a line number, got '{text}'")),
        }
      }

      // a single line number is a range of that one line
      let (first, last) = text.split_once('-').unwrap_or((text, text));
      let (first, last) = (parse_line(first)?, parse_line(last)?);
      if first > last {
        return Err(format!("the first line ({first}) was after the last line ({last})"));
      }
      Ok(LineRange { first, last })
    }

    // the path may contain colons (ex. C:\file.ts:10-20), so the
    // lines are the most text at the end that looks like them
    let Some(ranges_start) = std::iter::once(0)
      .chain(s.match_indices(':').map(|(i, _)| i + 1))
      .find(|start| looks_like_line_ranges(&s[*start..]))
    else {
      return Err(format!("expected it to end with the lines to format (ex. 10-20), got '{s}'"));
    };
    let path = match ranges_start {
      0 => None,
      1 => return Err("expected a file path before the lines".to_string()),
      _ => Some(s[..ranges_start - 1].to_string()),
    };
    let ranges = s[ranges_start..].split(',').map(parse_line_range).collect::<Result<Vec<_>, _>>()?;
    Ok(FileLineRanges { path, ranges })
  }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigSubCommand {
  Init {
    preferences: bool,
    global: bool,
    /// Skip the interactive plugin prompt and accept the smart defaults.
    yes: bool,
    minimum_dependency_age: Option<MinimumDependencyAgeArg>,
  },
  Update {
    yes: bool,
    /// Print the updates that would be made without modifying any files.
    dry_run: bool,
    minimum_dependency_age: Option<MinimumDependencyAgeArg>,
  },
  Add {
    names: Vec<String>,
    /// Skip the auto-pin to `dist-tags.latest` for `npm:` specifiers and
    /// write the unversioned form (deferring to node_modules / package.json).
    no_version: bool,
    /// Also update the nearest `package.json`'s `devDependencies` with the
    /// resolved latest version (as a caret range). Implies `no_version`,
    /// since pinning in dprint.json would just duplicate the version.
    package_json: bool,
    /// Force a checksum onto the written plugin entry, even for Wasm plugins
    /// (which are otherwise added without one). Conflicts with `no_version` /
    /// `package_json`, since an unversioned entry can't carry a checksum.
    checksum: bool,
    /// Don't resolve an npm plugin version published more recently than this.
    /// Only applies to versions kprint picks — a version the user wrote out
    /// themselves is written as-is.
    minimum_dependency_age: Option<MinimumDependencyAgeArg>,
  },
  Install(InstallSubCommand),
  Edit,
}

#[derive(Debug, PartialEq, Eq)]
pub struct InstallSubCommand {
  pub names: Vec<String>,
  pub recursive: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct OutputFilePathsSubCommand {
  pub patterns: FilePatternArgs,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SchemaSubCommand {
  /// Whether to print the schema without the plugins whose schema couldn't
  /// be retrieved, rather than erroring.
  pub allow_incomplete: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct OutputResolvedConfigSubCommand {
  /// When set, limits the output to only the plugins that would format this file.
  pub file_path: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct OutputFormatTimesSubCommand {
  pub patterns: FilePatternArgs,
  pub allow_no_files: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct EditorServiceSubCommand {
  pub parent_pid: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub struct StdInFmtSubCommand {
  pub line_ranges: Vec<LineRange>,
  pub file_name_or_path: String,
  pub file_bytes: Vec<u8>,
  pub patterns: FilePatternArgs,
}

#[derive(Debug, PartialEq, Eq)]
#[cfg(target_os = "windows")]
pub enum HiddenSubCommand {
  #[cfg(target_os = "windows")]
  WindowsInstall(String),
  #[cfg(target_os = "windows")]
  WindowsUninstall(String),
}

#[derive(Debug, Error)]
#[error(transparent)]
pub struct ParseArgsError(#[from] anyhow::Error);

pub fn parse_args<TStdInReader: StdInReader>(args: Vec<String>, std_in_reader: TStdInReader) -> Result<CliArgs, ParseArgsError> {
  inner_parse_args(args, std_in_reader).map_err(ParseArgsError)
}

// A bare -c means stdin. Fujo optional values normally require an equals
// sign, while kprint also accepts a separate path. Leave literal paths alone.
fn arguments(args: impl IntoIterator<Item = std::ffi::OsString>) -> Vec<std::ffi::OsString> {
  let mut argv = args.into_iter().peekable();
  let mut tokens = Vec::new();
  while let Some(token) = argv.next() {
    if token == "--" || (tokens.is_empty() && token == "__complete") {
      tokens.push(token);
      tokens.extend(argv);
      break;
    }
    if (token == "-c" || token == "--config") && argv.peek().is_none_or(|next| next.as_encoded_bytes().starts_with(b"-") && next != "-") {
      tokens.push("--config=-".into());
    } else {
      tokens.push(token);
    }
  }
  if tokens.len() == 1 && (tokens[0] == "-v" || tokens[0] == "version") {
    tokens[0] = "--version".into();
  }
  tokens
}

pub async fn run(argv: impl IntoIterator<Item = std::ffi::OsString>) -> i32 {
  use fujo::runtime::Runtime;
  let runtime = fujo::runtime::NativeRuntime;
  let tokens = arguments(argv);
  let cli = schema::cli();
  let output = runtime.output(Default::default());
  // Release scripts consume the named version. Never resolve project settings for it.
  if tokens.len() == 1 && (tokens[0] == "--version" || tokens[0] == "-V") {
    output.log(format!("kprint {}", cli.schema().version.as_deref().unwrap_or_default()));
    return output.exit_code();
  }
  // Fujo renders the command list. The host adds links from the project's plugins.
  if tokens.is_empty() || (tokens.len() == 1 && (tokens[0] == "--help" || tokens[0] == "-h" || tokens[0] == "help")) {
    let text = fujo::help::root_help(cli.schema(), &Default::default());
    run_command(CliArgs::new_with_sub_command(SubCommand::Help(text)), &output).await;
    return output.exit_code();
  }
  let mut options = fujo::RunOptions::default();
  let key = "KPRINT_CONFIG_DISCOVERY";
  if let Some(value) = kprint_platform::environment::read_env(key, |name| runtime.env(name)) {
    options.resolve.env.insert(key.into(), value);
  }
  let result = cli.run_os_with_async(tokens, options, &runtime).await;
  // kprint reserves 10 for invalid invocations. Actions report application
  // failures through their own exit code, including 20 for check differences.
  if result.error.is_some() { 10 } else { result.exit_code }
}

#[allow(clippy::result_large_err, reason = "Fujo requires its concrete CliError in command handlers")]
async fn execute(ctx: &mut fujo::Context) -> fujo::Result<()> {
  let args = from_inputs(&ctx.meta.command, &ctx.inputs, crate::utils::RealStdInReader)
    .map_err(|err| fujo::CliError::parse("INVALID_ARGUMENT", format!("{err:#}")).exit_code(10))?;
  run_command(args, &ctx.out).await;
  Ok(())
}

async fn run_command(args: CliArgs, output: &fujo::Output) {
  use crate::environment::RealEnvironmentOptions;
  use crate::environment::create_real_environment;
  use crate::plugins::PluginCache;
  use crate::plugins::PluginResolver;
  use crate::run_cli::AppError;
  use crate::run_cli::run_cli;
  use std::rc::Rc;
  let result: Result<(), AppError> = async {
    let environment = create_real_environment(RealEnvironmentOptions {
      log_level: args.log_level,
      is_stdout_machine_readable: args.is_stdout_machine_readable(),
    })?;
    let cache = PluginCache::new(environment.clone());
    let resolver = Rc::new(PluginResolver::new(environment.clone(), cache));
    let result = run_cli(&args, &environment, &resolver).await;
    resolver.clear_and_shutdown_initialized().await;
    result.map_err(Into::into)
  }
  .await;
  if let Err(error) = result {
    let message = format!("{:#}", error.inner);
    if args.log_level != LogLevel::Silent && !message.is_empty() {
      output.raw_stderr(&format!("{message}\n"));
    }
    output.set_exit_code(error.exit_code);
  }
}

fn inner_parse_args<T: StdInReader>(args: Vec<String>, reader: T) -> Result<CliArgs> {
  let cli = schema::cli();
  let tokens = arguments(args.into_iter().skip(1).map(Into::into));
  let program = cli.schema();
  let found = match cli.inspect_os(tokens, Default::default()) {
    Inspection::RootCompletions { shell } => return Ok(CliArgs::new_with_sub_command(SubCommand::Completions(shell))),
    Inspection::RootVersion { .. } => return Ok(CliArgs::new_with_sub_command(SubCommand::Version)),
    Inspection::RootHelp { .. } => {
      let text = fujo::help::root_help(program, &Default::default());
      return Ok(CliArgs::new_with_sub_command(SubCommand::Help(text)));
    }
    Inspection::CommandHelp { path, schema, .. } => {
      let bin = format!("kprint {}", path.join(" "));
      let text = fujo::help::command_help(&schema, &bin, &Default::default(), Some(program));
      return Ok(CliArgs::new_with_sub_command(SubCommand::SubcommandHelp(text)));
    }
    Inspection::Match(found) => found,
    Inspection::DispatchError { error } | Inspection::CommandError { error, .. } => return Err(error.into()),
    _ => bail!("Unsupported invocation. Run kprint --help."),
  };

  // Inspection resolves values without running an action. Check constraints
  // before reading stdin, which may contain a config, source text or paths.
  let mut commands = &program.commands;
  let mut selected = None;
  for name in &found.path {
    let cmd = commands.iter().find(|cmd| cmd.name == *name).context("Unknown command")?;
    commands = &cmd.commands;
    selected = Some(cmd);
  }
  let command = selected.context("Missing command")?;
  let inputs = found.resolved;
  fujo::resolve::check_constraints(command, &inputs)?;
  from_inputs(&found.path.join(" "), &inputs, reader)
}

fn from_inputs<T: StdInReader>(path: &str, inputs: &fujo::Resolved, reader: T) -> Result<CliArgs> {
  let (root, command) = path.split_once(' ').unwrap_or((path, path));
  let enabled = |name| -> Result<bool> { Ok(inputs.get(&flag::boolean(name).optional())?.unwrap_or(false)) };
  let verbose = enabled("verbose")?;
  let level = inputs.get(&flag::string("log-level"))?;
  let log_level = match (verbose, level.as_deref()) {
    (true, Some(_)) => bail!("--verbose conflicts with --log-level"),
    (true, _) | (_, Some("debug")) => LogLevel::Debug,
    (_, Some("warn")) => LogLevel::Warn,
    (_, Some("error")) => LogLevel::Error,
    (_, Some("silent")) => LogLevel::Silent,
    _ => LogLevel::Info,
  };
  // An environment default can be overridden by --global or --recursive.
  // Fujo's conflicts constraint also treats environment bindings as explicit.
  let discovery_from_cli = inputs
    .sources
    .flags
    .get("config-discovery")
    .is_some_and(|source| source.stage == fujo::Stage::Cli);
  if discovery_from_cli {
    if enabled("global")? {
      bail!("--global conflicts with --config-discovery");
    }
    if command == "update" && enabled("recursive")? {
      bail!("--recursive conflicts with --config-discovery");
    }
  }
  let config = inputs
    .get(&flag::path("config"))?
    .map(|value| parse_config_arg(&value.to_string_lossy(), root, inputs, &reader))
    .transpose()?;
  let plugins = path_strings(inputs.get(&flag::array("plugins", value::path()))?);
  let mut config_discovery = inputs.get(&flag::parse::<ConfigDiscovery>("config-discovery"))?;
  let patterns = || parse_file_patterns(inputs, &plugins, &reader);
  let incremental = || -> Result<_> { Ok(inputs.get(&flag::string("incremental"))?.map(|s| s != "false")) };
  let diff_format = |default| -> Result<_> {
    Ok(match inputs.get(&flag::string("diff-format"))?.as_deref() {
      Some("pretty") => DiffFormat::Pretty,
      Some("unified") => DiffFormat::Unified,
      _ => default,
    })
  };
  let age = || -> Result<_> {
    inputs
      .get(&flag::string("minimum-dependency-age"))?
      .as_deref()
      .map(MinimumDependencyAgeArg::from_str)
      .transpose()
  };
  let names = || -> Result<_> { Ok(path_strings(inputs.get(&arg::path("plugin").variadic().optional())?.unwrap_or_default())) };
  let global = enabled("global")?;
  if global && command != "init" {
    config_discovery = Some(ConfigDiscovery::Global);
  }

  let sub_command = match command {
    "fmt" => {
      let lines = inputs.get(&flag::array("lines", value::parse::<FileLineRanges>()))?;
      if let Some(path) = inputs.get(&flag::path("stdin"))? {
        let path = path.to_string_lossy().into_owned();
        let file_name_or_path = if path.contains('.') || path.chars().any(std::path::is_separator) {
          path
        } else {
          format!("file.{path}")
        };
        SubCommand::StdInFmt(StdInFmtSubCommand {
          line_ranges: parse_stdin_fmt_line_ranges(lines)?,
          file_name_or_path,
          file_bytes: reader.read()?,
          patterns: patterns()?,
        })
      } else {
        let mut patterns = patterns()?;
        let line_ranges = parse_fmt_line_ranges(lines, enabled("stdin-files")?, &mut patterns);
        let enable_stable_format = !enabled("skip-stable-format")?;
        SubCommand::Fmt(FmtSubCommand {
          line_ranges,
          diff: enabled("diff")?,
          diff_format: diff_format(DiffFormat::Pretty)?,
          incremental: if enable_stable_format { incremental()? } else { Some(false) },
          enable_stable_format,
          allow_no_files: patterns.only_staged || patterns.only_dirty || enabled("allow-no-files")?,
          fail_on_change: enabled("fail-on-change")?,
          only_staged: patterns.only_staged,
          only_dirty: patterns.only_dirty,
          patterns,
        })
      }
    }
    "check" => {
      let json = enabled("json")?;
      let patterns = patterns()?;
      SubCommand::Check(CheckSubCommand {
        only_staged: patterns.only_staged,
        only_dirty: patterns.only_dirty,
        patterns,
        incremental: incremental()?,
        list_different: enabled("list-different")?,
        json,
        diff_format: diff_format(if json { DiffFormat::Unified } else { DiffFormat::Pretty })?,
        allow_no_files: enabled("allow-no-files")?,
        fail_fast: inputs
          .get(&flag::string("fail-fast"))?
          .map_or(log_level == LogLevel::Silent && !json, |v| v != "false"),
      })
    }
    "init" => SubCommand::Config(ConfigSubCommand::Init {
      preferences: enabled("preferences")?,
      global,
      yes: enabled("yes")?,
      minimum_dependency_age: age()?,
    }),
    "add" => {
      let package_json = enabled("package-json")?;
      SubCommand::Config(ConfigSubCommand::Add {
        names: names()?,
        no_version: package_json || enabled("no-version")?,
        package_json,
        checksum: enabled("checksum")?,
        minimum_dependency_age: age()?,
      })
    }
    "install" => SubCommand::Config(ConfigSubCommand::Install(InstallSubCommand {
      names: names()?,
      recursive: enabled("recursive")?,
    })),
    "update" => {
      if !enabled("recursive")? && !global && !discovery_from_cli {
        config_discovery = Some(ConfigDiscovery::IgnoreDescendants);
      }
      SubCommand::Config(ConfigSubCommand::Update {
        yes: enabled("yes")?,
        dry_run: enabled("dry-run")?,
        minimum_dependency_age: age()?,
      })
    }
    "edit" => SubCommand::Config(ConfigSubCommand::Edit),
    "clear-cache" => SubCommand::ClearCache,
    "file-paths" => SubCommand::OutputFilePaths(OutputFilePathsSubCommand { patterns: patterns()? }),
    "resolved-config" => SubCommand::OutputResolvedConfig(OutputResolvedConfigSubCommand {
      file_path: inputs.get(&flag::path("file"))?.map(|p| p.to_string_lossy().into_owned()),
    }),
    "schema" => SubCommand::Schema(SchemaSubCommand {
      allow_incomplete: enabled("allow-incomplete")?,
    }),
    "incremental-state" => SubCommand::IncrementalState,
    "format-times" => SubCommand::OutputFormatTimes(OutputFormatTimesSubCommand {
      patterns: patterns()?,
      allow_no_files: enabled("allow-no-files")?,
    }),
    "license" => SubCommand::License,
    "editor-info" => SubCommand::EditorInfo,
    "editor-service" => SubCommand::EditorService(EditorServiceSubCommand {
      parent_pid: inputs.get(&flag::parse::<u32>("parent-pid").required())?,
    }),
    "lsp" => SubCommand::Lsp,
    "upgrade" => SubCommand::Upgrade,
    #[cfg(target_os = "windows")]
    "windows-install" | "windows-uninstall" => {
      let path = inputs.get(&arg::path("install-path"))?.to_string_lossy().into_owned();
      SubCommand::Hidden(if command == "windows-install" {
        HiddenSubCommand::WindowsInstall(path)
      } else {
        HiddenSubCommand::WindowsUninstall(path)
      })
    }
    _ => bail!("Expected a subcommand for {}", command),
  };
  Ok(CliArgs {
    reload: inputs.get(&flag::parse::<ReloadArg>("reload"))?.unwrap_or_default(),
    sub_command,
    log_level,
    config,
    config_discovery,
    plugins,
  })
}

/// Generated scripts query Fujo for context-sensitive suggestions before
/// falling back to static candidates. This must not start a formatter or read stdin.
pub fn complete(words: &[std::ffi::OsString]) -> fujo::CompletionReply {
  schema::cli().complete(words, Default::default(), &Default::default())
}

pub fn shell_completions(shell: fujo::completion::Shell) -> String {
  fujo::completion::generate(schema::cli().schema(), shell)
}

/// Resolves the `--config` value, which is either something to read the
/// configuration file from or the configuration file text itself.
///
/// Shells make it easy to hand a command the text rather than a path, so
/// beyond a file path or url this accepts:
///
/// * inline text — a value whose first non-whitespace character is `{`
///   (ex. `--config '{ "lineWidth": 80 }'`)
/// * stdin — a value of `-`, or `--config` with no value at all, which is
///   what `kprint fmt -c <<<'{ ... }'` ends up being once the shell has
///   turned the here-string into stdin
///
/// A path that isn't a regular file (ex. the `/dev/fd/63` of a `<(...)`
/// process substitution) stays a `PathOrUrl` here and is read as a stream
/// later on, once the environment is available.
///
/// This runs before the sub command is parsed, because parsing that is what
/// reads stdin, and a conflict over stdin has to be reported without first
/// draining it.
fn parse_config_arg<TStdInReader: StdInReader>(
  value: &str,
  sub_command_name: &str,
  inputs: &fujo::Resolved,
  std_in_reader: &TStdInReader,
) -> Result<ConfigArg> {
  let reads_stdin = names_stdin(value, std_in_reader);
  if !reads_stdin && !is_inline_config(value) {
    return Ok(ConfigArg::PathOrUrl(value.to_string()));
  }

  match sub_command_name {
    // these read and write the configuration file, so they need a path to it
    "init" | "add" | "config" => bail!(concat!(
      "Cannot provide the configuration text to this sub command because it reads and writes the configuration file. ",
      "Specify a file path instead (ex. --config kprint.toml)."
    )),
    // these speak a protocol over stdin and resolve the configuration from a path
    "lsp" | "editor-service" => {
      bail!("Cannot provide the configuration text to this sub command. Specify a file path instead (ex. --config kprint.toml).")
    }
    _ => {}
  }

  if !reads_stdin {
    return Ok(ConfigArg::Text(ConfigArgText {
      text: value.to_string(),
      origin: "<inline config>".to_string(),
    }));
  }

  // reading the config from stdin means nothing else can be
  if let Some(other) = ["stdin", "stdin-files"]
    .into_iter()
    .find(|name| fujo::was_explicit(inputs.sources.flags.get(*name)))
  {
    bail!("Cannot read the configuration from stdin because --{} is already reading from it.", other);
  }
  if std_in_reader.is_terminal() {
    bail!(concat!(
      "Expected the configuration text on stdin because --config was provided without a file path ",
      "(ex. `kprint fmt -c <<<'{ \"lineWidth\": 80 }'`), but stdin is a terminal."
    ));
  }

  let bytes = std_in_reader.read()?;
  let text = String::from_utf8(bytes).context("Failed reading the configuration from stdin as UTF-8.")?;
  if text.trim().is_empty() {
    bail!("Expected the configuration text on stdin because --config was provided without a file path, but stdin was empty.");
  }
  Ok(ConfigArg::Text(ConfigArgText {
    text,
    origin: "<stdin>".to_string(),
  }))
}

/// Whether the `--config` value says to read the configuration from stdin,
/// either as `-` or by naming stdin itself: its well known paths, a `file:`
/// url of one (the resolver turns a file url back into its path), or any
/// other path that turns out to be stdin when looked at (ex. a symlink to
/// `/dev/stdin`).
fn names_stdin(value: &str, std_in_reader: &impl StdInReader) -> bool {
  const STDIN_PATHS: [&str; 3] = ["/dev/stdin", "/dev/fd/0", "/proc/self/fd/0"];
  if value == "-" {
    return true;
  }
  let path = match url::Url::parse(value) {
    Ok(url) if url.scheme() == "file" => match url.to_file_path() {
      Ok(path) => path,
      Err(()) => return false,
    },
    // some other url (a single letter scheme is a Windows drive rather than a url)
    Ok(url) if url.scheme().len() > 1 => return false,
    _ => std::path::PathBuf::from(value),
  };
  STDIN_PATHS.iter().any(|stdin_path| std::path::Path::new(stdin_path) == path) || std_in_reader.is_stdin_path(&path)
}

/// Whether the `--config` value is the configuration itself rather than
/// somewhere to read it from. A file can legitimately be named
/// `{project}.json`, so an opening brace alone isn't enough to tell them
/// apart — a json object closes as well as opens. A file named `{project}`,
/// with no extension after the closing brace, stays ambiguous and is read as
/// configuration text; `--config ./{project}` names it unambiguously.
///
/// TOML configuration text has a line break or a `key = value`, and parses,
/// which a path doesn't.
fn is_inline_config(value: &str) -> bool {
  let value = value.trim();
  if value.starts_with('{') && value.ends_with('}') {
    return true;
  }
  (value.contains('\n') || value.contains('=')) && value.parse::<toml_edit::DocumentMut>().is_ok_and(|document| !document.is_empty())
}

fn path_strings(paths: Vec<PathBuf>) -> Vec<String> {
  paths.into_iter().map(|p| p.to_string_lossy().into_owned()).collect()
}

fn parse_file_patterns(inputs: &fujo::Resolved, plugins: &[String], reader: &impl StdInReader) -> Result<FilePatternArgs> {
  let paths = |name| -> Result<_> {
    Ok(
      inputs
        .get(&flag::array(name, value::path()).optional())?
        .filter(|p| !p.is_empty())
        .map(path_strings),
    )
  };
  let file_patterns = if inputs.get(&flag::boolean("stdin-files"))? {
    Some(reader.read_non_empty_lines()?)
  } else {
    inputs.get(&arg::path("files").variadic().optional())?.map(path_strings)
  };
  if file_patterns.as_ref().is_none_or(Vec::is_empty) {
    validate_plugin_args_when_no_files(plugins)?;
  }
  Ok(FilePatternArgs {
    only_staged: inputs.get(&flag::boolean("staged"))?,
    only_dirty: inputs.get(&flag::boolean("dirty"))?,
    allow_node_modules: inputs.get(&flag::boolean("allow-node-modules"))?,
    no_gitignore: inputs.get(&flag::boolean("no-gitignore"))?,
    include_patterns: file_patterns,
    include_pattern_overrides: paths("includes-override")?,
    exclude_patterns: paths("excludes")?.unwrap_or_default(),
    exclude_pattern_overrides: paths("excludes-override")?,
  })
}

/// Parses the line ranges for `fmt`, which come from `--lines` and the lines
/// of `--stdin-files` (ex. `src/main.ts:10-20`). The files of the line ranges
/// are added to the patterns so that they get formatted.
fn parse_fmt_line_ranges(mut line_ranges: Vec<FileLineRanges>, stdin_files: bool, patterns: &mut FilePatternArgs) -> Vec<FileLineRanges> {
  if stdin_files && let Some(include_patterns) = patterns.include_patterns.as_mut() {
    for pattern in include_patterns.iter_mut() {
      if let Ok(file_line_ranges) = pattern.parse::<FileLineRanges>()
        && let Some(path) = &file_line_ranges.path
      {
        *pattern = path.clone();
        line_ranges.push(file_line_ranges);
      }
    }
    // a file may be on several lines when it has several line ranges
    let mut seen_patterns = std::collections::HashSet::new();
    include_patterns.retain(|pattern| seen_patterns.insert(pattern.clone()));
  }
  for path in line_ranges.iter().filter_map(|r| r.path.as_ref()) {
    let include_patterns = patterns.include_patterns.get_or_insert_default();
    if !include_patterns.contains(path) {
      include_patterns.push(path.clone());
    }
  }
  line_ranges
}

fn parse_stdin_fmt_line_ranges(lines: Vec<FileLineRanges>) -> Result<Vec<LineRange>> {
  let mut result = Vec::new();
  for file_line_ranges in lines {
    if let Some(path) = file_line_ranges.path {
      bail!(
        "A file path can't be specified in --lines when formatting stdin (got '{}'). Use --lines <first>-<last> instead.",
        path
      );
    }
    result.extend(file_line_ranges.ranges);
  }
  Ok(result)
}

/// Users have accidentally specified: kprint fmt --plugins <url1> <url2> -- <file-path>
/// But it should be: kprint fmt --plugins <url1> <url2> -- <file-path>
fn validate_plugin_args_when_no_files(plugins: &[String]) -> Result<()> {
  for (i, plugin) in plugins.iter().enumerate() {
    let lower_plugin = plugin.to_lowercase();
    let is_valid_plugin =
      lower_plugin.ends_with(".wasm") || lower_plugin.ends_with(".json") || lower_plugin.contains(".wasm@") || lower_plugin.contains(".json@");
    if !is_valid_plugin {
      let start_message = format!(
        "{} was specified as a plugin, but it doesn't look like one. Plugins must have a .wasm or .json extension.",
        plugin
      );
      if i == 0 {
        bail!("{}", start_message);
      } else {
        bail!(
          "{}\n\nMaybe you meant to add two dashes after the plugins?\n  --plugins {} -- [files/directories/patterns]...",
          start_message,
          plugins[..i].join(" "),
        )
      }
    }
  }
  Ok(())
}

#[cfg(test)]
mod test {
  use crate::utils::TestStdInReader;
  use kprint_host::ConfigOptions;

  use super::*;
  use crate::utils::MinimumDependencyAge;

  #[test]
  fn output_prefixed_command_aliases() {
    // the `output-` prefixed names are kept as hidden aliases for backwards compatibility
    fn sub_command(args: Vec<&str>) -> SubCommand {
      test_args(args).unwrap().sub_command
    }
    assert!(matches!(sub_command(vec!["file-paths"]), SubCommand::OutputFilePaths(_)));
    assert!(matches!(sub_command(vec!["output-file-paths"]), SubCommand::OutputFilePaths(_)));
    assert!(matches!(sub_command(vec!["resolved-config"]), SubCommand::OutputResolvedConfig(_)));
    assert!(matches!(sub_command(vec!["output-resolved-config"]), SubCommand::OutputResolvedConfig(_)));
    assert!(matches!(sub_command(vec!["format-times"]), SubCommand::OutputFormatTimes(_)));
    assert!(matches!(sub_command(vec!["output-format-times"]), SubCommand::OutputFormatTimes(_)));
  }

  #[test]
  fn resolved_config_file_path_arg() {
    fn file_path(args: Vec<&str>) -> Option<String> {
      match test_args(args).unwrap().sub_command {
        SubCommand::OutputResolvedConfig(cmd) => cmd.file_path,
        _ => unreachable!(),
      }
    }
    assert_eq!(file_path(vec!["resolved-config"]), None);
    assert_eq!(file_path(vec!["resolved-config", "--file", "src/main.py"]), Some("src/main.py".to_string()));
    assert_eq!(
      file_path(vec!["output-resolved-config", "--file", "src/main.py"]),
      Some("src/main.py".to_string())
    );
  }

  #[test]
  fn plugins_with_file_paths_no_dash_at_first() {
    let err = test_args(vec!["fmt", "--plugins", "test", "other.ts"]).err().unwrap();
    assert_eq!(
      err.to_string(),
      "test was specified as a plugin, but it doesn't look like one. Plugins must have a .wasm or .json extension."
    );
  }

  #[test]
  fn plugins_with_file_paths_no_dash_after_first() {
    let err = test_args(vec!["fmt", "--plugins", "https://plugins.dprint.dev/test.wasm", "other.ts"])
      .err()
      .unwrap();
    assert_eq!(
      err.to_string(),
      concat!(
        "other.ts was specified as a plugin, but it doesn't look like one. Plugins must have a .wasm or .json extension.\n\n",
        "Maybe you meant to add two dashes after the plugins?\n",
        "  --plugins https://plugins.dprint.dev/test.wasm -- [files/directories/patterns]...",
      )
    );
  }

  #[test]
  fn config_discovery_arg() {
    fn config_discovery(args: Vec<&str>) -> Option<ConfigDiscovery> {
      test_args(args).unwrap().config_discovery
    }
    // a bare `--config-discovery` means the default mode, which is what makes
    // the shells able to offer the flag on its own
    assert!(matches!(config_discovery(vec!["fmt", "--config-discovery"]), Some(ConfigDiscovery::Default)));
    assert!(matches!(
      config_discovery(vec!["fmt", "--config-discovery=true"]),
      Some(ConfigDiscovery::Default)
    ));
    assert!(matches!(
      config_discovery(vec!["fmt", "--config-discovery=false"]),
      Some(ConfigDiscovery::Disabled)
    ));
    assert!(matches!(
      config_discovery(vec!["fmt", "--config-discovery=global"]),
      Some(ConfigDiscovery::Global)
    ));
    assert!(matches!(
      config_discovery(vec!["fmt", "--config-discovery=ignore-descendants"]),
      Some(ConfigDiscovery::IgnoreDescendants)
    ));
    assert!(config_discovery(vec!["fmt"]).is_none());
  }

  #[test]
  fn pattern_args_accumulate_across_occurrences() {
    fn patterns(args: Vec<&str>) -> (Option<Vec<String>>, Option<Vec<String>>, Vec<String>) {
      match test_args(args).unwrap().sub_command {
        SubCommand::Fmt(cmd) => (
          cmd.patterns.include_pattern_overrides,
          cmd.patterns.exclude_pattern_overrides,
          cmd.patterns.exclude_patterns,
        ),
        _ => unreachable!(),
      }
    }
    // repeating these is what lets a shell keep offering them, so the repeats
    // have to add up rather than overwrite each other
    let (includes, exclude_overrides, excludes) = patterns(vec![
      "fmt",
      "--excludes",
      "a",
      "--excludes",
      "b",
      "--includes-override",
      "c",
      "--includes-override",
      "d",
      "--excludes-override",
      "e",
      "--excludes-override",
      "f",
    ]);
    assert_eq!(excludes, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(includes, Some(vec!["c".to_string(), "d".to_string()]));
    assert_eq!(exclude_overrides, Some(vec!["e".to_string(), "f".to_string()]));
  }

  #[test]
  fn config_discovery_prefers_kprint_and_accepts_the_legacy_name() {
    let env = crate::environment::TestEnvironment::new();
    let args = test_args(vec!["fmt"]).unwrap();
    env.set_env_var("DPRINT_CONFIG_DISCOVERY", Some("false"));
    assert!(matches!(args.config_discovery(&env), ConfigDiscovery::Disabled));
    env.set_env_var("KPRINT_CONFIG_DISCOVERY", Some("global"));
    assert!(matches!(args.config_discovery(&env), ConfigDiscovery::Global));
    let args = test_args(vec!["fmt", "--config-discovery=true"]).unwrap();
    assert!(matches!(args.config_discovery(&env), ConfigDiscovery::Default));
  }

  #[test]
  fn global_flags_can_precede_commands_and_follow_nested_commands() {
    let args = test_args(vec!["-L", "warn", "config", "update", "--reload=config", "-c", "kprint.toml"]).unwrap();
    assert_eq!(args.log_level, LogLevel::Warn);
    assert!(args.reload.config && !args.reload.plugins);
    assert!(matches!(args.config, Some(ConfigArg::PathOrUrl(ref path)) if path == "kprint.toml"));
    assert!(test_args(vec!["config", "edit", "--global", "--config-discovery=false"]).is_err());
  }

  #[test]
  fn completion_filters_conflicting_flags() {
    let request = ["--blocked-flags", "--", "fmt", "--staged"].map(Into::into);
    let response = complete(&request);
    assert!(response.candidates.iter().any(|name| name == "dirty"));
  }

  #[test]
  fn invalid_parent_pid_is_a_parse_error() {
    assert!(test_args(vec!["editor-service", "--parent-pid", "invalid"]).is_err());
  }

  #[test]
  fn version_flag() {
    assert_version(vec!["-v"]);
    assert_version(vec!["-V"]);
    assert_version(vec!["--version"]);
  }

  fn assert_version(args: Vec<&str>) {
    let args = test_args(args).unwrap();
    assert_eq!(args.sub_command, SubCommand::Version);
  }

  #[test]
  fn incremental_arg() {
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt"]).unwrap();
    assert_eq!(fmt_cmd.incremental, None);
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--incremental=true"]).unwrap();
    assert_eq!(fmt_cmd.incremental, Some(true));
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--incremental=false"]).unwrap();
    assert_eq!(fmt_cmd.incremental, Some(false));
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--incremental"]).unwrap();
    assert_eq!(fmt_cmd.incremental, Some(true));
  }

  #[test]
  fn skip_stable_format_disables_incremental() {
    // without --skip-stable-format, incremental follows what's specified
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt"]).unwrap();
    assert!(fmt_cmd.enable_stable_format);
    assert_eq!(fmt_cmd.incremental, None);

    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--incremental"]).unwrap();
    assert!(fmt_cmd.enable_stable_format);
    assert_eq!(fmt_cmd.incremental, Some(true));

    // with --skip-stable-format, incremental is forced to false
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--skip-stable-format"]).unwrap();
    assert!(!fmt_cmd.enable_stable_format);
    assert_eq!(fmt_cmd.incremental, Some(false));

    // even if --incremental is explicitly set, --skip-stable-format forces it to false
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--skip-stable-format", "--incremental"]).unwrap();
    assert!(!fmt_cmd.enable_stable_format);
    assert_eq!(fmt_cmd.incremental, Some(false));

    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--skip-stable-format", "--incremental=true"]).unwrap();
    assert!(!fmt_cmd.enable_stable_format);
    assert_eq!(fmt_cmd.incremental, Some(false));
  }

  #[test]
  fn config_arg_path_or_url() {
    let args = test_args(vec!["fmt", "-c", "dprint.json"]).unwrap();
    assert_eq!(args.config, Some(ConfigArg::PathOrUrl("dprint.json".to_string())));
    let args = test_args(vec!["fmt", "--config", "https://dprint.dev/dprint.json"]).unwrap();
    assert_eq!(args.config, Some(ConfigArg::PathOrUrl("https://dprint.dev/dprint.json".to_string())));
    // a pipe stays a path here and gets read when the config is resolved
    let args = test_args(vec!["fmt", "-c", "/dev/fd/63"]).unwrap();
    assert_eq!(args.config, Some(ConfigArg::PathOrUrl("/dev/fd/63".to_string())));
    let args = test_args(vec!["fmt"]).unwrap();
    assert_eq!(args.config, None);
  }

  #[test]
  fn config_arg_path_that_looks_like_json() {
    // a file can legitimately be named `{project}.json`, so an opening brace
    // alone doesn't make the value configuration text
    for value in ["{project}.json", "{", "{unclosed.json", "  {project}.jsonc  "] {
      let args = test_args(vec!["fmt", "-c", value]).unwrap();
      assert_eq!(args.config, Some(ConfigArg::PathOrUrl(value.to_string())), "{:?}", value);
    }
  }

  #[test]
  fn config_arg_inline_text() {
    for text in [r#"{ "lineWidth": 80 }"#, "  \n{}"] {
      let args = test_args(vec!["fmt", "-c", text]).unwrap();
      assert_eq!(
        args.config,
        Some(ConfigArg::Text(ConfigArgText {
          text: text.to_string(),
          origin: "<inline config>".to_string(),
        }))
      );
    }
  }

  #[test]
  fn config_arg_stdin_by_alias() {
    // a path that turns out to be stdin when looked at (ex. a symlink to
    // /dev/stdin, or /proc/thread-self/fd/0) means the same as `-`, however
    // it's spelled
    let alias = "/proc/thread-self/fd/0";
    let stdin_reader = TestStdInReader::from(r#"{ "lineWidth": 80 }"#);
    stdin_reader.add_stdin_path(alias);
    let parsed = parse_args(to_string_args(vec!["fmt", "-c", alias]), stdin_reader).unwrap();
    assert_eq!(
      parsed.config,
      Some(ConfigArg::Text(ConfigArgText {
        text: r#"{ "lineWidth": 80 }"#.to_string(),
        origin: "<stdin>".to_string(),
      }))
    );

    // so it conflicts with the other readers of stdin the same way
    let stdin_reader = TestStdInReader::default();
    stdin_reader.add_stdin_path(alias);
    let err = parse_args(to_string_args(vec!["fmt", "--stdin", "ts", "-c", alias]), stdin_reader)
      .err()
      .unwrap();
    assert_eq!(
      err.to_string(),
      "Cannot read the configuration from stdin because --stdin is already reading from it."
    );

    // while a path that isn't stdin stays a path
    let parsed = parse_args(to_string_args(vec!["fmt", "-c", "/proc/thread-self/fd/3"]), TestStdInReader::default()).unwrap();
    assert_eq!(parsed.config, Some(ConfigArg::PathOrUrl("/proc/thread-self/fd/3".to_string())));
  }

  #[test]
  fn config_arg_stdin_by_path() {
    // pointing --config at stdin's own path means the same as `-`
    let mut values = vec!["/dev/stdin", "/dev/fd/0", "/proc/self/fd/0"];
    // a file url resolves back to the same path, where it's a valid file path at all
    if cfg!(unix) {
      values.extend(["file:///dev/stdin", "file:///proc/self/fd/0"]);
    }
    for value in values {
      let stdin_reader = TestStdInReader::from(r#"{ "lineWidth": 80 }"#);
      let parsed = parse_args(to_string_args(vec!["fmt", "-c", value]), stdin_reader).unwrap();
      assert_eq!(
        parsed.config,
        Some(ConfigArg::Text(ConfigArgText {
          text: r#"{ "lineWidth": 80 }"#.to_string(),
          origin: "<stdin>".to_string(),
        })),
        "{:?}",
        value
      );

      // so it conflicts with the other readers of stdin the same way
      let err = parse_args(to_string_args(vec!["fmt", "--stdin", "ts", "-c", value]), TestStdInReader::default())
        .err()
        .unwrap();
      assert_eq!(
        err.to_string(),
        "Cannot read the configuration from stdin because --stdin is already reading from it.",
        "{:?}",
        value
      );
    }
  }

  #[test]
  fn config_arg_stdin() {
    // `kprint fmt -c <<<'{ ... }'` reaches the cli as --config with no value
    // and the here-string on stdin
    for args in [vec!["fmt", "-c"], vec!["fmt", "-c", "-"], vec!["fmt", "--config", "-"], vec!["check", "-c"]] {
      let stdin_reader = TestStdInReader::from(r#"{ "lineWidth": 80 }"#);
      let parsed = parse_args(to_string_args(args.clone()), stdin_reader).unwrap();
      assert_eq!(
        parsed.config,
        Some(ConfigArg::Text(ConfigArgText {
          text: r#"{ "lineWidth": 80 }"#.to_string(),
          origin: "<stdin>".to_string(),
        })),
        "{:?}",
        args
      );
    }
  }

  #[test]
  fn config_arg_stdin_errors_when_stdin_is_a_terminal() {
    let stdin_reader = TestStdInReader::from("");
    stdin_reader.set_is_terminal(true);
    let err = parse_args(to_string_args(vec!["fmt", "-c"]), stdin_reader).err().unwrap();
    assert_eq!(
      err.to_string(),
      concat!(
        "Expected the configuration text on stdin because --config was provided without a file path ",
        "(ex. `kprint fmt -c <<<'{ \"lineWidth\": 80 }'`), but stdin is a terminal."
      )
    );
  }

  #[test]
  fn config_arg_stdin_errors_when_empty() {
    let err = parse_args(to_string_args(vec!["fmt", "-c"]), TestStdInReader::from(" \n")).err().unwrap();
    assert_eq!(
      err.to_string(),
      "Expected the configuration text on stdin because --config was provided without a file path, but stdin was empty."
    );
  }

  #[test]
  fn config_arg_stdin_conflicts_with_other_readers_of_stdin() {
    // a reader with no text panics when read, so these also assert the conflict
    // is reported without first draining stdin — otherwise a non-terminating
    // stream would block instead of erroring
    let err = parse_args(to_string_args(vec!["fmt", "--stdin", "ts", "-c", "-"]), TestStdInReader::default())
      .err()
      .unwrap();
    assert_eq!(
      err.to_string(),
      "Cannot read the configuration from stdin because --stdin is already reading from it."
    );

    let err = parse_args(to_string_args(vec!["fmt", "--stdin-files", "-c"]), TestStdInReader::default())
      .err()
      .unwrap();
    assert_eq!(
      err.to_string(),
      "Cannot read the configuration from stdin because --stdin-files is already reading from it."
    );
  }

  #[test]
  fn config_arg_text_not_supported_by_some_sub_commands() {
    // these read and write the configuration file, so they need a path to it
    for args in [
      vec!["init", "-c", "{}"],
      vec!["add", "-c", "{}"],
      vec!["config", "init", "-c", "{}"],
      vec!["config", "add", "-c", "{}"],
      vec!["config", "update", "-c", "{}"],
      vec!["config", "edit", "-c", "{}"],
    ] {
      let err = test_args(args.clone()).err().unwrap();
      assert_eq!(
        err.to_string(),
        concat!(
          "Cannot provide the configuration text to this sub command because it reads and writes the configuration file. ",
          "Specify a file path instead (ex. --config kprint.toml)."
        ),
        "{:?}",
        args
      );
    }

    // these communicate over stdin and resolve the configuration from a path
    for args in [vec!["lsp", "-c", "{}"], vec!["editor-service", "--parent-pid", "1", "-c", "{}"]] {
      let err = test_args(args.clone()).err().unwrap();
      assert_eq!(
        err.to_string(),
        "Cannot provide the configuration text to this sub command. Specify a file path instead (ex. --config kprint.toml).",
        "{:?}",
        args
      );
    }
  }

  #[test]
  fn stdin_files_arg() {
    let stdin_reader = TestStdInReader::from("/file1.txt\n\n/sub dir/file 2.txt\n");
    let args = parse_args(vec!["".to_string(), "fmt".to_string(), "--stdin-files".to_string()], stdin_reader).unwrap();
    match args.sub_command {
      SubCommand::Fmt(cmd) => {
        // blank lines are skipped and paths with spaces are preserved
        assert_eq!(
          cmd.patterns.include_patterns,
          Some(vec!["/file1.txt".to_string(), "/sub dir/file 2.txt".to_string()])
        );
      }
      _ => unreachable!(),
    }
  }

  #[test]
  fn stdin_accepts_extensionless_paths() {
    for (path, expected) in [
      ("scripts/build", "scripts/build"),
      ("./scripts/build", "./scripts/build"),
      ("/scripts/build", "/scripts/build"),
      #[cfg(windows)]
      ("scripts\\build", "scripts\\build"),
      ("ts", "file.ts"),
    ] {
      let args = parse_args(to_string_args(vec!["fmt", "--stdin", path]), TestStdInReader::from("text")).unwrap();
      assert_eq!(args.stdin_file_path(), Some(expected));
    }
  }

  #[test]
  fn stdin_files_arg_empty() {
    let stdin_reader = TestStdInReader::from(
      "

",
    );
    let args = parse_args(vec!["".to_string(), "fmt".to_string(), "--stdin-files".to_string()], stdin_reader).unwrap();
    match args.sub_command {
      SubCommand::Fmt(cmd) => {
        // an empty list of files is not the same as not specifying any files
        assert_eq!(cmd.patterns.include_patterns, Some(Vec::new()));
      }
      _ => unreachable!(),
    }
  }

  #[test]
  fn stdin_files_conflicts_with_file_patterns() {
    let stdin_reader = TestStdInReader::from("/file1.txt\n");
    let err = parse_args(
      vec!["".to_string(), "fmt".to_string(), "--stdin-files".to_string(), "other.txt".to_string()],
      stdin_reader,
    )
    .err()
    .unwrap();
    assert!(err.to_string().contains("conflicts with"));
  }

  #[test]
  fn staged_arg() {
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt"]).unwrap();
    assert!(!fmt_cmd.only_staged);
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--staged"]).unwrap();
    assert!(fmt_cmd.only_staged);
  }

  #[test]
  fn dirty_arg() {
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt"]).unwrap();
    assert!(!fmt_cmd.only_dirty);
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--dirty"]).unwrap();
    assert!(fmt_cmd.only_dirty);
  }

  #[test]
  fn staged_and_dirty_conflict() {
    let err = parse_fmt_sub_command(vec!["fmt", "--staged", "--dirty"]).err().unwrap();
    assert!(err.to_string().contains("conflicts with"));
  }

  #[test]
  fn no_files_arg() {
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--staged"]).unwrap();
    assert!(fmt_cmd.only_staged);
    assert!(fmt_cmd.allow_no_files);
    let fmt_cmd = parse_fmt_sub_command(vec!["fmt", "--dirty"]).unwrap();
    assert!(fmt_cmd.only_dirty);
    assert!(fmt_cmd.allow_no_files);
  }

  #[test]
  fn top_level_add_alias() {
    let args = test_args(vec!["add"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Add {
        names,
        no_version,
        package_json,
        checksum,
        ..
      }) => {
        assert!(names.is_empty());
        assert!(!no_version);
        assert!(!package_json);
        assert!(!checksum);
      }
      _ => unreachable!(),
    }

    let args = test_args(vec!["add", "typescript"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Add { names, .. }) => {
        assert_eq!(names, &["typescript"]);
      }
      _ => unreachable!(),
    }

    let args = test_args(vec!["add", "typescript", "json", "markdown"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Add { names, .. }) => {
        assert_eq!(names, &["typescript", "json", "markdown"]);
      }
      _ => unreachable!(),
    }
  }

  #[test]
  fn add_no_version_flag() {
    let args = test_args(vec!["add", "--no-version", "npm:@dprint/typescript"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Add {
        names,
        no_version,
        package_json,
        checksum,
        ..
      }) => {
        assert_eq!(names, &["npm:@dprint/typescript"]);
        assert!(*no_version);
        assert!(!*package_json);
        assert!(!*checksum);
      }
      _ => unreachable!(),
    }
  }

  #[test]
  fn add_checksum_flag() {
    let args = test_args(vec!["add", "--checksum", "npm:@dprint/typescript"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Add { names, checksum, .. }) => {
        assert_eq!(names, &["npm:@dprint/typescript"]);
        assert!(*checksum);
      }
      _ => unreachable!(),
    }
  }

  #[test]
  fn add_minimum_dependency_age_flag() {
    let args = test_args(vec!["add", "--minimum-dependency-age", "P3D", "npm:@dprint/typescript"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Add { minimum_dependency_age, .. }) => {
        let arg = minimum_dependency_age.as_ref().unwrap();
        assert_eq!(*arg.age(), MinimumDependencyAge::Age(std::time::Duration::from_secs(3 * 86400)));
        // the text is kept as written so messages can quote it back
        assert_eq!(arg.text(), "P3D");
      }
      _ => unreachable!(),
    }

    // the same flag is available on the commands that resolve a version on
    // the user's behalf
    let args = test_args(vec!["config", "update", "--minimum-dependency-age", "0"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Update { minimum_dependency_age, .. }) => {
        assert_eq!(*minimum_dependency_age.as_ref().unwrap().age(), MinimumDependencyAge::Disabled);
      }
      _ => unreachable!(),
    }
    let args = test_args(vec!["init", "--minimum-dependency-age", "1440"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Init { minimum_dependency_age, .. }) => {
        assert_eq!(
          *minimum_dependency_age.as_ref().unwrap().age(),
          MinimumDependencyAge::Age(std::time::Duration::from_secs(86400))
        );
      }
      _ => unreachable!(),
    }
    let args = test_args(vec!["add", "npm:@dprint/typescript"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Add { minimum_dependency_age, .. }) => {
        assert_eq!(*minimum_dependency_age, None);
      }
      _ => unreachable!(),
    }
  }

  #[test]
  fn minimum_release_age_is_an_undocumented_alias() {
    let args = test_args(vec!["add", "--minimum-release-age", "P3D", "npm:@dprint/typescript"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Add { minimum_dependency_age, .. }) => {
        let arg = minimum_dependency_age.as_ref().unwrap();
        assert_eq!(*arg.age(), MinimumDependencyAge::Age(std::time::Duration::from_secs(3 * 86400)));
      }
      _ => unreachable!(),
    }

    // it's an alias, so it stays out of the help text
    let SubCommand::SubcommandHelp(help_text) = test_args(vec!["add", "--help"]).unwrap().sub_command else {
      panic!()
    };
    assert!(!help_text.contains("minimum-release-age"), "got: {}", help_text);
  }

  #[test]
  fn add_minimum_dependency_age_rejects_an_invalid_value() {
    let err = test_args(vec!["add", "--minimum-dependency-age", "3 days", "npm:@dprint/typescript"])
      .err()
      .unwrap();
    assert!(err.to_string().contains("Invalid minimum dependency age"), "got: {}", err);
  }

  #[test]
  fn add_checksum_conflicts_with_no_version_and_package_json() {
    assert!(test_args(vec!["add", "--checksum", "--no-version", "npm:@dprint/typescript"]).is_err());
    assert!(test_args(vec!["add", "--checksum", "--package-json", "npm:@dprint/typescript"]).is_err());
  }

  #[test]
  fn add_package_json_flag_implies_no_version() {
    let args = test_args(vec!["add", "--package-json", "npm:@dprint/typescript"]).unwrap();
    match &args.sub_command {
      SubCommand::Config(ConfigSubCommand::Add { no_version, package_json, .. }) => {
        assert!(*no_version, "--package-json should imply --no-version");
        assert!(*package_json);
      }
      _ => unreachable!(),
    }
  }

  #[test]
  fn config_upgrade_alias() {
    let args = test_args(vec!["config", "upgrade"]).unwrap();
    match args.sub_command {
      SubCommand::Config(ConfigSubCommand::Update { yes, dry_run, .. }) => {
        assert!(!yes);
        assert!(!dry_run);
      }
      _ => unreachable!(),
    }
  }

  #[test]
  fn config_update_dry_run_arg() {
    let args = test_args(vec!["config", "update", "--dry-run"]).unwrap();
    match args.sub_command {
      SubCommand::Config(ConfigSubCommand::Update { yes, dry_run, .. }) => {
        assert!(!yes);
        assert!(dry_run);
      }
      _ => unreachable!(),
    }
  }

  #[test]
  fn check_fail_fast_arg() {
    let check_cmd = parse_check_sub_command(vec!["check"]).unwrap();
    assert!(!check_cmd.fail_fast);
    let check_cmd = parse_check_sub_command(vec!["check", "--fail-fast"]).unwrap();
    assert!(check_cmd.fail_fast);
  }

  #[test]
  fn check_json_arg() {
    let check_cmd = parse_check_sub_command(vec!["check"]).unwrap();
    assert!(!check_cmd.json);
    let check_cmd = parse_check_sub_command(vec!["check", "--json"]).unwrap();
    assert!(check_cmd.json);
    assert!(test_args(vec!["check", "--json"]).unwrap().is_stdout_machine_readable());
    assert!(!test_args(vec!["check"]).unwrap().is_stdout_machine_readable());
    assert!(test_args(vec!["check", "--json", "--list-different"]).is_err());
    let check_cmd = parse_check_sub_command(vec!["check", "--json", "--fail-fast"]).unwrap();
    assert!(check_cmd.fail_fast);
  }

  #[test]
  fn diff_format_arg() {
    let check_cmd = parse_check_sub_command(vec!["check"]).unwrap();
    assert_eq!(check_cmd.diff_format, DiffFormat::Pretty);
    let check_cmd = parse_check_sub_command(vec!["check", "--diff-format", "unified"]).unwrap();
    assert_eq!(check_cmd.diff_format, DiffFormat::Unified);
    let check_cmd = parse_check_sub_command(vec!["check", "--diff-format=pretty"]).unwrap();
    assert_eq!(check_cmd.diff_format, DiffFormat::Pretty);
    assert!(test_args(vec!["check", "--diff-format", "other"]).is_err());
    // defaults to unified with --json
    let check_cmd = parse_check_sub_command(vec!["check", "--json"]).unwrap();
    assert_eq!(check_cmd.diff_format, DiffFormat::Unified);
    let check_cmd = parse_check_sub_command(vec!["check", "--json", "--diff-format", "pretty"]).unwrap();
    assert_eq!(check_cmd.diff_format, DiffFormat::Pretty);

    match test_args(vec!["fmt", "--diff", "--diff-format", "unified"]).unwrap().sub_command {
      SubCommand::Fmt(cmd) => assert_eq!(cmd.diff_format, DiffFormat::Unified),
      _ => unreachable!(),
    }
    match test_args(vec!["fmt"]).unwrap().sub_command {
      SubCommand::Fmt(cmd) => assert_eq!(cmd.diff_format, DiffFormat::Pretty),
      _ => unreachable!(),
    }
  }

  #[test]
  fn check_json_does_not_default_fail_fast_with_silent_log_level() {
    let check_cmd = parse_check_sub_command(vec!["check", "--json", "--log-level=silent"]).unwrap();
    assert!(!check_cmd.fail_fast);
    let check_cmd = parse_check_sub_command(vec!["check", "--json", "--log-level=silent", "--fail-fast"]).unwrap();
    assert!(check_cmd.fail_fast);
  }

  #[test]
  fn check_fail_fast_defaults_to_true_with_silent_log_level() {
    {
      let check_cmd = parse_check_sub_command(vec!["check"]).unwrap();
      assert!(!check_cmd.fail_fast);
    }
    {
      let check_cmd = parse_check_sub_command(vec!["check", "--log-level=silent"]).unwrap();
      assert!(check_cmd.fail_fast);
    }
    {
      let check_cmd = parse_check_sub_command(vec!["check", "--log-level=silent", "--fail-fast"]).unwrap();
      assert!(check_cmd.fail_fast);
    }
    {
      let check_cmd = parse_check_sub_command(vec!["check", "--log-level=silent", "--fail-fast=false"]).unwrap();
      assert!(!check_cmd.fail_fast);
    }
  }

  fn parse_check_sub_command(args: Vec<&str>) -> Result<CheckSubCommand, ParseArgsError> {
    let args = test_args(args)?;
    match args.sub_command {
      SubCommand::Check(cmd) => Ok(cmd),
      _ => unreachable!(),
    }
  }

  fn parse_fmt_sub_command(args: Vec<&str>) -> Result<FmtSubCommand, ParseArgsError> {
    let args = test_args(args)?;
    match args.sub_command {
      SubCommand::Fmt(cmd) => Ok(cmd),
      _ => unreachable!(),
    }
  }

  #[test]
  fn subcommand_help_is_not_an_error() {
    let args = test_args(vec!["fmt", "--help"]).unwrap();
    match args.sub_command {
      SubCommand::SubcommandHelp(text) => assert!(text.contains("kprint fmt"), "{text}"),
      _ => panic!("not the subcommand's help"),
    }
  }

  fn test_args(args: Vec<&str>) -> Result<CliArgs, ParseArgsError> {
    parse_args(to_string_args(args), TestStdInReader::default())
  }

  fn to_string_args(args: Vec<&str>) -> Vec<String> {
    let mut args: Vec<String> = args.into_iter().map(String::from).collect();
    args.insert(0, "".to_string());
    args
  }
}

impl kprint_config::options::ConfigOptions for CliArgs {
  fn reload_config(&self) -> bool {
    self.reload.config
  }
  fn config(&self) -> Option<&ConfigArg> {
    self.config.as_ref()
  }
  fn plugins(&self) -> &[String] {
    &self.plugins
  }
  fn discovery_override(&self) -> Option<ConfigDiscovery> {
    self.config_discovery
  }
  fn stdin_file_path(&self) -> Option<&str> {
    match &self.sub_command {
      SubCommand::StdInFmt(cmd) => Some(&cmd.file_name_or_path),
      _ => None,
    }
  }
  fn requires_config_file(&self) -> bool {
    sub_command_needs_config_file(&self.sub_command)
  }
  fn confirm_global_format(&self) -> bool {
    matches!(&self.sub_command, SubCommand::Fmt(fmt) if !fmt.allow_no_files && fmt.patterns.include_patterns.is_none() && fmt.patterns.include_pattern_overrides.is_none())
      && !matches!(self.config_discovery, Some(ConfigDiscovery::Global))
  }
  fn allow_no_files(&self) -> bool {
    self.sub_command.allow_no_files()
  }
  fn allow_skipping_paths(&self) -> bool {
    self.sub_command.allow_skipping_paths()
  }
  fn file_patterns(&self) -> Option<&FilePatternArgs> {
    self.sub_command.file_patterns()
  }
}

pub fn sub_command_needs_config_file(sub_command: &SubCommand) -> bool {
  matches!(sub_command, SubCommand::Config(_) | SubCommand::EditorService(_) | SubCommand::Lsp)
}

#[cfg(test)]
mod command_config_tests {
  use super::*;
  #[test]
  fn test_sub_command_needs_config_file() {
    // these either write the configuration file back or run long enough to
    // read it again, so one-shot text and pipes are no good to them
    assert!(sub_command_needs_config_file(&SubCommand::Config(ConfigSubCommand::Edit)));
    assert!(sub_command_needs_config_file(&SubCommand::Lsp));
    assert!(sub_command_needs_config_file(&SubCommand::EditorService(EditorServiceSubCommand {
      parent_pid: 1
    })));
    assert!(!sub_command_needs_config_file(&SubCommand::EditorInfo));
    assert!(!sub_command_needs_config_file(&SubCommand::Version));
  }
}
