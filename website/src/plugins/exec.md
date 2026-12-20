---
title: Built-in exec
description: Run local formatters such as rustfmt and gofmt from kprint.
layout: layouts/documentation.njk
---

# Built-in exec

Use `exec` to format files with a command installed on your machine. kprint sends the source to the command on stdin and reads the formatted text from stdout. Install the formatter itself and put it on your `PATH`. No plugin download or `plugins` entry is required.

**Only run configurations you trust.** Commands run with your user permissions. [Remote commands](#commands-in-remote-configuration) require explicit local permission.

## Format Rust with rustfmt

Add this to a local `kprint.toml`, or to your [global configuration](/global-config) to reuse it across projects.

```toml
[[exec.commands]]
command = ["rustfmt", "--edition", "2024", "--emit", "stdout"]
exts    = ["rs"]
```

Try it without modifying a file.

```sh
printf '%s\n' 'fn main(){println!("hello");}' | kprint fmt --stdin rs
```

You should see the formatted source.

```text
fn main() {
    println!("hello");
}
```

Run `kprint check src` to check the files in a directory or `kprint fmt src` to write the changes. If kprint cannot find the formatter, run `rustfmt --version` in the same environment. Editors may use a different `PATH` from your terminal.

## Add another formatter

Append another `[[exec.commands]]` table for each command. For example, to format Go files with `gofmt` and simplify expressions, add the following.

```toml
[[exec.commands]]
command = ["gofmt", "-s"]
exts    = ["go"]
```

## Ordering and updates

By default, exec runs after the plugins listed in your configuration. To control its position, put `"exec"` in the `plugins` array where you want it to run. Use a command's `associations` to run it after another formatter on matching files. Setting associations on the whole exec formatter instead assigns those files to exec.

kprint recognizes legacy references such as `npm:@dprint/exec` and published exec manifest URLs and uses the built-in formatter at that position. You can replace those references with `"exec"`. Upgrading kprint updates exec. Update the external tools separately.

Run `kprint --help=all` to see documentation links for configured formatters. Run `kprint schema` to inspect the options supported by your installed version.

## Execution limits

- kprint stops a command if it times out or formatting is cancelled.
- Standard output is limited to ten times the input size plus 1 MiB. On failure, kprint keeps the last 64 KiB of stderr for diagnostics.
- Files that need the same `setupCommand` share one setup process. Each file waits up to `setupTimeout` seconds (default 300). The process stops when no files are waiting.
- A successful setup is reused. After a failure, kprint waits 10 seconds before retrying and doubles that delay for each subsequent failure. After five consecutive failures, restart the formatter to try again.

## Command forms

`"command"` and `"setupCommand"` each take one of three forms:

```toml
# a command line: parts are separated by spaces, and a part in double quotes may contain spaces
[[exec.commands]]
command = "rustfmt --emit stdout"
exts    = ["rs"]

# the program and its arguments
[[exec.commands]]
command = ["gofmt", "-s"]
exts    = ["go"]

# the program, its arguments and environment variables
[[exec.commands]]
command = { executable = "/opt/My Tools/taplo", args = ["fmt", "-"], env = { RUST_LOG = "warn" } }
exts    = ["toml"]
```

- An array or `"args"` passes each argument as it is, through no shell. Empty arguments, spaces and quotes stay.
- `"env"` sets variables over the ones kprint runs with. The program is looked up on the `"PATH"` it sets.
- A command's arguments and `"env"` values may use `{{file_path}}` and the other variables. A setup command's arguments and `"env"` values are used as they are.

## Argument placeholders

Use `{{file_path}}`, `{{file_path_with_ext}}`, `{{ext}}`, `{{line_width}}`, `{{use_tabs}}`, `{{indent_width}}`, `{{cwd}}` or `{{timeout}}` in command arguments and environment values. Values are passed without HTML escaping. Spaces inside the braces are optional. Use `\{{` for literal braces. Unknown placeholders are configuration errors.

On Windows, kprint looks up commands using `PATHEXT`, including `.cmd` and `.bat` files.

## Served commands

A command with `"serve": true` starts once and formats every file it matches. This suits tools that are slow to start, such as a .NET or JVM formatter:

```toml
[[exec.commands]]
command = "dotnet tools/roslyn-format/bin/RoslynFormat.dll --serve"
exts    = ["cs"]
serve   = true
workers = 2
```

kprint writes each file to the command's stdin as one line of JSON:

```json
{ "path": "src/Program.cs", "text": "...", "lineWidth": 120, "indentWidth": 4, "useTabs": false }
```

The command answers each line with one line on stdout:

- `{"text": "..."}` with the formatted text.
- `{"error": "..."}` when it can't format the file, ex. for a syntax error. That file fails, and the command goes on with the next one.

The rest of how it runs:

- `"workers"` (default: `1`) sets how many processes of the command format files at once.
- Its arguments and `"env"` values can't use `{{file_path}}`, `{{file_path_with_ext}}`, or `{{ext}}`, as one process formats every file. Each request carries the file's path and settings, and the other variables are available.
- `"timeout"` applies to each answer. A process that exits, answers with something else, or takes longer fails the file it was formatting and is killed. The next file starts a new process.
- A process that formats no file for 5 minutes ends, and every process ends with kprint.
- Files travel as JSON text, so a file that isn't UTF-8 fails.

## Commands in remote configuration

Commands run programs, so like process plugins and `"includes"`, the exec commands and plugin of a remote configuration file (ex. one `"extends"` refers to by url) are ignored unless a local configuration file allows them with `"playWithFire"` in its exec configuration:

```jsonc
{
  "extends": "https://example.com/kprint.json",
  "exec": {
    // run any program the remote configuration's commands specify
    "playWithFire": true
    // or only commands (and setup commands) that run these programs
    // "playWithFire": ["tombi", "rustfmt"]
  }
}
```

This includes the commands in its `"overrides"`. Its `"cwd"` (the directory commands run in, which decides what a command with a relative path runs, including your local commands) is only used with `"playWithFire": true`. A remote configuration can't allow itself. When none of its commands are allowed, its exec plugin is ignored too.

Remote command checks follow the built-in formatter's host-owned contract for
every exec alias, including versioned and unversioned references. A program
allowlist permits only command-line invocations whose executables can be checked.
Structured invocations (arrays or objects), persistent commands such as `serve`,
and unrecognized command properties require `"playWithFire": true`.

Of the other remote exec properties, only `"lineWidth"`, `"indentWidth"`,
`"useTabs"`, and `"cacheKey"` are accepted without `"playWithFire": true`.
`"timeout"` and `"setupTimeout"` require it so remote commands stay within local
execution limits. Other properties can affect what runs and also require it.

A remote command that sets its own `"cwd"` requires `"playWithFire": true` when
its executable is a relative path, or when a named executable is resolved using
a relative PATH entry. On Windows, batch files (`.cmd` or `.bat`, including npm
shims) require it because they execute through `cmd.exe`. Commands using
`"cacheKeyFiles"` require it because they read local files beyond the permission
to run an allowlisted program.

A nested configuration file with `"inherit": true` inherits the remote commands its ancestor allowed, unless it specifies `"playWithFire"` itself: then it only inherits the ones that allows, and what its ancestor's local configuration files specified in their place (ex. their own `"commands"` or `"cwd"`).

Local or self-hosted manifests identifying the external exec plugin are
rejected; replace those entries with `"exec"` and keep the `exec` configuration.

A manifest or cached identity naming `dprint-plugin-exec` is rejected before its
executable starts. If a differently named manifest starts a plugin that reports
that name at runtime, rejection happens after startup and the metadata exchange.
Startup side effects can already have occurred. Treat every process plugin as
executable code and apply the usual configuration trust requirements; the
identity check cannot establish what an unknown executable will do before it runs.

## File paths and matching

`exts` and `fileNames` match case-insensitively, including Unicode letters. Command associations match the real path relative to the configuration directory.

- `{{file_path}}` is the real file path. A shebang-derived extension never changes this value.
- `{{file_path_with_ext}}` is the path passed to parsers. For an extensionless `build` script mapped to `sh`, it ends in `build.dprint-ext-added.sh`.
- `{{ext}}` is the parser-facing extension without its dot, or an empty string when there is no extension. Its case is preserved.

For ordinary files both path variables have the same value. A real filename containing `.dprint-ext-added.` is preserved. Served commands receive the real path in each request. Exec formats whole files and reports that range formatting is unsupported.
