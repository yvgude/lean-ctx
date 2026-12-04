#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Mechanical checks for rules agents were corrected on more than once (AGENTS.md
# "Rules that are checks"). Python and git only, no compile, a few seconds.
#
#   1. Edit-tool compression markers in lines the change adds (the CI twin of the
#      .githooks/pre-commit data-loss guard, whose detector-file exemptions it reads).
#   2. Private Rust helpers used only under a platform/test cfg they do not carry
#      (Windows -D dead-code, 3.12.12): scripts/check-cfg-gated-helpers.py.
#
# Usage: scripts/check-agent-rules.sh [BASE]
# BASE defaults to $CI_MERGE_REQUEST_DIFF_BASE_SHA, else the merge base with origin/main.

set -euo pipefail
export LEAN_CTX_DISABLED=1
cd "$(git rev-parse --show-toplevel)"

base="${1:-${CI_MERGE_REQUEST_DIFF_BASE_SHA:-}}"
if [ -z "$base" ]; then
  base=$(git merge-base HEAD origin/main 2>/dev/null || git merge-base HEAD main)
fi
status=0

# 1. Markers. Spelled in two parts so this file never contains them.
omitted='[lean-ctx: '"omitted"
footer='--- lean-'"ctx:"
exempt=$(sed -n '/^MARKER_DETECTOR_FILES=(/,/^)/{/^ *[^ )(]/p;}' .githooks/pre-commit 2>/dev/null \
  | sed 's/^ *//' | grep -v '^MARKER_DETECTOR_FILES' || true)
marker_hits=""
while IFS= read -r file; do
  [ -n "$file" ] || continue
  case "$file" in .githooks/*|*tests/*|scripts/check-agent-rules.sh) continue ;; esac
  if [ -n "$exempt" ] && printf '%s\n' "$exempt" | grep -qxF -- "$file"; then continue; fi
  added=$(git diff --no-color --no-ext-diff --no-textconv -U0 "$base" -- "$file" | sed -n -e '/^+++ /d' -e 's/^+//p')
  if grep -qF -- "$omitted" <<<"$added" || grep -qF -- "$footer" <<<"$added"; then
    marker_hits="$marker_hits  $file"$'\n'
  fi
done < <(git diff --name-only --diff-filter=AMR "$base")
if [ -n "$marker_hits" ]; then
  echo "check-agent-rules: lean-ctx compression markers in added lines (an edit tool wrote a" >&2
  echo "compressed read back to disk). Restore: LEAN_CTX_DISABLED=1 git restore --source=<base> -- <file>" >&2
  printf '%s' "$marker_hits" >&2
  status=1
fi

# 2. cfg-gated helpers in the changed Rust files.
python3 -I scripts/check-cfg-gated-helpers.py --base "$base" || status=1

exit "$status"
