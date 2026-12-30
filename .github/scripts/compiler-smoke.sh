#!/usr/bin/env bash
# Run with separately built binaries. Workspace tests unify Wasmtime features.
set -euo pipefail

bin="$(realpath "${1:?Directory containing kprint and kprint-compiler}")"
project="$(mktemp -d)"
trap 'rm -rf "${project}"' EXIT
export KPRINT_CACHE_DIR="${project}/cache" KPRINT_WASM_BACKGROUND_COMPILE=0

cp crates/test-plugin/test_plugin.wasm "${project}/test.wasm"
cp "${bin}/kprint" "${project}/kprint"
cd "${project}"
printf '%s\n' '{"plugins":["./test.wasm"]}' >kprint.json
printf 'hello_formatted' >test.txt

# A CLI-only installation can still interpret. Never look up a compiler on PATH.
export PATH="${bin}:${PATH}"
KPRINT_WASM_FORMAT_ENGINE=interpreter ./kprint check --incremental=false test.txt
export KPRINT_WASM_FORMAT_ENGINE=native
if ./kprint check --incremental=false test.txt >missing.log 2>&1; then
	echo "Native compilation unexpectedly succeeded without a sibling compiler" >&2
	exit 1
fi
grep -F 'Install the matching kprint-compiler' missing.log

cp "${bin}/kprint-compiler" .
./kprint check --incremental=false test.txt
# Verify native reuse with compilation disabled.
# The sentinel catches any attempt to launch the companion.
mv kprint-compiler compiler.saved
printf '%s\n' '#!/bin/sh' 'touch compiler-started' 'exit 1' >kprint-compiler
chmod +x kprint-compiler
unset KPRINT_WASM_FORMAT_ENGINE
KPRINT_MAX_PLUGIN_COMPILES=0 ./kprint check --incremental=false --log-level=debug test.txt >cached.log 2>&1
grep -F 'test-plugin (Native)' cached.log
test ! -e compiler-started
