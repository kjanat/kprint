#!/bin/sh
set -eu

# Read the workspace version, or apply an override before a locked build.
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

if [ "$#" -eq 0 ]; then
	printf '%s\n' "$version"
	exit 0
fi
if [ "$1" = "$version" ]; then
	exit 0
fi
case $1 in
	'' | *[!0-9A-Za-z.+-]*)
		echo 'Invalid workspace version override' >&2
		exit 1
		;;
esac

manifest=$(mktemp)
trap 'rm -f "$manifest"' EXIT
awk -v version="$1" '
  /^\[/ { workspace = ($0 ~ /^\[workspace\.package\][[:space:]]*$/) }
  workspace && /^[[:space:]]*version[[:space:]]*=/ {
    sub(/"[^"]*"/, "\"" version "\"")
  }
  { print }
' Cargo.toml >"$manifest"
cat "$manifest" >Cargo.toml
cargo update --workspace
