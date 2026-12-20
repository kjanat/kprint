#!/bin/sh
set -eu

# Read the release version from the Cargo workspace manifest.
version=$(awk '
  /^\[/ { workspace = ($0 ~ /^\[workspace\.package\][[:space:]]*$/) }
  workspace && /^[[:space:]]*version[[:space:]]*=/ {
    split($0, parts, "\"")
    print parts[2]
    exit
  }
' Cargo.toml)
if [ -z "$version" ]; then
	echo 'Missing workspace.package.version in Cargo.toml' >&2
	exit 1
fi
printf '%s\n' "$version"
