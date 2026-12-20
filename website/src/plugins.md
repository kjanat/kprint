---
title: Plugins
description: Links to kprint formatting plugins.
layout: layouts/documentation.njk
---

# Plugins

Use [built-in exec](/plugins/exec/) to run a local formatter such as rustfmt or gofmt. Configure commands directly in `kprint.toml`. They run with your user permissions.

For downloadable formatters, kprint supports two plugin types.

- Wasm plugins run in a sandbox.
- Process plugins run as executables with your user permissions. Supply a checksum to verify the download.

For the latest version and copy-paste URL of every plugin, see [plugins.dprint.dev](https://plugins.dprint.dev).

## Wasm Plugins

- [Typescript / JavaScript](/plugins/typescript)
- [JSON](/plugins/json)
- [Markdown](/plugins/markdown)
- [TOML](/plugins/toml)
- [Dockerfile](/plugins/dockerfile)
- [Biome](/plugins/biome) (JS/TS/JSON)
- [Oxc](/plugins/oxc) (JS/TS)
- [Malva](/plugins/malva) (CSS/SCSS/Sass/Less)
- [Markup_fmt](/plugins/markup_fmt) (HTML/Vue/Svelte/Astro/Angular/Jinja/Twig/Nunjucks/Vento)
- [Pretty GraphQL](/plugins/pretty_graphql) (GraphQL)
- [Pretty YAML](/plugins/pretty_yaml) (YAML)
- [Mago](/plugins/mago) (PHP)
- [Ruff](/plugins/ruff) (Python)
- [Jupyter](/plugins/jupyter)
- [Gofumpt](/plugins/gofumpt) (Go)
- [Panache](/plugins/panache) (Quarto/Pandoc/R Markdown/Markdown)
- [Badness](/plugins/badness) (LaTeX/BibTeX)
- [Arity](/plugins/arity) (R)
- [Fatou](/plugins/fatou) (Julia)

## Process Plugins

- [Prettier](/plugins/prettier)
- [Roslyn](/plugins/roslyn) (C#/VB)
- [Swift](/plugins/swift) (SwiftFormat)

## kjanat's Plugins

Wasm plugins, unless noted:

- [SVG](https://github.com/kjanat/dprint-plugin-svg)
- [SVGO](https://github.com/kjanat/dprint-plugin-svgo) (SVG, process plugin)
- [shfmt](https://github.com/kjanat/dprint-plugin-shfmt) (shell scripts)
- [Shuck](https://github.com/kjanat/dprint-plugin-shuck) (shell scripts)
- [Tombi](https://github.com/kjanat/dprint-plugin-tombi) (TOML)
- [Zig](https://github.com/kjanat/dprint-plugin-zig)
- [tex-fmt](https://github.com/kjanat/dprint-plugin-tex-fmt) (TeX)
- [PowerShell](https://github.com/kjanat/dprint-plugin-pwsh)
- [sortpackagejson](https://github.com/kjanat/dprint-plugin-sortpackagejson) (sorts `package.json`)
- [JSON Schema sort](https://github.com/kjanat/dprint-plugin-json-schema-sort) (sorts JSON Schema files)

## Using Wasm Plugins in the Browser, Deno, or Node.js

See https://github.com/dprint/js-formatter
