#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Push the current branch only when the push is a fast-forward of the remote branch.
#
# House rule: a pushed merge request branch gets new commits and merge commits only;
# no amend, rebase or force-push (reviewers and Weave pin heads they already saw).
# This wrapper makes the rule mechanical: it refuses --force / --force-with-lease /
# "+refspec", fetches the remote branch, and pushes only if the remote head is an
# ancestor of HEAD. Git runs with LEAN_CTX_DISABLED=1; SKIP_PREFLIGHT passes through.
#
# Usage: scripts/dev/push-merge-only.sh [--check] [REMOTE [BRANCH]] [-- PUSH-OPTIONS...]
#   --check   only verify (exit 0 fast-forward or new branch, 1 not a fast-forward)
#   REMOTE    default origin; BRANCH default the current branch
#   e.g.      SKIP_PREFLIGHT=1 scripts/dev/push-merge-only.sh origin -- -o merge_request.create -o merge_request.draft

set -euo pipefail
export LEAN_CTX_DISABLED=1

check_only=0
positional=()
extra=()
while [ $# -gt 0 ]; do
  case "$1" in
    --check) check_only=1 ;;
    --) shift; extra=("$@"); break ;;
    -f|--force|--force-with-lease*|--force-if-includes|--mirror|--delete|-d)
      echo "push-merge-only: $1 is not allowed: merge the remote branch in instead" >&2; exit 2 ;;
    -*) echo "push-merge-only: unknown option $1 (push options go after --)" >&2; exit 2 ;;
    *) positional+=("$1") ;;
  esac
  shift
done
for arg in ${extra[@]+"${extra[@]}"}; do
  case "$arg" in
    -f|--force|--force-with-lease*|--force-if-includes|--mirror|--delete|-d|+*)
      echo "push-merge-only: $arg is not allowed: merge the remote branch in instead" >&2; exit 2 ;;
  esac
done

remote="${positional[0]:-origin}"
branch="${positional[1]:-$(git symbolic-ref --short HEAD)}"
case "$branch" in main|master|cla-signatures)
  echo "push-merge-only: refusing to push to $branch; open a merge request" >&2; exit 2 ;;
esac

if remote_head=$(git ls-remote --exit-code --heads "$remote" "refs/heads/$branch" | cut -f1) \
    && [ -n "$remote_head" ]; then
  if ! git cat-file -e "${remote_head}^{commit}" 2>/dev/null; then
    git fetch --quiet "$remote" "refs/heads/$branch"
  fi
  if ! git merge-base --is-ancestor "$remote_head" HEAD; then
    echo "push-merge-only: $remote/$branch ($remote_head) is not an ancestor of HEAD." >&2
    echo "  The branch was amended or rebased after it was pushed. Restore the pushed" >&2
    echo "  history and merge instead: git merge $remote_head" >&2
    exit 1
  fi
  echo "push-merge-only: fast-forward of $remote/$branch ${remote_head:0:10} -> $(git rev-parse --short=10 HEAD)"
else
  echo "push-merge-only: $remote/$branch does not exist yet (new branch)"
fi

[ "$check_only" = 1 ] && exit 0
exec git push ${extra[@]+"${extra[@]}"} "$remote" "HEAD:refs/heads/$branch"
