#!/usr/bin/env bash
set -euo pipefail

task="${1:?Expected install, fmt, or check}"
case "${task}" in install | fmt | check) ;; *) exit 2 ;; esac

entry() {
	printf '100644 blob %s\t%s\n' "$(git rev-parse "HEAD:$1")" "$2"
}

tree="$(
	{
		entry deployment/action/"${task}".yml action.yml
		entry deployment/action/action.mjs "${task}".mjs
		entry deployment/action/README.md README.md
		entry LICENSE LICENSE
	} | git mktree
)"
# Keep the action-only snapshot a direct child of its source commit.
stamp="$(git show -s --format=%cI HEAD)"
GIT_AUTHOR_DATE="${stamp}" GIT_COMMITTER_DATE="${stamp}" \
	git -c user.name='github-actions[bot]' -c user.email='41898282+github-actions[bot]@users.noreply.github.com' \
	commit-tree "${tree}" -p HEAD -m "Package kprint ${task} action"
