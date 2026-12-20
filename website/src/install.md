---
title: Install
description: Documentation on installing kprint.
layout: layouts/documentation.njk
---

# Install kprint <!-- rumdl-disable-line single-title -->

- Shell (Mac, Linux, WSL, FreeBSD 14.4+ amd64):

  Requires `curl`, `unzip`, and `jq`.

  On FreeBSD, install these with `pkg install curl unzip jq`.

  ```sh
  curl -fsSL https://dprint.kjanat.dev/install.sh | sh
  ```

- PowerShell (Windows):

  ```sh
  iwr https://dprint.kjanat.dev/install.ps1 -useb | iex
  ```

- [Scoop](https://scoop.sh/) (Windows), from the [kjanat bucket](https://github.com/kjanat/scoop-bucket):

  ```sh
  scoop bucket add kjanat https://github.com/kjanat/scoop-bucket
  scoop install kjanat/kprint
  ```

- [Homebrew](https://brew.sh/) (Mac, Linux), from the [kjanat tap](https://github.com/kjanat/homebrew-tap):

  ```sh
  brew trust kjanat/tap
  brew install kjanat/tap/kprint
  ```

- [AUR](https://aur.archlinux.org/packages?K=kprint) (Arch Linux):

  ```sh
  # prebuilt binary
  yay -S kprint-bin
  # or built from the release source
  yay -S kprint
  # or built from master
  yay -S kprint-git
  ```

- [Cargo](https://doc.rust-lang.org/cargo/) (builds and installs from the [repository](https://github.com/kjanat/kprint) source):

  ```sh
  cargo install --locked --git https://github.com/kjanat/kprint kprint --bin kprint
  ```

- [npm](https://www.npmjs.com/package/@kprint/kprint):

  ```sh
  # for your project
  npm install @kprint/kprint
  npx kprint help

  # or install globally
  npm install -g @kprint/kprint
  kprint help
  ```

  [@kjanat/fmt](https://www.npmjs.com/package/@kjanat/fmt) runs `kprint fmt` as
  `fmt`: `npx @kjanat/fmt`.

- [mise](https://mise.jdx.dev), from the GitHub releases:

  ```sh
  # for your project
  mise use github:kjanat/kprint
  mise x github:kjanat/kprint -- kprint help

  # or install globally
  mise use --global github:kjanat/kprint
  kprint help
  ```

- [Docker](https://github.com/kjanat/kprint/pkgs/container/kprint), for Linux amd64, arm64 and ppc64le:

  ```sh
  docker run --rm -v "$PWD:/work" ghcr.io/kjanat/kprint fmt
  ```

For binaries and source, see the [GitHub releases](https://github.com/kjanat/kprint/releases).

## Check your installation

Run `kprint --version` to check which version is active. The shell and PowerShell installers use `~/.kprint/bin` by default. Set `KPRINT_INSTALL` before installation to choose a different directory.

## Editor extensions

- [Visual Studio Code](https://marketplace.visualstudio.com/items?itemName=dprint.dprint)
- [IntelliJ](https://plugins.jetbrains.com/plugin/18192-dprint)
- Neovim with [nvim-lspconfig](https://github.com/neovim/nvim-lspconfig/blob/master/doc/server_configurations.md#dprint)

These extensions look for `dprint`. If you installed with Cargo, point your editor at `kprint`. For other LSP clients, use `kprint lsp`.

Formatting on save can run project commands without prompting, even outside the workspace. See [Editor settings](/global-config#editor-settings) to restrict commands and downloads.

[Set up kprint](/setup)
