---
title: Global Configuration
description: Documentation on global configuration.
layout: layouts/documentation.njk
---

# Global Configuration

You can maintain a global configuration file that applies formatting config when the current folder does not have a local kprint configuration file.

## Initializing a Global Configuration

Create a global configuration file by running:

```sh
kprint init --global
```

This creates a `kprint.jsonc` file in your system's configuration directory. The default location is:

- **Linux/macOS**: `~/.config/dprint/kprint.jsonc` (or `$XDG_CONFIG_HOME/dprint/kprint.jsonc`)
  - Note: On macOS, it will use the config file in `$HOME/Library/Application Support/dprint` if that folder exists.
- **Windows**: `%APPDATA%\dprint\kprint.jsonc`

The CLI reads `kprint.toml`, `kprint.jsonc` or `kprint.json` from that directory, and falls back to `dprint.toml`, `dprint.jsonc` or `dprint.json`.

You can customize the global config directory by setting the `KPRINT_CONFIG_DIR` environment variable.

## Editor settings

You can use `kprint lsp` without a settings file. By default, formatting a single file works the same way as formatting it inside a workspace. **Format-on-save can run commands from the file's project configuration.** Only format files whose configuration you trust.

To limit project commands and external process plugins to workspace files, put this in `settings.json` beside your global `kprint.toml` or `kprint.jsonc` and restart the language server.

```json
{
  "editor": {
    "requireWorkspace": true
  }
}
```

On Linux the usual path is `~/.config/dprint/settings.json`. On Windows it's `%APPDATA%\dprint\settings.json`. On macOS use the global configuration directory above. If you set `KPRINT_CONFIG_DIR`, kprint reads `settings.json` directly from that directory. When it is unset or blank, the legacy configuration directory override takes precedence over the platform default. If the selected directory has no settings file, the language server uses the defaults below. The file is optional and accepts JSON with comments. kprint only reads it. Project and remote configurations cannot override these settings. They do not affect `kprint fmt`.

### Defaults

Each setting is optional. Restart the language server or legacy editor service after changes. `kprint editor-info` reads the file each time it runs.

| Setting                      | `kprint lsp`          | `editor-service` and `editor-info` (schema 5) |
| ---------------------------- | --------------------- | --------------------------------------------- |
| `editor.requireWorkspace`    | `false`               | No workspace information available            |
| `editor.allowProcessPlugins` | `true` for formatting | `false`                                       |
| `editor.trustedDomains`      | No domain restriction | Built-in HTTPS domains                        |

### Workspace folders

`editor.requireWorkspace` defaults to `false`. When enabled, the language server checks that the file's resolved path is inside an active folder reported by the editor. It uses `workspaceFolders`, or `rootUri` when the editor omits the folder list. A symlink pointing outside the folder does not qualify. Only add folders you trust.

When the check fails, kprint skips project `exec` commands and external process plugins. Wasm formatting still works. This covers standalone files, files in removed folders and editors that send no root. When kprint falls back to your global configuration, its built-in `exec` commands can still run. For example, your global `rustfmt --edition 2024` can format a scratch Rust file. A project that extends the global configuration is still a project.

Hover and completion never launch external formatters. The [remote command rules](/plugins/exec) still apply to formatting.

### Process plugins and commands

Set `editor.allowProcessPlugins` to `false` to disable external process plugins and all `exec` commands, including global ones. The language server can still use Wasm. Legacy tools report an error if the requested operation needs a blocked process. Setting this option to `true` enables process formatting in those tools. It does not override `requireWorkspace` in the language server.

### Downloads

Omit `editor.trustedDomains` to leave LSP downloads unrestricted. Supplying an array turns on the HTTPS allowlist for the language server and adds the listed hosts to the built-in set for both services. An empty array allows only the built-in domains.

The built-in domains are `registry.npmjs.org`, `plugins.dprint.dev`, `github.com`, and `githubusercontent.com`. Use hostnames without schemes or paths. Subdomains are included and every redirect target is checked. Downloads outside the allowed set are blocked without a prompt.

For example, to allow a private plugin server alongside the built-in hosts and disable all external formatters, use the following settings.

```json
{
  "editor": {
    "trustedDomains": ["plugins.example.com"],
    "allowProcessPlugins": false
  }
}
```

If kprint cannot read or parse an existing settings file, it logs a warning and blocks editor downloads and external formatters. Correct the file and restart the service.

## Managing the Global Configuration

Add plugins to your global configuration (alternatively use the `-g` alias instead of `--global`):

```sh
kprint add --global typescript
```

Update plugins in your global configuration:

```sh
kprint config update --global
```

Edit your global configuration file:

```sh
kprint config edit --global
```

The editor to use for the global config follows the same rules as [Editing Config via CLI](/config#editing-config-via-cli) (set the `KPRINT_EDITOR` environment variable to customize it)

## Using the Global Configuration

Once setup, the global configuration will be used by default when there's no kprint or dprint configuration file in the current directory tree; however, to prevent accidentally formatting such directories, a prompt is shown when calling `kprint fmt`:

```
> kprint fmt
Warning You're not in a kprint project. Format '/home/david/dev/scratch' anyway? (Y/n) █

Hint: Specify the directory to bypass this prompt in the future (ex. `kprint fmt .`)
```

As the hint states, you can bypass the confirmation prompt by providing the current directory:

```
> kprint fmt .
Formatted 1 file.
```

To format files using only the global configuration and ignore local configuration files use:

```sh
kprint fmt --config-discovery=global
```
