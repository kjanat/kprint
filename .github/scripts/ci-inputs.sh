#!/usr/bin/env bash
# Compare the tree under test to its exact base. A shallow multi-commit push
# can lack the previous tip. Missing history or an empty diff selects all.
set -euo pipefail

base="${BASE:-}"
if [[ "${base}" =~ ^[0-9a-f]{40}$ && ! "${base}" =~ ^0+$ ]]; then
	git cat-file -e "${base}^{tree}" 2>/dev/null || git fetch --no-tags --depth=1 --filter=blob:none origin "${base}" || base=''
else
	base=''
fi
if [[ -z "${base}" ]] || git diff --quiet --no-renames "${base}" HEAD --; then
	base=''
fi

# Git pathspecs see both sides of a rename. Only a successful comparison
# without matching changes permits a skip.
changed() {
	local name="$1"
	shift
	if [[ -n "${base}" ]] && git diff --quiet --no-renames "${base}" HEAD -- "$@"; then
		echo "${name}=false"
	else
		echo "${name}=true"
	fi
}

case "$1" in
	workspace)
		changed rust . ':!docs' ':!website' ':!deployment' ':!.github' ':!bin' ':!.zed' \
			':!*.md' ':!renovate.json' ':!deno.jsonc' ':!deno.lock' ':!mise.toml' \
			':!rustfmt.toml' ':!kprint.toml' ':!tombi.toml' ':!kprint.schema.json' \
			':!crates/kprint-development/trace_analyzer'
		changed embedded crates/kprint-development/trace_analyzer/{app.js,app.css}
		changed format '*.md' rustfmt.toml kprint.toml tombi.toml kprint.schema.json .github/bench .github/scripts/bench.ts \
			':!docs' ':!website' ':!deployment' ':!.github/ISSUE_TEMPLATE'
		changed platforms .github/scripts/ci-inputs.sh .github/build-matrix.json .github/scripts/build.sh .github/workflows/build.yml
		changed freebsd '.github/scripts/freebsd-*.sh'
		# Only an explicit wrapper edit opts a PR into the master-only ARM job.
		if [[ -n "${base}" ]]; then
			changed arm .github/scripts/zig-aarch64.sh
		else
			echo arm=false
		fi
		changed installers .github/scripts/ci-inputs.sh .github/build-matrix.json .github/workflows/ci.yml website/src/assets/install.{sh,ps1}
		;;
	tools)
		changed npm .github/scripts/ci-inputs.sh deployment/npm deno.jsonc deno.lock mise.toml .github/build-matrix.json .github/scripts/deno.jsonc \
			website/{,playground/}deno.json .github/workflows/ci.yml
		changed trace .github/scripts/ci-inputs.sh crates/kprint-development/trace_analyzer mise.toml .github/workflows/ci.yml
		;;
	*) exit 2 ;;
esac
