use fujo::Builtins;
use fujo::Cli;
use fujo::Command;
use fujo::arg;
use fujo::command::Constraint;
use fujo::flag;
use fujo::schema::InputRef;
use fujo::value;

use super::ConfigDiscovery;
use super::FileLineRanges;
use super::ReloadArg;

fn conflicts(left: &str, right: &str) -> Constraint {
  Constraint::conflicts(InputRef::flag(left), InputRef::flag(right))
}

fn global(command: Command) -> Command {
  command
    .flag(flag::boolean("global").hide_default().alias("g").describe("Use the global configuration."))
    .constrain(conflicts("global", "config-discovery"))
}

fn age(command: Command) -> Command {
  command.flag(
    flag::string("minimum-dependency-age")
      .hidden_alias("minimum-release-age")
      .value_hint("age")
      .describe("Minimum npm release age in minutes, an ISO 8601 duration, a date or a timestamp. Use 0 to disable."),
  )
}

fn init() -> Command {
  age(global(
    Command::new("init").describe("Create a configuration or add plugins to an existing one."),
  ))
  .flag(
    flag::boolean("preferences")
      .hide_default()
      .describe("Choose formatting preferences interactively."),
  )
  .flag(flag::boolean("yes").hide_default().alias("y").describe("Accept defaults without prompting."))
  .constrain(conflicts("preferences", "yes"))
  .constrain(conflicts("preferences", "global"))
  .constrain(conflicts("preferences", "config"))
}

fn add() -> Command {
  age(global(Command::new("add").describe("Add plugins to the configuration.")))
    .arg(arg::path("plugin").variadic().optional().describe("Plugin name, URL or npm specifier."))
    .flag(flag::boolean("no-version").hide_default().describe("Leave npm versions unpinned."))
    .flag(
      flag::boolean("package-json")
        .hide_default()
        .describe("Add npm plugins to devDependencies and leave their specifiers unpinned."),
    )
    .flag(flag::boolean("checksum").hide_default().describe("Include a checksum even for Wasm plugins."))
    .constrain(conflicts("checksum", "no-version"))
    .constrain(conflicts("checksum", "package-json"))
}

fn install() -> Command {
  global(Command::new("install").describe("Download configured plugins without formatting files."))
    .arg(arg::path("plugin").variadic().optional())
    .flag(flag::boolean("recursive").hide_default().alias("r").describe("Include nested configurations."))
}

fn config() -> Command {
  let update = age(global(
    Command::new("update")
      .alias("upgrade")
      .describe("Update plugins and versioned npm configurations."),
  ))
  .flag(flag::boolean("yes").hide_default().alias("y").describe("Apply all updates without prompting."))
  .flag(flag::boolean("dry-run").hide_default().describe("Preview updates without writing changes."))
  .flag(flag::boolean("recursive").hide_default().alias("r").describe("Include nested configurations."))
  .constrain(conflicts("recursive", "global"))
  .constrain(conflicts("recursive", "config-discovery"));
  Command::new("config")
    .describe("Manage configuration files and plugins.")
    .command(init())
    .command(add())
    .command(install())
    .command(update)
    .command(global(Command::new("edit").describe("Open the configuration in an editor.")))
}

fn files(command: Command) -> Command {
  command
    .arg(arg::path("files").variadic().optional().describe("Files, directories or glob patterns."))
    .flag(
      flag::boolean("stdin-files")
        .hide_default()
        .describe("Read one file pattern per line from stdin."),
    )
    .flag(
      flag::array("includes-override", value::path())
        .variadic()
        .hide_default()
        .describe("Replace configured include patterns."),
    )
    .flag(
      flag::array("excludes", value::path())
        .variadic()
        .hide_default()
        .describe("Exclude additional patterns."),
    )
    .flag(
      flag::array("excludes-override", value::path())
        .variadic()
        .hide_default()
        .describe("Replace configured exclude patterns."),
    )
    .flag(flag::boolean("allow-node-modules").hide_default().describe("Search inside node_modules."))
    .flag(flag::boolean("no-gitignore").hide_default().describe("Ignore .gitignore rules."))
    .flag(flag::boolean("staged").hide_default().describe("Select only staged files."))
    .flag(flag::boolean("dirty").hide_default().describe("Select only changed files."))
    .constrain(Constraint::conflicts(InputRef::flag("stdin-files"), InputRef::arg("files")))
    .constrain(conflicts("stdin-files", "staged"))
    .constrain(conflicts("stdin-files", "dirty"))
    .constrain(conflicts("staged", "dirty"))
}

fn allow_empty(command: Command) -> Command {
  files(command).flag(flag::boolean("allow-no-files").hide_default().describe("Succeed if no files match."))
}

fn format_options(command: Command) -> Command {
  allow_empty(command)
    .flag(
      flag::enumeration("incremental", ["true", "false"])
        .optional_value("true".into())
        .describe("Reuse results for unchanged files."),
    )
    .flag(flag::enumeration("diff-format", ["pretty", "unified"]).describe("Choose how to display changes."))
}

fn fmt() -> Command {
  format_options(Command::new("fmt").describe("Format files in place."))
    .flag(
      flag::path("stdin")
        .value_hint("extension-or-path")
        .describe("Format stdin and write to stdout. Use an absolute path to apply file filters."),
    )
    .constrain(conflicts("stdin", "stdin-files"))
    .flag(flag::boolean("diff").hide_default().describe("Show the changes made to each file."))
    .flag(
      flag::array("lines", value::parse::<FileLineRanges>())
        .hide_default()
        .value_hint("range")
        .describe("Format inclusive line ranges, e.g. src/main.ts:10-20,35-40 or 10-20 for stdin. Repeat for more files."),
    )
    .flag(
      flag::boolean("skip-stable-format")
        .hide_default()
        .describe("Skip repeated passes and disable incremental formatting."),
    )
    .flag(flag::boolean("fail-on-change").hide_default().describe("Exit with code 20 if files changed."))
    .example("kprint fmt src", "Format a directory.")
    .example("kprint fmt -c ./kprint.toml", "Use a specific configuration.")
    .example("kprint fmt --stdin ts", "Format TypeScript from stdin.")
}

fn check() -> Command {
  format_options(Command::new("check").describe("Check formatting without writing files."))
    .flag(
      flag::boolean("list-different")
        .hide_default()
        .describe("Print only the paths of unformatted files."),
    )
    .flag(flag::boolean("json").hide_default().describe("Print one JSON object per unformatted file."))
    .flag(
      flag::enumeration("fail-fast", ["true", "false"])
        .optional_value("true".into())
        .describe("Stop at the first unformatted file."),
    )
    .constrain(conflicts("list-different", "json"))
}

pub(super) fn cli() -> Cli {
  let cli = Cli::new("kprint")
    .version(env!("CARGO_PKG_VERSION").trim_end_matches("-kjanat"))
    .describe("Format source code with plugins.")
    .builtins(Builtins {
      help: true,
      ..Builtins::none()
    })
    .flag(
      flag::path("config")
        .alias("c")
        .value_hint("config")
        .describe("Use a path, URL, inline JSON or TOML, or - for stdin. A bare -c also reads stdin."),
    )
    .flag(
      flag::parse::<ConfigDiscovery>("config-discovery")
        .optional_value(ConfigDiscovery::Default)
        .suggestions(["true", "false", "global", "ignore-descendants"])
        .describe("Choose true, false, global or ignore-descendants."),
    )
    .flag(
      flag::array("plugins", value::path())
        .variadic()
        .hide_default()
        .describe("Override plugins with URLs or paths. Use -- before file patterns."),
    )
    .flag(
      flag::parse::<ReloadArg>("reload")
        .optional_value(ReloadArg { config: true, plugins: true })
        .suggestions(["config", "plugins", "all"])
        .describe("Refresh cached remote config, plugins or both."),
    )
    .flag(
      flag::enumeration("log-level", ["debug", "info", "warn", "error", "silent"])
        .alias("L")
        .describe("Set logging verbosity (default info)."),
    )
    .flag(flag::boolean("verbose").hide_default().hidden())
    .command(fmt())
    .command(check())
    .command(init())
    .command(add())
    .command(install())
    .command(config())
    .command(files(
      Command::new("file-paths")
        .alias("output-file-paths")
        .describe("List files selected for formatting."),
    ))
    .command(
      Command::new("resolved-config")
        .alias("output-resolved-config")
        .describe("Print resolved plugin settings.")
        .flag(flag::path("file").describe("Resolve settings for a specific file.")),
    )
    .command(
      Command::new("schema")
        .alias("output-schema")
        .describe("Print the JSON schema including plugin settings.")
        .flag(flag::boolean("allow-incomplete").hide_default().describe("Allow missing plugin schemas.")),
    )
    .command(Command::new("incremental-state").describe("Show the inputs to incremental cache invalidation."))
    .command(allow_empty(
      Command::new("format-times")
        .alias("output-format-times")
        .describe("Measure formatting time per file."),
    ))
    .command(Command::new("clear-cache").describe("Delete cached plugins and formatting data."))
    .command(Command::new("upgrade").describe("Upgrade the kprint executable."))
    .command(
      Command::new("completions")
        .describe("Generate shell completions.")
        .arg(arg::enumeration("shell", fujo_core::command::SHELLS)),
    )
    .command(Command::new("license").describe("Print license information."))
    .command(Command::new("editor-info").hidden())
    .command(Command::new("editor-service").hidden().flag(flag::parse::<u32>("parent-pid").required()))
    .command(Command::new("lsp").describe("Start the formatting language server."));
  #[cfg(target_os = "windows")]
  let cli = cli.command(
    Command::new("hidden")
      .hidden()
      .command(Command::new("windows-install").arg(arg::path("install-path")))
      .command(Command::new("windows-uninstall").arg(arg::path("install-path"))),
  );
  cli
}
