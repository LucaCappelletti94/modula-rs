#!/usr/bin/env bash
# Resolves the commits the triggering event compares and fetches the history they need.
# Writes `base` and `head` to GITHUB_OUTPUT, both empty when there is nothing to compare.
set -euo pipefail

zero=0000000000000000000000000000000000000000
event="$(cat "$GITHUB_EVENT_PATH")"
field() { jq -r "$1 // empty" <<< "$event"; }

fetch() { git fetch -q --no-tags origin "$@"; }

# Fetches `$1` alone when it is missing, failing when the remote no longer has it.
fetch_commit() {
  git cat-file -e "$1^{commit}" 2>/dev/null || fetch --depth=1 "$1"
}

# Deepens a shallow clone from the given refspecs until `$1` and `$2` share an ancestor,
# then prints their merge base, or nothing when the full histories share none.
deepen_to_merge_base() {
  local one="$1" two="$2" depth=64
  shift 2
  while ! git merge-base "$one" "$two" 2>/dev/null; do
    if [ "$(git rev-parse --is-shallow-repository)" != true ]; then
      return 0
    fi
    if [ "$depth" -gt 4096 ]; then
      fetch --unshallow "$@"
    else
      fetch --deepen="$depth" "$@"
      depth=$((depth * 2))
    fi
  done
}

base=''
head=''
case "$GITHUB_EVENT_NAME" in
  merge_group)
    tip="$(field .merge_group.base_sha)"
    head="$(field .merge_group.head_sha)"
    fetch_commit "$tip"
    fetch_commit "$head"
    base="$(deepen_to_merge_base "$tip" "$head" "$tip" "$head")"
    ;;
  pull_request_target)
    echo "::error title=modula::pull_request_target runs with the base repository's credentials, run modula on pull_request and post with workflow_run"
    exit 1
    ;;
  pull_request)
    # The head is the commit review comments anchor their lines to, not the merge commit.
    tip="$(field .pull_request.base.sha)"
    head="$(field .pull_request.head.sha)"
    fetch_commit "$tip"
    fetch_commit "$head"
    base="$(deepen_to_merge_base "$tip" "$head" "$tip" "$head")"
    ;;
  push)
    before="$(field .before)"
    head="$(field .after)"
    # A deleted branch has no head.
    if [ "$head" = "$zero" ]; then
      head=''
    else
      fetch_commit "$head"
      # A new branch, or an old tip the remote dropped, starts from the default branch.
      other="$before"
      refspec="$before"
      if [ "$before" = "$zero" ] || ! fetch_commit "$before" 2>/dev/null; then
        default="$(field .repository.default_branch)"
        other="refs/remotes/origin/$default"
        refspec="+refs/heads/$default:$other"
        fetch --depth=1 "$refspec"
      fi
      # The merge base is the old tip after a fast forward and the fork point after a force push.
      base="$(deepen_to_merge_base "$other" "$head" "$refspec" "$head")"
    fi
    ;;
esac
if [ -z "$base" ]; then
  head=''
fi

{
  echo "base=$base"
  echo "head=$head"
} >> "$GITHUB_OUTPUT"
