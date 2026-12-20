use super::*;
use fujo::Arg;
use fujo::Builtins;
use fujo::Cli;
use fujo::Command;
use fujo::Flag;
use fujo::InputSet;
use fujo::Optional;
use fujo::Required;
use fujo::arg;
use fujo::command::Constraint;
use fujo::flag;
use fujo::schema::InputRef;
use fujo::value;
use std::sync::Arc;
use std::sync::OnceLock;

pub(super) fn help_options(scope: &fujo::cli::HelpScope, width: usize) -> fujo::help::HelpOptions {
  let mut options = fujo::help::HelpOptions::default()
    .width(width)
    .group_order(["File selection", "Formatting", "Output", "Configuration"]);
  options.flag_order = fujo::help::FlagOrder::Declaration;
  options.show_advanced = *scope == fujo::cli::HelpScope::All;
  options
}

pub(super) const DISCOVERY_ENV: &str = "KPRINT_CONFIG_DISCOVERY";
pub(super) fn version() -> &'static str {
  env!("CARGO_PKG_VERSION").trim_end_matches("-kjanat")
}

#[derive(Clone, Copy)]
pub(super) enum ConfigInput {
  Any,
  WritableFile,
  Protocol,
}

fn conflicts(left: &str, right: &str) -> Constraint {
  Constraint::conflicts(InputRef::flag(left), InputRef::flag(right))
}

fujo::inputs! {
  struct Globals => GlobalsValues {
    config: Flag<PathBuf>,
    config_discovery: Flag<ConfigDiscovery>,
    plugins: Flag<Vec<PathBuf>, Required>,
    reload: Flag<ReloadArg>,
    log_level: Flag<String>,
    verbose: Flag<bool, Required>,
  }
}

impl Default for Globals {
  fn default() -> Self {
    Self {
      config: flag::path("config")
        .group("Configuration")
        .value_hint("source")
        .alias("c")
        .describe("Use a path, URL, inline JSON or TOML. Pass - or a bare -c for stdin."),
      config_discovery: flag::parse::<ConfigDiscovery>("config-discovery")
        .group("Configuration")
        .value_hint("mode")
        .env(DISCOVERY_ENV)
        .env_absolute()
        .env_empty_as_missing()
        .optional_value(ConfigDiscovery::Default)
        .choices(ConfigDiscovery::CHOICES)
        .describe("Find configuration files."),
      plugins: flag::array("plugins", value::path())
        .group("Configuration")
        .value_hint("plugin")
        .variadic()
        .hide_default()
        .describe("Use plugin URLs or paths. Put -- before files."),
      reload: flag::parse::<ReloadArg>("reload")
        .group("Configuration")
        .value_hint("scope")
        .optional_value(ReloadArg { config: true, plugins: true })
        .choices(["config", "plugins", "all"])
        .describe("Refresh downloads."),
      log_level: flag::enumeration("log-level", ["debug", "info", "warn", "error", "silent"])
        .group("Configuration")
        .value_hint("level")
        .alias("L")
        .describe("Log level (default info)."),
      verbose: flag::boolean("verbose").hide_default().hidden(),
    }
  }
}

fujo::inputs! {
  struct Files => FilesValues {
    files: Arg<Vec<PathBuf>, Optional>,
    stdin_files: Flag<bool, Required>,
    includes_override: Flag<Vec<PathBuf>, Required>,
    excludes: Flag<Vec<PathBuf>, Required>,
    excludes_override: Flag<Vec<PathBuf>, Required>,
    allow_node_modules: Flag<bool, Required>,
    no_gitignore: Flag<bool, Required>,
    staged: Flag<bool, Required>,
    dirty: Flag<bool, Required>,
  }
}

impl Default for Files {
  fn default() -> Self {
    Self {
      files: arg::path("files").variadic().optional().describe("Files, directories or glob patterns."),
      stdin_files: flag::boolean("stdin-files")
        .group("File selection")
        .advanced()
        .hide_default()
        .describe("Read one file pattern per line from stdin."),
      includes_override: flag::array("includes-override", value::path())
        .group("File selection")
        .advanced()
        .value_hint("glob")
        .variadic()
        .hide_default()
        .describe("Replace configured include patterns."),
      excludes: flag::array("excludes", value::path())
        .group("File selection")
        .value_hint("glob")
        .variadic()
        .hide_default()
        .describe("Exclude additional patterns."),
      excludes_override: flag::array("excludes-override", value::path())
        .group("File selection")
        .advanced()
        .value_hint("glob")
        .variadic()
        .hide_default()
        .describe("Replace configured exclude patterns."),
      allow_node_modules: flag::boolean("allow-node-modules")
        .group("File selection")
        .advanced()
        .hide_default()
        .describe("Search inside node_modules."),
      no_gitignore: flag::boolean("no-gitignore")
        .group("File selection")
        .advanced()
        .hide_default()
        .describe("Ignore .gitignore rules."),
      staged: flag::boolean("staged")
        .group("File selection")
        .hide_default()
        .describe("Only files staged in Git."),
      dirty: flag::boolean("dirty")
        .group("File selection")
        .hide_default()
        .describe("Only files changed in Git."),
    }
  }
}

fujo::inputs! {
  struct Format => FormatValues {
    allow_no_files: Flag<bool, Required>,
    incremental: Flag<String>,
    diff_format: Flag<String>,
  }
}

impl Default for Format {
  fn default() -> Self {
    Self {
      allow_no_files: allow_no_files(),
      incremental: flag::enumeration("incremental", ["true", "false"])
        .group("Formatting")
        .advanced()
        .value_hint("bool")
        .optional_value("true".into())
        .describe("Reuse results for unchanged files."),
      diff_format: flag::enumeration("diff-format", ["pretty", "unified"])
        .group("Output")
        .value_hint("style")
        .describe("Diff style."),
    }
  }
}

fujo::inputs! {
  struct Write => WriteValues {
    stdin: Flag<PathBuf>,
    diff: Flag<bool, Required>,
    lines: Flag<Vec<FileLineRanges>, Required>,
    skip_stable_format: Flag<bool, Required>,
    fail_on_change: Flag<bool, Required>,
  }
}

impl Default for Write {
  fn default() -> Self {
    Self {
      stdin: flag::path("stdin")
        .group("Formatting")
        .value_hint("ext-or-path")
        .describe("Write formatted code to stdout. Pass an absolute path to apply file filters."),
      diff: flag::boolean("diff")
        .group("Output")
        .hide_default()
        .describe("Print a diff for each changed file."),
      lines: flag::array("lines", value::parse::<FileLineRanges>())
        .group("Formatting")
        .hide_default()
        .value_hint("range")
        .describe("Format selected lines, e.g. app.ts:10-20 or 10-20 for stdin. Repeat as needed."),
      skip_stable_format: flag::boolean("skip-stable-format")
        .group("Formatting")
        .advanced()
        .hide_default()
        .describe("Skip repeated passes and disable incremental formatting."),
      fail_on_change: flag::boolean("fail-on-change")
        .group("Output")
        .hide_default()
        .describe("Exit with code 20 if files changed."),
    }
  }
}

fujo::inputs! {
  struct Check => CheckValues {
    list_different: Flag<bool, Required>,
    json: Flag<bool, Required>,
    fail_fast: Flag<String>,
  }
}

impl Default for Check {
  fn default() -> Self {
    Self {
      list_different: flag::boolean("list-different")
        .group("Output")
        .hide_default()
        .describe("Print only the paths of unformatted files."),
      json: flag::boolean("json")
        .group("Output")
        .hide_default()
        .describe("Print one JSON object per unformatted file."),
      fail_fast: flag::enumeration("fail-fast", ["true", "false"])
        .group("Output")
        .value_hint("bool")
        .optional_value("true".into())
        .describe("Stop at the first unformatted file."),
    }
  }
}

#[derive(Clone)]
struct Settings {
  config: Option<PathBuf>,
  discovery: Option<ConfigDiscovery>,
  explicit: bool,
  plugins: Vec<String>,
  reload: ReloadArg,
  level: LogLevel,
}

impl Settings {
  fn global(&mut self, global: bool) -> Result<()> {
    if global {
      if self.explicit {
        bail!("--global conflicts with --config-discovery");
      }
      self.discovery = Some(ConfigDiscovery::Global);
    }
    Ok(())
  }
}

impl FilesValues<'_> {
  fn patterns(&self, settings: &Settings, reader: &impl StdInReader) -> Result<FilePatternArgs> {
    if self.files.is_none_or(Vec::is_empty) {
      validate_plugin_args_when_no_files(&settings.plugins)?;
    }
    let patterns = if *self.stdin_files {
      Some(reader.read_non_empty_lines()?)
    } else {
      self.files.cloned().map(path_strings)
    };
    let overrides = |paths: &Vec<PathBuf>| (!paths.is_empty()).then(|| path_strings(paths.clone()));
    Ok(FilePatternArgs {
      only_staged: *self.staged,
      only_dirty: *self.dirty,
      allow_node_modules: *self.allow_node_modules,
      no_gitignore: *self.no_gitignore,
      include_patterns: patterns,
      include_pattern_overrides: overrides(self.includes_override),
      exclude_patterns: path_strings(self.excludes.clone()),
      exclude_pattern_overrides: overrides(self.excludes_override),
    })
  }
}

impl FormatValues<'_> {
  fn diff(&self, default: DiffFormat) -> DiffFormat {
    match self.diff_format.map(String::as_str) {
      Some("pretty") => DiffFormat::Pretty,
      Some("unified") => DiffFormat::Unified,
      _ => default,
    }
  }
  fn incremental(&self) -> Option<bool> {
    self.incremental.map(|v| v != "false")
  }
}

fn files(command: Command) -> Command {
  command
    .help_topic("files", "File selection")
    .constrain(Constraint::conflicts(InputRef::flag("stdin-files"), InputRef::arg("files")))
    .constrain(conflicts("stdin-files", "staged"))
    .constrain(conflicts("stdin-files", "dirty"))
    .constrain(conflicts("staged", "dirty"))
}

fn allow_no_files() -> Flag<bool, Required> {
  flag::boolean("allow-no-files")
    .group("File selection")
    .advanced()
    .hide_default()
    .describe("Succeed if no files match.")
}

fn global() -> Flag<bool, Required> {
  flag::boolean("global").hide_default().alias("g").describe("Use the global configuration.")
}

fn age() -> Flag<String> {
  flag::string("minimum-dependency-age")
    .hidden_alias("minimum-release-age")
    .value_hint("age")
    .describe("Minimum npm release age in minutes, an ISO 8601 duration, a date or a timestamp. Use 0 to disable.")
}

fn recursive() -> Flag<bool, Required> {
  flag::boolean("recursive").hide_default().alias("r").describe("Include nested configurations.")
}

fn plugin() -> Arg<Vec<PathBuf>, Optional> {
  arg::path("plugin").variadic().optional().describe("Plugin name, URL or npm specifier.")
}

fn minimum_age(value: Option<&String>) -> Result<Option<MinimumDependencyAgeArg>> {
  value.map(|v| MinimumDependencyAgeArg::from_str(v)).transpose()
}

type Request = Arc<OnceLock<Result<CliArgs>>>;

// Fujo actions return (). Hand one typed request back to the async host,
// which owns the environment and plugin lifecycle.
struct Routes<R> {
  globals: fujo::Pipeline<Globals, Settings>,
  reader: R,
  request: Request,
}

impl<R: StdInReader + 'static> Routes<R> {
  #[allow(clippy::result_large_err, reason = "Fujo's typed handler signature requires CliError")]
  fn bind<I: InputSet>(
    &self,
    policy: ConfigInput,
    command: Command,
    inputs: I,
    build: impl for<'a> Fn(I::Values<'a>, &mut Settings, &R) -> Result<SubCommand> + Send + Sync + 'static,
  ) -> Command {
    let reader = self.reader.clone();
    let request = self.request.clone();
    command.inputs(inputs).shared(&self.globals).action(move |ctx, values, settings| {
      let mut settings = settings.clone();
      let result = (|| -> Result<CliArgs> {
        let config = settings
          .config
          .as_ref()
          .map(|path| parse_config_arg(&path.to_string_lossy(), policy, ctx.sources, &reader))
          .transpose()?;
        let sub_command = build(values, &mut settings, &reader)?;
        Ok(CliArgs {
          config: match config {
            Some(ParsedConfig::Ready(config)) => Some(config),
            Some(ParsedConfig::Stdin) => Some(read_config_stdin(&reader)?),
            None => None,
          },
          sub_command,
          config_discovery: settings.discovery,
          discovery_explicit: settings.explicit,
          plugins: settings.plugins,
          log_level: settings.level,
          reload: settings.reload,
        })
      })();
      request
        .set(result)
        .map_err(|_| fujo::CliError::new("DUPLICATE_COMMAND", "Command already selected"))
    })
  }

  fn fmt(&self) -> Command {
    self.bind(
      ConfigInput::Any,
      files(Command::new("fmt").describe("Format files in place or pipe code through stdin."))
        .constrain(conflicts("stdin", "stdin-files"))
        .example("kprint fmt src", "Format a directory.")
        .example("kprint fmt --staged --diff", "Show edits to staged files.")
        .example("kprint fmt --stdin ts < app.ts", "Write formatted TypeScript to stdout."),
      (Files::default(), Format::default(), Write::default()),
      |(files, format, write), settings, reader| {
        let lines = write.lines.clone();
        if let Some(path) = write.stdin {
          let path = path.to_string_lossy().into_owned();
          let file_name_or_path = if path.contains('.') || path.chars().any(std::path::is_separator) {
            path
          } else {
            format!("file.{path}")
          };
          return Ok(SubCommand::StdInFmt(StdInFmtSubCommand {
            line_ranges: parse_stdin_fmt_line_ranges(lines)?,
            file_name_or_path,
            file_bytes: reader.read()?,
            patterns: files.patterns(settings, reader)?,
          }));
        }
        let mut patterns = files.patterns(settings, reader)?;
        let line_ranges = parse_fmt_line_ranges(lines, *files.stdin_files, &mut patterns);
        let enable_stable_format = !*write.skip_stable_format;
        Ok(SubCommand::Fmt(FmtSubCommand {
          line_ranges,
          diff: *write.diff,
          diff_format: format.diff(DiffFormat::Pretty),
          incremental: if enable_stable_format { format.incremental() } else { Some(false) },
          enable_stable_format,
          allow_no_files: patterns.only_staged || patterns.only_dirty || *format.allow_no_files,
          fail_on_change: *write.fail_on_change,
          only_staged: patterns.only_staged,
          only_dirty: patterns.only_dirty,
          patterns,
        }))
      },
    )
  }

  fn check(&self) -> Command {
    self.bind(
      ConfigInput::Any,
      files(Command::new("check").describe("Check formatting. Exit 20 if changes are needed."))
        .constrain(conflicts("list-different", "json"))
        .example("kprint check --staged", "Check staged files before committing.")
        .example("kprint check --list-different", "List files that need formatting."),
      (Files::default(), Format::default(), Check::default()),
      |(files, format, check), settings, reader| {
        let patterns = files.patterns(settings, reader)?;
        let json = *check.json;
        Ok(SubCommand::Check(CheckSubCommand {
          only_staged: patterns.only_staged,
          only_dirty: patterns.only_dirty,
          patterns,
          incremental: format.incremental(),
          list_different: *check.list_different,
          json,
          diff_format: format.diff(if json { DiffFormat::Unified } else { DiffFormat::Pretty }),
          allow_no_files: *format.allow_no_files,
          fail_fast: check.fail_fast.map_or(settings.level == LogLevel::Silent && !json, |v| v != "false"),
        }))
      },
    )
  }

  fn init(&self) -> Command {
    self.bind(
      ConfigInput::WritableFile,
      Command::new("init")
        .describe("Create or extend a configuration.")
        .constrain(conflicts("preferences", "yes"))
        .constrain(conflicts("preferences", "global"))
        .constrain(conflicts("preferences", "config")),
      (
        global(),
        age(),
        flag::boolean("preferences")
          .hide_default()
          .describe("Choose formatting preferences interactively."),
        flag::boolean("yes").hide_default().alias("y").describe("Accept defaults without prompting."),
      ),
      |(global, age, preferences, yes), settings, _| {
        if *global && settings.explicit {
          bail!("--global conflicts with --config-discovery");
        }
        Ok(SubCommand::Config(ConfigSubCommand::Init {
          preferences: *preferences,
          global: *global,
          yes: *yes,
          minimum_dependency_age: minimum_age(age)?,
        }))
      },
    )
  }

  fn add(&self) -> Command {
    self.bind(
      ConfigInput::WritableFile,
      Command::new("add")
        .describe("Add plugins to the configuration.")
        .constrain(conflicts("checksum", "no-version"))
        .constrain(conflicts("checksum", "package-json")),
      (
        global(),
        age(),
        plugin(),
        flag::boolean("no-version").hide_default().describe("Leave npm versions unpinned."),
        flag::boolean("package-json")
          .hide_default()
          .describe("Add npm plugins to devDependencies and leave their specifiers unpinned."),
        flag::boolean("checksum").hide_default().describe("Include a checksum even for Wasm plugins."),
      ),
      |(global, age, names, no_version, package_json, checksum), settings, _| {
        settings.global(*global)?;
        Ok(SubCommand::Config(ConfigSubCommand::Add {
          names: path_strings(names.cloned().unwrap_or_default()),
          no_version: *no_version || *package_json,
          package_json: *package_json,
          checksum: *checksum,
          minimum_dependency_age: minimum_age(age)?,
        }))
      },
    )
  }

  fn install(&self, policy: ConfigInput) -> Command {
    self.bind(
      policy,
      Command::new("install").describe("Download configured plugins without formatting files."),
      (global(), plugin(), recursive()),
      |(global, names, recursive), settings, _| {
        settings.global(*global)?;
        Ok(SubCommand::Config(ConfigSubCommand::Install(InstallSubCommand {
          names: path_strings(names.cloned().unwrap_or_default()),
          recursive: *recursive,
        })))
      },
    )
  }

  fn config(&self) -> Command {
    let update = self.bind(
      ConfigInput::WritableFile,
      Command::new("update")
        .alias("upgrade")
        .describe("Update plugins and versioned npm configurations.")
        .constrain(conflicts("recursive", "global")),
      (
        global(),
        age(),
        flag::boolean("yes").hide_default().alias("y").describe("Apply all updates without prompting."),
        flag::boolean("dry-run").hide_default().describe("Preview updates without writing changes."),
        recursive(),
      ),
      |(global, age, yes, dry_run, recursive), settings, _| {
        settings.global(*global)?;
        if *recursive && settings.explicit {
          bail!("--recursive conflicts with --config-discovery");
        }
        if !*recursive && !*global && !settings.explicit {
          settings.discovery = Some(ConfigDiscovery::IgnoreDescendants);
        }
        Ok(SubCommand::Config(ConfigSubCommand::Update {
          yes: *yes,
          dry_run: *dry_run,
          minimum_dependency_age: minimum_age(age)?,
        }))
      },
    );
    let edit = self.bind(
      ConfigInput::WritableFile,
      Command::new("edit").describe("Open the configuration in an editor."),
      global(),
      |global, settings, _| {
        settings.global(*global)?;
        Ok(SubCommand::Config(ConfigSubCommand::Edit))
      },
    );
    Command::new("config")
      .describe("Edit configuration and update plugins.")
      .command(self.init())
      .command(self.add())
      .command(self.install(ConfigInput::WritableFile))
      .command(update)
      .command(edit)
  }
}

#[allow(clippy::result_large_err, reason = "Fujo's pipeline signature requires CliError")]
fn routes<R: StdInReader + 'static>(reader: R, request: Request) -> Routes<R> {
  let globals = fujo::pipeline(Globals::default()).derive(|ctx, g, ()| {
    let level = match (*g.verbose, g.log_level.map(String::as_str)) {
      (true, Some(_)) => return Err(fujo::CliError::parse("CONFLICT", "--verbose conflicts with --log-level")),
      (true, _) | (_, Some("debug")) => LogLevel::Debug,
      (_, Some("warn")) => LogLevel::Warn,
      (_, Some("error")) => LogLevel::Error,
      (_, Some("silent")) => LogLevel::Silent,
      _ => LogLevel::Info,
    };
    Ok(Settings {
      config: g.config.cloned(),
      discovery: g.config_discovery.copied(),
      explicit: ctx.sources.flags.get("config-discovery").is_some_and(|s| s.stage == fujo::Stage::Cli),
      plugins: path_strings(g.plugins.clone()),
      reload: g.reload.copied().unwrap_or_default(),
      level,
    })
  });
  Routes { reader, request, globals }
}

pub(super) fn plugin_help(reader: impl StdInReader + 'static, request: Request, text: String) -> Cli {
  let r = routes(reader, request);
  Cli::new("kprint")
    .share(&r.globals)
    .command(r.bind(ConfigInput::Any, Command::new("plugin-help"), (), move |(), _, _| {
      Ok(SubCommand::PluginHelp(text.clone()))
    }))
}

pub(super) fn cli(reader: impl StdInReader + 'static, request: Request) -> Cli {
  let r = routes(reader, request);
  let cli = Cli::new("kprint")
    .version(version())
    .describe("Format code or check it in CI. Use kprint --help=all for plugin links.")
    .builtins(Builtins {
      help: true,
      ..Builtins::none()
    })
    .share(&r.globals)
    .command(r.fmt())
    .command(r.check())
    .command(r.init())
    .command(r.add())
    .command(r.install(ConfigInput::Any))
    .command(r.config())
    .command(
      r.bind(
        ConfigInput::Any,
        files(
          Command::new("file-paths")
            .alias("output-file-paths")
            .describe("List files selected for formatting."),
        ),
        Files::default(),
        |files, s, reader| {
          Ok(SubCommand::OutputFilePaths(OutputFilePathsSubCommand {
            patterns: files.patterns(s, reader)?,
          }))
        },
      ),
    )
    .command(
      r.bind(
        ConfigInput::Any,
        Command::new("resolved-config")
          .alias("output-resolved-config")
          .describe("Show the effective settings for each plugin."),
        flag::path("file").describe("Resolve settings for a specific file."),
        |file, _, _| {
          Ok(SubCommand::OutputResolvedConfig(OutputResolvedConfigSubCommand {
            file_path: file.map(|p| p.to_string_lossy().into_owned()),
          }))
        },
      ),
    )
    .command(
      r.bind(
        ConfigInput::Any,
        Command::new("schema")
          .alias("output-schema")
          .describe("Print the JSON schema including plugin settings."),
        flag::boolean("allow-incomplete").hide_default().describe("Allow missing plugin schemas."),
        |allow, _, _| Ok(SubCommand::Schema(SchemaSubCommand { allow_incomplete: *allow })),
      ),
    )
    .command(r.bind(
      ConfigInput::Any,
      Command::new("incremental-state").describe("Show what invalidates the formatting cache."),
      (),
      |(), _, _| Ok(SubCommand::IncrementalState),
    ))
    .command(
      r.bind(
        ConfigInput::Any,
        files(
          Command::new("format-times")
            .alias("output-format-times")
            .describe("Measure formatting time per file."),
        ),
        (Files::default(), allow_no_files()),
        |(files, allow), s, reader| {
          Ok(SubCommand::OutputFormatTimes(OutputFormatTimesSubCommand {
            patterns: files.patterns(s, reader)?,
            allow_no_files: *allow,
          }))
        },
      ),
    )
    .command(r.bind(
      ConfigInput::Any,
      Command::new("clear-cache").describe("Delete cached plugins and formatting data."),
      (),
      |(), _, _| Ok(SubCommand::ClearCache),
    ))
    .command(r.bind(
      ConfigInput::Any,
      Command::new("upgrade").describe("Upgrade the kprint executable."),
      (),
      |(), _, _| Ok(SubCommand::Upgrade),
    ))
    .completions()
    .command(r.bind(
      ConfigInput::Any,
      Command::new("license").describe("Print license information."),
      (),
      |(), _, _| Ok(SubCommand::License),
    ))
    .command(r.bind(ConfigInput::Any, Command::new("editor-info").hidden(), (), |(), _, _| {
      Ok(SubCommand::EditorInfo)
    }))
    .command(r.bind(
      ConfigInput::Protocol,
      Command::new("editor-service").hidden(),
      flag::parse::<u32>("parent-pid").required(),
      |pid, _, _| Ok(SubCommand::EditorService(EditorServiceSubCommand { parent_pid: *pid })),
    ))
    .command(r.bind(
      ConfigInput::Protocol,
      Command::new("lsp").describe("Start the formatting language server."),
      (),
      |(), _, _| Ok(SubCommand::Lsp),
    ));
  #[cfg(target_os = "windows")]
  let cli = cli.command(
    Command::new("hidden")
      .hidden()
      .command(
        r.bind(ConfigInput::Any, Command::new("windows-install"), arg::path("install-path"), |path, _, _| {
          Ok(SubCommand::Hidden(HiddenSubCommand::WindowsInstall(path.to_string_lossy().into_owned())))
        }),
      )
      .command(
        r.bind(ConfigInput::Any, Command::new("windows-uninstall"), arg::path("install-path"), |path, _, _| {
          Ok(SubCommand::Hidden(HiddenSubCommand::WindowsUninstall(path.to_string_lossy().into_owned())))
        }),
      ),
  );
  cli
}
