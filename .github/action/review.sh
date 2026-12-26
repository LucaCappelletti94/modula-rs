#!/usr/bin/env bash
# Posts report findings together in one pull request review.
# MODE review renders and posts, prepare leaves the report for a later job, and post renders
# that report on the pull request its run built. DRY_RUN renders without posting.
# No `set -e`, a failed api call records its own outcome instead of aborting the run.
set -uo pipefail

repo="$GITHUB_REPOSITORY"
pr="${PR_NUMBER:-}"
mkdir -p "$PAYLOAD"
work="$(mktemp -d)"
comments="$work/comments.ndjson"
report="$work/report.json"

finish() {
  echo "$1" > "$STATUS"
  exit "${2:-0}"
}

reject() {
  echo "modula: $1, nothing is posted"
  finish rejected 1
}

stale() {
  echo "modula: $1, nothing is posted"
  finish skipped-stale
}

uri() { jq -rn --arg s "$1" '$s | @uri'; }

# Whether file $1 holds at most $2 bytes.
within() { [ "$(wc -c < "$1" | tr -d ' ')" -le "$2" ]; }

# Matches the HTTP status `$2` in the gh error output `$1`.
http_status() { grep -qE "HTTP $2|\"status\": \"$2\"" <<< "$1"; }

# Every review body ends with it, so the action knows its own reviews whatever token posted them.
marker='<!-- modula -->'

# Dismisses this action's earlier reviews that still request changes on the pull request.
dismiss() {
  local ids id err
  ids="$(gh api "repos/$repo/pulls/$pr/reviews" --paginate --jq '.[]' 2>/dev/null \
    | jq -r --arg marker "$marker" --arg keep "${1:-}" \
      'select(.state == "CHANGES_REQUESTED" and (.body | contains($marker))
        and (.id | tostring) != $keep) | .id')"
  for id in $ids; do
    if ! err="$(gh api -X PUT "repos/$repo/pulls/$pr/reviews/$id/dismissals" -f event=DISMISS \
      -f "message=Dismissed by modula in $GITHUB_SERVER_URL/$repo/actions/runs/${GITHUB_RUN_ID:-}" 2>&1)"; then
      printf 'modula: review %s stays, its dismissal failed\n%s\n' "$id" "$err"
    fi
  done
}

# Every review thread with its id, state, comments and the review its first comment opened.
threads_query='query($owner: String!, $name: String!, $number: Int!, $endCursor: String) {
  repository(owner: $owner, name: $name) { pullRequest(number: $number) {
    reviewThreads(first: 100, after: $endCursor) {
      pageInfo { hasNextPage endCursor }
      nodes { id isResolved comments(first: 100) { nodes { id pullRequestReview { databaseId body } } } }
    } } } }'
resolve_mutation='mutation($id: ID!) { resolveReviewThread(input: {threadId: $id}) { thread { isResolved } } }'
hide_mutation='mutation($id: ID!) { minimizeComment(input: {subjectId: $id, classifier: OUTDATED}) { minimizedComment { isMinimized } } }'

# Hides every comment of the thread `$1` holds as outdated.
hide_thread() {
  local comment err
  for comment in $(jq -r '.comments.nodes[].id' <<< "$1"); do
    if ! err="$(gh api graphql -f query="$hide_mutation" -f id="$comment" 2>&1)"; then
      printf 'modula: comment %s stays visible, hiding it failed\n%s\n' "$comment" "$err"
    fi
  done
}

# Closes the open threads of this action's earlier reviews, keeping those of review $1. A thread
# resolves when the token may resolve it, which needs contents: write, and is hidden otherwise.
close_threads() {
  local threads row thread err hiding=false
  if ! threads="$(gh api graphql --paginate -f query="$threads_query" -f owner="${repo%%/*}" \
    -f name="${repo#*/}" -F number="$pr" --jq '.data.repository.pullRequest.reviewThreads.nodes[]' \
    2> "$work/threads.err")"; then
    printf 'modula: the review threads stay open, they cannot be read\n%s\n' "$(cat "$work/threads.err")"
    return
  fi
  while IFS= read -r row; do
    [ -n "$row" ] || continue
    thread="$(jq -r .id <<< "$row")"
    if [ "$hiding" = false ]; then
      if err="$(gh api graphql -f query="$resolve_mutation" -f id="$thread" 2>&1)"; then
        continue
      fi
      if ! grep -q 'Resource not accessible' <<< "$err"; then
        printf 'modula: thread %s stays open, resolving it failed\n%s\n' "$thread" "$err"
        continue
      fi
      echo "modula: the token may not resolve threads, their comments are hidden as outdated"
      hiding=true
    fi
    hide_thread "$row"
  done < <(jq -c --arg marker "$marker" --arg keep "${1:-}" \
    'select(.isResolved | not)
      | (.comments.nodes[0].pullRequestReview // {}) as $review
      | select(($review.body // "" | contains($marker)) and ($review.databaseId | tostring) != $keep)' \
    <<< "$threads")
}

# The jq definitions every rendering shares, reading $server, $repo, $sha, $reviewed,
# The jq definitions every rendering shares, reading $server, $repo, $sha, $reviewed,
# $review_url and $version.
defs='
def link: "\($server)/\($repo)/blob/\($sha)/\(.path | split("/") | map(@uri) | join("/"))#L\(.line)";
def footer: "[👎 Report a wrong finding](https://github.com/LucaCappelletti94/modula-rs/issues/new?title=\("Wrong finding on \($reviewed)" | @uri)&body=\("Review: \($review_url)\nVersion: \($version)" | @uri))";
def plural($n; $one; $many): "\($n) \(if $n == 1 then $one else $many end)";
'

# The head lines of each file that accept a comment.
commentable_program='
reduce .[] as $file ({};
  .[$file.filename] = (
    reduce (($file.patch // "") | split("\n")[]) as $line ({right: null, lines: []};
      if $line | startswith("@@ ") then
        .right = ($line | capture("^@@ -[0-9,]+ \\+(?<right>[0-9]+)").right | tonumber)
      elif .right == null then .
      elif ($line | startswith("+")) or ($line | startswith(" ")) then
        .lines += [.right] | .right += 1
      else . end)
    | .lines))'

# Keeps the report fields the review renders. A prepared report comes from a run anyone can
# trigger, so each message has to be the sentence its rule produces, with names in code spans.
canonical_program='
def need(c): if c then . else error("malformed") end;
def path: type == "string" and length > 0 and (test("[`\\x00-\\x1f\\x7f]") | not);
def code: "`[^`\\x00-\\x1f\\x7f]+`";
def sentence: {
  "new-cycle": "\(code) uses \(code), which makes \(code) depend on \(code) and closes a module cycle through \(code)( → \(code))+",
  "over-exposed": "\(code) is \(code) but its users only need it (private|\(code))"
}[.];
def side:
  need(type == "object" and (.score == null or (.score | type == "number" and . >= 0 and . <= 1))
    and (.leaks | type == "number" and . >= 0 and . == floor))
  | {score, leaks};
def finding:
  need(type == "object" and (.rule | type == "string" and sentence != null)
    and (.level as $level | any(("deny", "warn"); . == $level)) and (.message | type == "string"))
  | need((.rule | sentence) as $sentence | .message | test("\\A\($sentence)\\z"))
  | need(.location == null or (.location | type == "object" and (.file | path)
    and (.start.line | type == "number" and . >= 1 and . <= 2147483647 and . == floor)))
  | need(.replacement == null or (.replacement | type == "string"
    and (test("[\\x00-\\x08\\x0a-\\x1f\\x7f]") | not)))
  | {rule, level, message, path: .location.file, line: .location.start.line, replacement};
.[0]
| need(type == "object" and (.findings | type == "array"))
| {base: (.base | side), head: (.head | side), findings: [.findings[] | finding]}'

# Validates the report in $1 into "$report".
canonical() { jq -c -s "$canonical_program" "$1" > "$report" 2>/dev/null; }

# Renders the comment of every located finding.
comments_program="$defs"'
def suggestion: ([scan("`+") | length] | max // 0) as $run
  | ("`" * ([3, $run + 1] | max)) as $fence
  | "\n\n\($fence)suggestion\n\(.)\n\($fence)";
.findings | to_entries[] | .key as $id | .value | select(.path != null)
| {id: $id, path, line, side: "RIGHT",
   body: "\(.message).\(.replacement // null | if . == null then "" else suggestion end)\n\n\(footer)"}'

# Renders the review body, given the ids of the findings the comments hold.
review_body() {
  jq -r "${render[@]}" --argjson held "$1" --arg marker "$marker" \
    --arg run "$GITHUB_SERVER_URL/$repo/actions/runs/${GITHUB_RUN_ID:-}" \
    "$defs"'
def rounded: . * 1000 | round / 1000;
def count($rule): [.findings[] | select(.rule == $rule)] | length;
(count("new-cycle")) as $cycles
| (count("over-exposed")) as $exposed
| [.findings | to_entries[] | select(.key as $id | $held | index($id) | not) | .value
   | if .path == null then "- \(.message)."
     else "- [`\(.path):\(.line)`](\(link)) \(.message)." end] as $unplaced
| "modula found "
  + ([ (if $cycles > 0 then plural($cycles; "new module cycle"; "new module cycles") else empty end),
       (if $exposed > 0 then plural($exposed; "item more visible than its users need";
         "items more visible than their users need") else empty end) ] | join(" and "))
  + "."
  + (if .base.score != null and .head.score != null
      and (.base.score | rounded) != (.head.score | rounded)
     then " The score goes from \(.base.score | rounded) to \(.head.score | rounded)." else "" end)
  + (if .base.leaks != .head.leaks
     then " References into internals go from \(.base.leaks) to \(.head.leaks)." else "" end)
  + (if ($unplaced | length) > 0
     then "\n\nThese are not on a line of this pull request diff.\n\n" + ($unplaced | join("\n"))
     else "" end)
  + "\n\n\(footer) [Run](\($run))\n\n\($marker)"' "$report"
}

# Renders every comment and the review body into the job summary, posting nothing.
render_dry_run() {
  {
    printf '\n### modula review, dry run\n\n'
    jq -r '"#### `\(.path):\(.line)`\n\n\(.body)\n"' "$comments"
    printf '#### Review body\n\n'
    review_body "$held"
  } | tee -a "$GITHUB_STEP_SUMMARY"
  finish dry-run
}

# The pull request the payload names, accepted only when run $RUN_ID built it at the payload's
# head. Everything but the run id comes from the API.
bind_to_run() {
  local run run_event run_head run_repo run_owner run_branch open built
  [[ "${RUN_ID:-}" =~ ^[0-9]+$ ]] || reject "the triggering run has no id"
  if ! run="$(gh api "repos/$repo/actions/runs/$RUN_ID" 2>&1)"; then
    echo "modula: cannot read run $RUN_ID, the review is not posted"
    printf '%s\n' "$run"
    finish failed 1
  fi
  run_event="$(jq -r '.event // empty' <<< "$run")"
  run_head="$(jq -r '.head_sha // empty' <<< "$run")"
  run_repo="$(jq -r '.head_repository.full_name // empty' <<< "$run")"
  run_owner="$(jq -r '.head_repository.owner.login // empty' <<< "$run")"
  run_branch="$(jq -r '.head_branch // empty' <<< "$run")"
  [ "$run_event" = pull_request ] || reject "the triggering run did not come from a pull request"
  [[ "$run_head" =~ ^[0-9a-f]{40}$ ]] && [ -n "$run_repo" ] && [ -n "$run_owner" ] \
    && [ -n "$run_branch" ] || reject "the triggering run names no head"
  if ! open="$(gh api "repos/$repo/pulls?state=open&head=$(uri "$run_owner:$run_branch")&per_page=100" \
    --paginate --jq '.[]' 2>&1)"; then
    echo "modula: cannot list the open pull requests, the review is not posted"
    printf '%s\n' "$open"
    finish failed 1
  fi
  built="$(jq -r --arg sha "$run_head" --arg full "$run_repo" \
    'select(.head.sha == $sha and .head.repo.full_name == $full) | .number' <<< "$open" 2>/dev/null)"
  [ -n "$built" ] || stale "no open pull request has the head run $RUN_ID built"
  grep -qx -- "$pr" <<< "$built" || reject "run $RUN_ID did not build pull request $pr"
  [ "$head_sha" = "$run_head" ] || reject "the prepared head is not the head run $RUN_ID built"
}

case "$MODE" in
  prepare)
    version="${VERSION:-}"
    if [ "$DRY_RUN" != true ]; then
      [[ "$pr" =~ ^[1-9][0-9]*$ ]] || { echo "modula: prepare needs pr-number"; finish failed 1; }
      head_sha="${SCANNED_HEAD:-}"
      if [ -z "$head_sha" ] && ! head_sha="$(gh api "repos/$repo/pulls/$pr" --jq .head.sha 2>&1)"; then
        echo "modula: cannot read pull request $pr"
        printf '%s\n' "$head_sha"
        finish failed 1
      fi
      cp "$REPORT" "$PAYLOAD/report.json"
      jq -n --arg pr "$pr" --arg head "$head_sha" --arg version "$version" \
        '{pr: $pr, head_sha: $head, version: $version}' > "$PAYLOAD/meta.json"
      echo "modula: the report is prepared in $PAYLOAD for a later job"
      finish prepared
    fi
    canonical "$REPORT" || reject "the report is malformed"
    ;;
  post)
    for f in meta.json report.json; do
      if [ ! -f "$PAYLOAD/$f" ]; then
        echo "modula: the prepared review in $PAYLOAD lacks $f"
        finish failed 1
      fi
    done
    within "$PAYLOAD/meta.json" 4096 && within "$PAYLOAD/report.json" 16777216 \
      || reject "the prepared review is too large"
    jq -e -s '.[0] | type == "object" and (.pr | type == "string" and test("^[1-9][0-9]{0,9}$"))
      and (.head_sha | type == "string" and test("^[0-9a-f]{40}$"))
      and ((.version // "") | type == "string" and test("^([0-9A-Za-z][0-9A-Za-z.+-]{0,39})?$"))' \
      "$PAYLOAD/meta.json" > /dev/null 2>&1 || reject "the prepared metadata is malformed"
    claimed="$(jq -r '.pr' "$PAYLOAD/meta.json")"
    [ -z "$pr" ] || [ "$pr" = "$claimed" ] || reject "the job names pull request $pr, the payload $claimed"
    pr="$claimed"
    head_sha="$(jq -r '.head_sha' "$PAYLOAD/meta.json")"
    version="$(jq -r '.version // ""' "$PAYLOAD/meta.json")"
    if [ "${EVENT_NAME:-}" = workflow_run ]; then
      bind_to_run
    else
      # No run vouches for the payload here, so the job names the pull request itself.
      [ -n "${PR_NUMBER:-}" ] || reject "outside workflow_run the job names the pull request"
      if ! current="$(gh api "repos/$repo/pulls/$pr" --jq .head.sha 2>&1)"; then
        echo "modula: cannot read pull request $pr, the review is not posted"
        printf '%s\n' "$current"
        finish failed 1
      fi
      [ "$current" = "$head_sha" ] || stale "pull request $pr moved on from the prepared head"
    fi
    canonical "$PAYLOAD/report.json" || reject "the prepared report is malformed"
    ;;
  *)
    version="${VERSION:-}"
    canonical "$REPORT" || reject "the report is malformed"
    ;;
esac

if [ "$(jq '.findings | length' "$report")" = 0 ]; then
  echo "modula: no finding, the review is not posted"
  if [ "$DRY_RUN" != true ] && [ -n "$pr" ]; then
    dismiss
    close_threads
  fi
  finish skipped-clean
fi

lines='{}'
if [ "$MODE" != post ]; then
  head_sha="${SCANNED_HEAD:-${GITHUB_SHA:-HEAD}}"
fi
if [ "$DRY_RUN" != true ]; then
  if [ "$MODE" != post ]; then
    if ! current="$(gh api "repos/$repo/pulls/$pr" --jq .head.sha 2>&1)"; then
      echo "modula: cannot read pull request $pr, the review is not posted"
      printf '%s\n' "$current"
      finish failed 1
    fi
    [ "$current" = "$head_sha" ] || stale "pull request $pr moved on from the analyzed head"
  fi
  if ! lines="$(gh api "repos/$repo/pulls/$pr/files" --paginate --jq '.[] | {filename, patch}' \
    | jq -s -c "$commentable_program")"; then
    echo "modula: cannot read the files of pull request $pr, the review is not posted"
    finish failed 1
  fi
fi
# Without a pull request, a dry run on a push, the footer names the run.
if [ -n "$pr" ]; then
  reviewed="$repo#$pr"
  review_url="$GITHUB_SERVER_URL/$repo/pull/$pr"
else
  reviewed="$repo"
  review_url="$GITHUB_SERVER_URL/$repo/actions/runs/${GITHUB_RUN_ID:-}"
fi
render=(--arg server "$GITHUB_SERVER_URL" --arg repo "$repo" --arg sha "$head_sha"
  --arg reviewed "$reviewed" --arg review_url "$review_url" --arg version "$version")

# GitHub rejects a whole review holding a comment off the diff, a dry run shows them all.
jq -c "${render[@]}" "$comments_program" "$report" \
  | jq -c --argjson lines "$lines" --arg dry "$DRY_RUN" \
    'select($dry == "true" or (.line as $line | ($lines[.path] // []) | any(.[]; . == $line)))' \
    > "$comments"
held="$(jq -s -c 'map(.id)' "$comments")"

if [ "$DRY_RUN" = true ]; then
  render_dry_run
fi

if jq -e 'any(.findings[]; .level == "deny")' "$report" > /dev/null; then
  event=REQUEST_CHANGES
  expected=CHANGES_REQUESTED
else
  event=COMMENT
  expected=COMMENTED
fi

post_review() {
  response="$(jq -n -c --arg commit "$head_sha" --arg body "$1" --argjson comments "$2" \
    --arg event "$event" '{commit_id: $commit, event: $event, body: $body, comments: $comments}' \
    | gh api -X POST "repos/$repo/pulls/$pr/reviews" --input - 2>&1)"
}

# Keep the previous change request until the replacement lands.
body="$(review_body "$held")"
post_review "$body" "$(jq -s -c 'map({path, line, side, body})' "$comments")"
code=$?
anchors=true
if [ "$code" != 0 ] && http_status "$response" 422; then
  echo "modula: GitHub rejected a comment, the review is posted with every finding in its body"
  printf '%s\n' "$response"
  body="$(review_body '[]')"
  post_review "$body" '[]'
  code=$?
  anchors=false
fi
printf '\n### modula review\n\n%s\n' "$body" >> "$GITHUB_STEP_SUMMARY"

if [ "$code" != 0 ]; then
  if http_status "$response" 403; then
    echo "modula: the token is read-only for this pull request, the review is not posted"
    echo "modula: the annotations and the job summary carry the findings"
    finish skipped-readonly
  fi
  echo "modula: posting the review failed"
  printf '%s\n' "$response"
  finish failed 1
fi
if [ "$(jq -r .state <<< "$response" 2>/dev/null)" != "$expected" ]; then
  echo "modula: the review response is unexpected"
  printf '%s\n' "$response"
  finish failed 1
fi
review_id="$(jq -r .id <<< "$response")"
dismiss "$review_id"
# A review anchoring nothing leaves the earlier threads as the only pointers at its findings.
if [ "$anchors" = true ]; then
  close_threads "$review_id"
fi
echo "modula: posted the review on pull request $pr"
finish posted
