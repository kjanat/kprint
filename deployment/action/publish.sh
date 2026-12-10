#!/usr/bin/env bash
set -euo pipefail

task="${1:?Expected install, fmt, or check}"
version="${2:?Expected MAJOR.MINOR.PATCH}"
case "${task}" in install | fmt | check) ;; *) exit 2 ;; esac
[[ "${version}" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]] || exit 2

prefix=refs/tags/action
exact="${prefix}/v${version}/${task}"
major="${prefix}/v${version%%.*}/${task}"
latest="${prefix}/${task}"
refs="$(git ls-remote --tags --refs origin "${prefix}/*")"
ref_sha() { awk -v ref="$1" '$2 == ref { print $1 }' <<<"${refs}"; }
if [[ -n "$(ref_sha "${exact}")" ]]; then
	printf 'Leaving existing tag unchanged: %s\n' "${exact}" >&2
	exit 0
fi

commit="$(bash deployment/action/snapshot.sh "${task}")"
push=(--atomic "--force-with-lease=${exact}:" origin "${commit}:${exact}")
versions="$(awk -v task="${task}" -F/ '$5 == task && $4 ~ /^v[0-9]+\.[0-9]+\.[0-9]+$/ { print substr($4, 2) }' <<<"${refs}")"
advances() { [[ "$(printf '%s\n' "${version}" "$1" | sort -V | tail -n 1)" == "${version}" ]]; }
if advances "$(awk -F. -v major="${version%%.*}" '$1 == major' <<<"${versions}" | sort -V | tail -n 1)"; then
	push+=("--force-with-lease=${major}:$(ref_sha "${major}")" "${commit}:${major}")
fi
if advances "$(sort -V <<<"${versions}" | tail -n 1)"; then
	push+=("--force-with-lease=${latest}:$(ref_sha "${latest}")" "${commit}:${latest}")
fi
git push "${push[@]}"
