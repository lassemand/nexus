#!/usr/bin/env bash
# The profile flow of the Job's entrypoint (PROFILE_MODE=static): lets Claude
# Code build one company's static profile from the web and the company's own
# reports, then uploads the facts to the analyst, which validates them against
# the profile schema. Sourced by entrypoint.sh, which also sources common.sh and
# workspace.sh.
#
# Environment (set by the analyst's launcher):
#   ANTHROPIC_API_KEY   the Claude API key
#   PREP_UPLOAD_URL     where to POST the facts (the analyst's /profiles)
#   PREP_UPLOAD_TOKEN   bearer token for that POST
#   PROFILE_MODE        static
#   PROFILE_INPUT       the JSON document described in verdict/prep/README.md
# Optional: PROFILE_MODEL (opus), PROFILE_MAX_TURNS (80), PROFILE_MAX_BUDGET_USD
# (10), MFN_BASE, FEED_PAGES, CLAUDE_BIN, CGROUP_DIR, PREP_TRANSCRIPT_MAX_BYTES.
#
# The agent works in $WORK/profile and reads input.json and reports/*.txt
# there. It writes facts.json ({"facts": [...]}), or abort.json ({"abort":
# "<reason>"}) when it cannot build the profile. Either may carry
# "data_requests": [{source, url?, access_needed, fields, why, example,
# without_it}], sources it could not reach; they are forwarded as they are, and
# the analyst, which alone holds a Linear key, files them. The Job has none. The analyst answers an upload
# that does not match the schema with 422 and every problem; the Job then runs
# the agent once more with the problems and uploads again. A second rejection
# fails the Job.

# One run of Claude Code in the profile directory. $1 is the prompt, $2 the
# number of this run (it names the stream file). Never fails the script: the
# caller reads the status from claude_status.
profile_run_claude() {
  local prompt="$1" n="$2"
  PROFILE_STREAM_PARTS+=("$WORK/claude-stream-$n.jsonl")
  set +e
  (cd "$WORK/profile" && "$CLAUDE_BIN" -p "$prompt" \
    --agent profiler \
    --model "$PROFILE_MODEL" \
    --output-format stream-json \
    --verbose \
    --max-turns "$PROFILE_MAX_TURNS" \
    --max-budget-usd "$PROFILE_MAX_BUDGET_USD" \
    --permission-mode dontAsk \
    --allowedTools Read Write Edit Glob Grep WebSearch WebFetch \
    --add-dir "$WORK" \
    --no-session-persistence \
    > "$WORK/claude-stream-$n.jsonl" 2>> "$WORK/claude-stderr.log")
  claude_status=$?
  set -e
}

# Merges the result lines of every Claude Code run into $WORK/claude-result.json
# (turns, cost and tokens add up) and the whole stream into $stream. The init
# line is the first run's.
profile_collect_streams() {
  : > "$stream"
  local part
  for part in "${PROFILE_STREAM_PARTS[@]}"; do
    [[ -f "$part" ]] && cat "$part" >> "$stream"
  done
  : > "$WORK/claude-results.jsonl"
  for part in "${PROFILE_STREAM_PARTS[@]}"; do
    [[ -f "$part" ]] || continue
    jq -cR 'fromjson? | select(type == "object" and .type == "result")' "$part" 2>/dev/null | tail -n1 >> "$WORK/claude-results.jsonl" || true
  done
  jq -s '
    if length == 0 then {} else
    {type: "result",
     total_cost_usd: (map(.total_cost_usd // 0) | add),
     num_turns: (map(.num_turns // 0) | add),
     usage: {input_tokens: (map(.usage.input_tokens // 0) | add),
             output_tokens: (map(.usage.output_tokens // 0) | add)}} end' \
    "$WORK/claude-results.jsonl" > "$WORK/claude-result.json"
  [[ -s "$WORK/claude-result.json" ]] || echo '{}' > "$WORK/claude-result.json"
  : > "$WORK/claude-init.json"
  stream_object '.type == "system" and .subtype == "init"' head > "$WORK/claude-init.json" || true
  [[ -s "$WORK/claude-init.json" ]] || echo '{}' > "$WORK/claude-init.json"
  log "Claude Code exited with $claude_status; $(jq -r '"cost \(.total_cost_usd // "?") USD, \(.num_turns // "?") turns"' "$WORK/claude-result.json")"
}

# The body of an upload: the facts, the Job's numbers and the transcript.
profile_write_body() {
  write_stats ""
  write_transcript
  jq -c --slurpfile stats "$WORK/stats.json" --slurpfile transcript "$WORK/transcript.json" \
    '{facts: .facts, stats: $stats[0]}
     + (if (.data_requests | type) == "array" and (.data_requests | length) > 0 then {data_requests: .data_requests} else {} end)
     + (if $transcript[0] then {transcript: $transcript[0]} else {} end)' \
    "$WORK/profile/facts.json" > "$WORK/profile-upload.json"
}

profile_main() {
  PROFILE_MODEL="${PROFILE_MODEL:-opus}"
  PROFILE_MAX_TURNS="${PROFILE_MAX_TURNS:-80}"
  PROFILE_MAX_BUDGET_USD="${PROFILE_MAX_BUDGET_USD:-10}"
  STATS_MODEL_DEFAULT="$PROFILE_MODEL"
  PROFILE_STREAM_PARTS=()
  claude_status=0

  [[ "$PROFILE_MODE" == static ]] || die "PROFILE_MODE must be static, not $PROFILE_MODE"
  : "${PREP_UPLOAD_URL:?PREP_UPLOAD_URL is required}"
  : "${PREP_UPLOAD_TOKEN:?PREP_UPLOAD_TOKEN is required}"
  : "${PROFILE_INPUT:?PROFILE_INPUT is required}"

  prepare_profile_workspace
  printf '%s' "$PROFILE_INPUT" | jq -e . > "$WORK/profile/input.json" || die "PROFILE_INPUT is not valid JSON"
  jq -e '.company.ticker and .company.exchange_mic' "$WORK/profile/input.json" >/dev/null || die "PROFILE_INPUT has no company"

  # The reports named in the input, exactly as MFN has them. Downloaded here,
  # not by the model: a page fetched through WebFetch is summarised.
  fetch_started="$(now)"
  local slug wanted remaining url page item id kind lang
  slug="$(jq -r '.company.mfn_slug // empty' "$WORK/profile/input.json")"
  wanted="$(jq -r '.reports[]?.news_id' "$WORK/profile/input.json" | sort -u)"
  if [[ -n "$slug" && -n "$wanted" ]]; then
    remaining="$wanted"
    url="$MFN_BASE/all/a/${slug}.json?limit=100"
    for _ in $(seq 1 "$FEED_PAGES"); do
      [[ -n "$remaining" && -n "$url" ]] || break
      page="$(fetch_feed_page "$url")" || die "cannot read the company feed $url"
      while IFS= read -r id; do
        item="$(jq -c --arg id "$id" '.items // [] | map(select(.news_id == $id)) | first // empty' <<<"$page")"
        [[ -n "$item" ]] || continue
        kind="$(jq -r --arg id "$id" '[.reports[] | select(.news_id == $id)][0].kind // "report"' "$WORK/profile/input.json")"
        lang="$(jq -r '.properties.lang // "xx"' <<<"$item")"
        item_text <<<"$item" > "$WORK/profile/reports/${kind}__${lang}__${id}.txt"
        remaining="$(grep -vxF "$id" <<<"$remaining" || true)"
      done <<<"$remaining"
      url="$(jq -r '.next_url // empty' <<<"$page")"
    done
    if [[ -n "$remaining" ]]; then
      log "reports not found in the feed: $(tr '\n' ' ' <<<"$remaining")"
    fi
  fi
  fetch_seconds="$(elapsed "$fetch_started" "$(now)")"

  log "starting Claude Code (profile $PROFILE_MODE, model $PROFILE_MODEL, max turns $PROFILE_MAX_TURNS, budget $PROFILE_MAX_BUDGET_USD USD)"
  stream="$WORK/claude-stream.jsonl"
  claude_started="$(now)"
  profile_run_claude "$(cat "$VERDICT_DIR/prep/PROFILE.md")" 1
  attempts=1

  claude_before=0
  while :; do
    claude_seconds="$(awk -v a="$claude_before" -v b="$(elapsed "$claude_started" "$(now)")" 'BEGIN { printf "%.3f", a + b }')"
    profile_collect_streams

    if [[ -f "$WORK/profile/abort.json" ]]; then
      jq -e '.abort | strings' "$WORK/profile/abort.json" >/dev/null || die "abort.json has no abort reason"
      log "the agent aborted: $(jq -r .abort "$WORK/profile/abort.json")"
      write_stats ""
      write_transcript
      jq -c --slurpfile stats "$WORK/stats.json" --slurpfile transcript "$WORK/transcript.json" \
        '{abort: .abort, stats: $stats[0]}
         + (if (.data_requests | type) == "array" and (.data_requests | length) > 0 then {data_requests: .data_requests} else {} end)
         + (if $transcript[0] then {transcript: $transcript[0]} else {} end)' \
        "$WORK/profile/abort.json" > "$WORK/abort-upload.json"
      upload "$WORK/abort-upload.json"
      return 0
    fi

    [[ "$claude_status" -eq 0 ]] || { tail -c 2000 "$WORK/claude-stderr.log" >&2; die "Claude Code failed"; }
    [[ -f "$WORK/profile/facts.json" ]] || die "the agent wrote no facts.json"
    jq -e '.facts | arrays | length > 0' "$WORK/profile/facts.json" >/dev/null || die "facts.json has no facts array"

    profile_write_body
    log "uploading $(jq '.facts | length' "$WORK/profile-upload.json") facts ($(wc -c < "$WORK/profile-upload.json") bytes)"
    post_json "$WORK/profile-upload.json"
    [[ "$upload_code" =~ ^2 ]] && break
    if [[ "$upload_code" != 422 || "$attempts" -ge 2 ]]; then
      die "the analyst did not accept the facts (HTTP $upload_code)"
    fi

    problems="$(jq -c '.problems // []' "$WORK/upload-response.txt" 2>/dev/null || echo '[]')"
    log "the facts were rejected; running the agent once more with the problems"
    rm -f "$WORK/profile/abort.json"
    claude_before="$claude_seconds"
    claude_started="$(now)"
    profile_run_claude "$(cat "$VERDICT_DIR/prep/PROFILE.md")

# Correction

The analyst's validator rejected facts.json. Fix every problem below, keep the
facts that were right, and write the corrected facts.json in the same place.
Each problem names its path in facts.json (facts[2].value[0].role is the role
of the first entry of the value of the third fact).

$problems" 2
    attempts=2
  done
  log "done"
}
