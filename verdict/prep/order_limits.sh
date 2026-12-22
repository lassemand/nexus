#!/usr/bin/env bash
# The order-limit flow of the Job's entrypoint (NEX-350): lets Claude Code study
# one company's past order announcements and propose its order limits, or say
# that it should have none, then uploads the answer to the analyst, which runs
# its fixed checks. Sourced by entrypoint.sh after common.sh, workspace.sh and
# profile.sh (for profile_run_claude's stream handling).
#
# Environment (set by the analyst's launcher):
#   CLAUDE_CODE_OAUTH_TOKEN  the analyst's Claude subscription token, checked
#                       by entrypoint.sh before this flow starts
#   PREP_UPLOAD_URL     where to POST the answer (the analyst's /order-limits)
#   PREP_UPLOAD_TOKEN   bearer token for that POST
#   ORDER_LIMITS_INPUT  the JSON document described in verdict/prep/README.md
# Optional: ORDER_LIMITS_MODEL (opus), ORDER_LIMITS_MAX_TURNS (60),
# ORDER_LIMITS_MAX_BUDGET_USD (5), MFN_BASE, FEED_PAGES, CLAUDE_BIN, CGROUP_DIR,
# PREP_TRANSCRIPT_MAX_BYTES.
#
# The agent works in $WORK/orders and reads input.json and reports/*.txt there.
# It writes limits.json ({"limits": {...}}), no_limits.json ({"no_limits":
# "<reason>"}) or abort.json ({"abort": "<reason>"}). The analyst answers limits
# that fail a check with 422 and the failed checks; the Job then runs the agent
# again with them, at most until the analyst's third failed upload ends the run
# as rejected. A 400 (a field the format does not know) also gets one more run.
# ORDER_LIMITS_MAX_BUDGET_USD and ORDER_LIMITS_MAX_TURNS bound the whole Job:
# each correction run gets what the earlier runs left (from their results), and
# with less than 0.05 USD or one turn left the Job fails instead.

# One run of Claude Code in the order directory. $1 is the prompt, $2 the
# number of this run, $3 its budget in USD and $4 its turns. Never fails the
# script.
order_run_claude() {
  local prompt="$1" n="$2" budget="$3" turns="$4"
  PROFILE_STREAM_PARTS+=("$WORK/claude-stream-$n.jsonl")
  set +e
  (cd "$WORK/orders" && "$CLAUDE_BIN" -p "$prompt" \
    --agent order-limits \
    --model "$ORDER_LIMITS_MODEL" \
    --output-format stream-json \
    --verbose \
    --max-turns "$turns" \
    --max-budget-usd "$budget" \
    --permission-mode dontAsk \
    --allowedTools 'Read,Write,Edit,Glob,Grep,WebSearch,WebFetch' \
    --add-dir "$WORK" \
    --no-session-persistence \
    > "$WORK/claude-stream-$n.jsonl" 2>> "$WORK/claude-stderr.log")
  claude_status=$?
  set -e
}

# The body of an upload: the agent's file, the Job's numbers and the transcript.
order_write_body() {
  local answer="$1"
  write_stats ""
  write_transcript
  jq -c --slurpfile stats "$WORK/stats.json" --slurpfile transcript "$WORK/transcript.json" \
    '(if has("limits") then {limits: .limits}
      elif has("no_limits") then {no_limits: .no_limits}
      else {abort: .abort} end)
     + {stats: $stats[0]}
     + (if $transcript[0] then {transcript: $transcript[0]} else {} end)' \
    "$answer" > "$WORK/order-upload.json"
}

order_limits_main() {
  ORDER_LIMITS_MODEL="${ORDER_LIMITS_MODEL:-opus}"
  ORDER_LIMITS_MAX_TURNS="${ORDER_LIMITS_MAX_TURNS:-60}"
  ORDER_LIMITS_MAX_BUDGET_USD="${ORDER_LIMITS_MAX_BUDGET_USD:-5}"
  STATS_MODEL_DEFAULT="$ORDER_LIMITS_MODEL"
  PROFILE_STREAM_PARTS=()
  claude_status=0
  local prompt_file="$VERDICT_DIR/prep/ORDER_LIMITS.md"
  : "${PREP_UPLOAD_URL:?PREP_UPLOAD_URL is required}"
  : "${PREP_UPLOAD_TOKEN:?PREP_UPLOAD_TOKEN is required}"

  prepare_order_workspace
  printf '%s' "$ORDER_LIMITS_INPUT" | jq -e . > "$WORK/orders/input.json" || die "ORDER_LIMITS_INPUT is not valid JSON"
  jq -e '.mode == "order_limits" and .company.ticker and .company.exchange_mic' "$WORK/orders/input.json" >/dev/null \
    || die "ORDER_LIMITS_INPUT has no company"

  # The newest reports, exactly as MFN has them, downloaded here and not by
  # the model: a page fetched through WebFetch is summarised.
  fetch_started="$(now)"
  local slug wanted remaining url page item id kind lang
  slug="$(jq -r '.company.mfn_slug // empty' "$WORK/orders/input.json")"
  wanted="$(jq -r '.reports[]?.news_id' "$WORK/orders/input.json" | sort -u)"
  if [[ -n "$slug" && -n "$wanted" ]]; then
    remaining="$wanted"
    url="$MFN_BASE/all/a/${slug}.json?limit=100"
    for _ in $(seq 1 "$FEED_PAGES"); do
      [[ -n "$remaining" && -n "$url" ]] || break
      page="$(fetch_feed_page "$url")" || die "cannot read the company feed $url"
      while IFS= read -r id; do
        item="$(jq -c --arg id "$id" '.items // [] | map(select(.news_id == $id)) | first // empty' <<<"$page")"
        [[ -n "$item" ]] || continue
        kind="$(jq -r --arg id "$id" '[.reports[] | select(.news_id == $id)][0].kind // "report"' "$WORK/orders/input.json")"
        lang="$(jq -r '.properties.lang // "xx"' <<<"$item")"
        item_text <<<"$item" > "$WORK/orders/reports/${kind}__${lang}__${id}.txt"
        remaining="$(grep -vxF "$id" <<<"$remaining" || true)"
      done <<<"$remaining"
      url="$(jq -r '.next_url // empty' <<<"$page")"
    done
    if [[ -n "$remaining" ]]; then
      log "reports not found in the feed: $(tr '\n' ' ' <<<"$remaining")"
    fi
  fi
  fetch_seconds="$(elapsed "$fetch_started" "$(now)")"

  log "starting Claude Code (order limits, model $ORDER_LIMITS_MODEL, max turns $ORDER_LIMITS_MAX_TURNS, budget $ORDER_LIMITS_MAX_BUDGET_USD USD)"
  stream="$WORK/claude-stream.jsonl"
  claude_started="$(now)"
  order_run_claude "$(cat "$prompt_file")" 1 "$ORDER_LIMITS_MAX_BUDGET_USD" "$ORDER_LIMITS_MAX_TURNS"
  local runs=1 claude_before=0 answer feedback status budget_left turns_left
  while :; do
    claude_seconds="$(awk -v a="$claude_before" -v b="$(elapsed "$claude_started" "$(now)")" 'BEGIN { printf "%.3f", a + b }')"
    profile_collect_streams

    if [[ -f "$WORK/orders/abort.json" ]]; then
      jq -e '.abort | strings' "$WORK/orders/abort.json" >/dev/null || die "abort.json has no abort reason"
      log "the agent aborted: $(jq -r .abort "$WORK/orders/abort.json")"
      order_write_body "$WORK/orders/abort.json"
      upload "$WORK/order-upload.json"
      return 0
    fi
    [[ "$(claude_failure_reason "$claude_status")" != rate_limited ]] || upload_rate_limited
    [[ "$claude_status" -eq 0 ]] || { tail -c 2000 "$WORK/claude-stderr.log" >&2; die "Claude Code failed"; }

    if [[ -f "$WORK/orders/no_limits.json" ]]; then
      answer="$WORK/orders/no_limits.json"
      jq -e '.no_limits | strings | length > 0' "$answer" >/dev/null || die "no_limits.json has no reason"
    elif [[ -f "$WORK/orders/limits.json" ]]; then
      answer="$WORK/orders/limits.json"
      jq -e '.limits | objects' "$answer" >/dev/null || die "limits.json has no limits object"
    else
      die "the agent wrote neither limits.json nor no_limits.json"
    fi

    order_write_body "$answer"
    log "uploading $(basename "$answer") ($(wc -c < "$WORK/order-upload.json") bytes)"
    post_json "$WORK/order-upload.json"
    [[ "$upload_code" =~ ^2 ]] && break
    status="$(jq -r '.status // empty' "$WORK/upload-response.txt" 2>/dev/null || true)"
    if [[ "$upload_code" == 422 && "$status" == rejected ]]; then
      log "the limits failed their checks on the last upload: the run is rejected"
      break
    fi
    if [[ "$runs" -ge 4 ]] || [[ "$upload_code" != 422 && "$upload_code" != 400 ]]; then
      die "the analyst did not accept the answer (HTTP $upload_code)"
    fi

    if [[ "$upload_code" == 422 ]]; then
      feedback="The analyst ran its checks on limits.json and these failed (check, expected, actual):

$(jq -c '.failed // []' "$WORK/upload-response.txt")

You have $(jq -r '.uploads_left // "?"' "$WORK/upload-response.txt") upload(s) left; the last failed one ends the run as rejected."
    else
      feedback="The analyst could not read the upload: $(jq -c '{error, fields}' "$WORK/upload-response.txt" 2>/dev/null || head -c 400 "$WORK/upload-response.txt")"
    fi
    budget_left="$(jq -r --arg max "$ORDER_LIMITS_MAX_BUDGET_USD" '($max | tonumber) - (.total_cost_usd // 0) | . * 100 | floor / 100' "$WORK/claude-result.json")"
    turns_left="$(jq -r --arg max "$ORDER_LIMITS_MAX_TURNS" '($max | tonumber) - (.num_turns // 0)' "$WORK/claude-result.json")"
    if awk -v b="$budget_left" 'BEGIN { exit !(b < 0.05) }' || [[ "$turns_left" -lt 1 ]]; then
      die "the answer was not accepted and the Job's budget is used up ($budget_left USD, $turns_left turns left)"
    fi
    log "the answer was not accepted; running the agent again ($budget_left USD, $turns_left turns left)"
    rm -f "$WORK/orders/abort.json"
    claude_before="$claude_seconds"
    claude_started="$(now)"
    runs=$((runs + 1))
    order_run_claude "$(cat "$prompt_file")

# Correction

$feedback

Read the failures as evidence, not as targets: if the limits only pass when they
are fitted around a few past winners, write no_limits.json instead (delete
limits.json). Otherwise write the corrected limits.json in the same place." "$runs" "$budget_left" "$turns_left"
  done
  log "done"
}
