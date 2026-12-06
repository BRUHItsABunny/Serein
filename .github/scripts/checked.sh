#!/usr/bin/env bash
# Whether this exact code already passed a check: CI uploads a marker artifact named after
# the check and the git tree it passed on, and a later run on the same tree skips the check.
# Only markers from runs on this repository's own branches count, so a pull request from
# another fork cannot vouch for code. Any lookup failure counts as "not checked".
#
# Usage: checked.sh <check-label>
# Writes to $GITHUB_OUTPUT: name=<marker artifact name>, hit=true|false.
# Needs GH_TOKEN with actions: read. SEREIN_RECHECK=true forces a miss.
set -euo pipefail
label=$1
tree=$(git rev-parse 'HEAD^{tree}')
name="checked-$label-$tree"
hit=false
if [ "${SEREIN_RECHECK:-false}" != "true" ]; then
	count=$(gh api "repos/$GITHUB_REPOSITORY/actions/artifacts?name=$name&per_page=20" \
		--jq '[.artifacts[] | select(.expired | not)
			| select(.workflow_run.head_repository_id == .workflow_run.repository_id)] | length' \
		2>/dev/null || echo 0)
	if [ "${count:-0}" -gt 0 ] 2>/dev/null; then
		hit=true
	fi
fi
echo "Check $label on tree $tree: already passed=$hit"
{
	echo "name=$name"
	echo "hit=$hit"
} >> "$GITHUB_OUTPUT"
