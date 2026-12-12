#!/usr/bin/env bash
# What the kernel flow (entrypoint.sh) and the profile flow (profile.sh) share:
# timing, logging, Claude Code's result and the Job's own numbers, the
# transcript and the upload. Sourced, never run. The functions read the
# globals the flows set (WORK, stream, CLAUDE_BIN, CGROUP_DIR,
# TRANSCRIPT_MAX_BYTES, started, fetch_seconds, claude_seconds,
# PREP_UPLOAD_URL, PREP_UPLOAD_TOKEN) when they are called. Claude Code runs on
# the analyst's Claude subscription: it reads CLAUDE_CODE_OAUTH_TOKEN itself
# (checked by entrypoint.sh), and a Job never has ANTHROPIC_API_KEY.

# EPOCHREALTIME, with a dot whatever the locale.
now() { local t="$EPOCHREALTIME"; printf '%s' "${t/,/.}"; }
elapsed() { awk -v a="$1" -v b="$2" 'BEGIN { printf "%.3f", b - a }'; }

log() { printf '%s prep: %s\n' "$(date -u +%FT%TZ)" "$*" >&2; }
die() { log "error: $*"; exit 1; }

# One release as the analyst's runtime will see it: the title, a blank line,
# then MFN's content.text. Downloaded here, not by the model: a page fetched
# through WebFetch is summarised, and a fixture has to be the exact text.
item_text() {
  jq -j '(.content.title // "") + "\n\n" + (.content.text // "")'
}

# The same, with the text cut to its first 40000 characters: an announcement the
# model reads to see what changed does not need an annual report's length.
item_text_capped() {
  jq -j '(.content.title // "") + "\n\n" + ((.content.text // "") | .[0:40000])'
}

fetch_feed_page() {
  curl -fsS -g --retry 3 --max-time 60 -A 'nexus-analyst-prep' "$1"
}

# The stream is one JSON object per line. Its last `result` line is Claude
# Code's final result; its `system` `init` line names the model and version.
stream_object() {
  jq -cR 'fromjson? | select(type == "object")' "$stream" 2>/dev/null | jq -c "select($1)" | "${2:-tail}" -n1
}

cgroup_cpu_seconds() {
  [[ -r "$CGROUP_DIR/cpu.stat" ]] || return 0
  awk '$1 == "usage_usec" { printf "%.3f", $2 / 1000000 }' "$CGROUP_DIR/cpu.stat"
}

cgroup_memory_peak() {
  [[ -r "$CGROUP_DIR/memory.peak" ]] || return 0
  local peak
  peak="$(head -n1 "$CGROUP_DIR/memory.peak")"
  [[ "$peak" =~ ^[0-9]+$ ]] && printf '%s' "$peak"
  return 0
}

claude_code_version() {
  local version
  version="$(jq -r '.claude_code_version // empty' "$WORK/claude-init.json")"
  if [[ -z "$version" ]]; then
    version="$("$CLAUDE_BIN" --version 2>/dev/null | head -n1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -n1 || true)"
  fi
  printf '%s' "$version"
}

# What this Job knows about itself, as JSON: identity, what it used (read from
# its own cgroup, null where a file is absent), the phases and Claude Code's
# turns and tokens. $1 is the build time, empty when nothing was built.
write_stats() {
  local build_seconds="$1"
  jq -n \
    --arg version "$(claude_code_version)" \
    --arg model "$(jq -r '.model // empty' "$WORK/claude-init.json")" \
    --arg model_default "${STATS_MODEL_DEFAULT:-${PREP_MODEL:-}}" \
    --arg cpu "$(cgroup_cpu_seconds)" \
    --arg memory "$(cgroup_memory_peak)" \
    --arg wall "$(elapsed "$started" "$(now)")" \
    --arg fetch "$fetch_seconds" \
    --arg claude "$claude_seconds" \
    --arg build "$build_seconds" \
    --slurpfile result "$WORK/claude-result.json" \
    '
    def num: if . == "" then null else tonumber end;
    ($result[0] // {}) as $r
    | {
        claude_code_version: (if $version == "" then null else $version end),
        model: (if $model != "" then $model else $model_default end),
        cpu_seconds: ($cpu | num),
        memory_peak_bytes: ($memory | num),
        wall_seconds: ($wall | num),
        fetch_seconds: ($fetch | num),
        claude_seconds: ($claude | num),
        build_seconds: ($build | num),
        turns: ($r.num_turns // null),
        input_tokens: ($r.usage.input_tokens // null),
        output_tokens: ($r.usage.output_tokens // null)
      }' > "$WORK/stats.json"
}

gzip_size() { gzip -9 -c | wc -c; }

# The whole stream, gzip-compressed and base64 encoded, capped at
# TRANSCRIPT_MAX_BYTES of gzip: a longer stream is cut after the last whole
# line that fits, and marked truncated. Writes $WORK/transcript.json, which is
# empty when Claude Code printed nothing.
write_transcript() {
  : > "$WORK/transcript.json"
  [[ -s "$stream" ]] || return 0
  local truncated=false
  gzip -9 -c "$stream" > "$WORK/transcript.gz"
  if [[ "$(wc -c < "$WORK/transcript.gz")" -gt "$TRANSCRIPT_MAX_BYTES" ]]; then
    truncated=true
    local lo=0 hi mid
    hi="$(wc -l < "$stream")"
    while (( lo < hi )); do
      mid=$(( (lo + hi + 1) / 2 ))
      if [[ "$(head -n "$mid" "$stream" | gzip_size)" -le "$TRANSCRIPT_MAX_BYTES" ]]; then lo="$mid"; else hi=$(( mid - 1 )); fi
    done
    head -n "$lo" "$stream" | gzip -9 -c > "$WORK/transcript.gz"
    log "the transcript was cut to its first $lo lines to fit $TRANSCRIPT_MAX_BYTES bytes"
  fi
  base64 -w0 "$WORK/transcript.gz" > "$WORK/transcript.b64"
  jq -n --rawfile data "$WORK/transcript.b64" --argjson truncated "$truncated" \
    '{gzip_base64: $data, truncated: $truncated}' > "$WORK/transcript.json"
}

# POSTs a JSON file to the analyst and sets upload_code to the HTTP status.
post_json() {
  local body="$1"
  upload_code="$(curl -sS --max-time 300 -o "$WORK/upload-response.txt" -w '%{http_code}' \
    -X POST -H "Authorization: Bearer ${PREP_UPLOAD_TOKEN}" -H 'Content-Type: application/json' \
    --data-binary "@${body}" "$PREP_UPLOAD_URL")" || die "the upload failed"
  log "upload answered HTTP $upload_code: $(head -c 400 "$WORK/upload-response.txt")"
}

upload() {
  post_json "$1"
  [[ "$upload_code" =~ ^2 ]] || exit 1
}

# Prints rate_limited when the Claude Code run failed (exit status $1 not 0, or
# its result says is_error) on a usage or rate limit of the subscription, and
# nothing otherwise. Only Claude Code's own error fields count, never the
# model's text: the result's api_error_status 429, an assistant message whose
# error is rate_limit (or whose api_error_status is 429), or a rate_limit_event
# with status rejected.
claude_failure_reason() {
  local status="$1"
  [[ -s "$stream" ]] || return 0
  jq -cR 'fromjson? | select(type == "object")' "$stream" 2>/dev/null | jq -nr --argjson status "$status" '
    [inputs] as $lines
    | (($lines | map(select(.type == "result")) | last) // {}) as $r
    | if ($status != 0 or $r.is_error == true) and (
          $r.api_error_status == 429
          or any($lines[]; .type == "assistant" and (.error == "rate_limit" or .api_error_status == 429))
          or any($lines[]; .type == "rate_limit_event" and .rate_limit_info.status == "rejected")
        )
      then "rate_limited" else empty end' || true
}

# Prints when the usage limit resets, as an RFC 3339 UTC instant, from the last
# rate_limit_event that carries rate_limit_info.resetsAt (Unix seconds, or
# milliseconds), and nothing when the stream has none.
claude_rate_limit_resets_at() {
  [[ -s "$stream" ]] || return 0
  jq -cR 'fromjson? | select(type == "object")' "$stream" 2>/dev/null | jq -nr '
    [inputs | select(.type == "rate_limit_event") | .rate_limit_info.resetsAt
      | select(type == "number" and . > 0)] | last
    | if . == null then empty else (if . > 100000000000 then ./1000 else . end | floor | todate) end' || true
}

# Reports a run that hit a usage or rate limit: an abort with the machine-
# readable failure_reason rate_limited, the stats and the transcript, so the
# analyst records it apart from other failures. Then fails the Job.
upload_rate_limited() {
  log "Claude Code hit a usage or rate limit of the Claude subscription"
  tail -c 2000 "$WORK/claude-stderr.log" >&2 || true
  write_stats ""
  write_transcript
  local resets_at
  resets_at="$(claude_rate_limit_resets_at)"
  jq -n -c --arg resets_at "$resets_at" --slurpfile stats "$WORK/stats.json" --slurpfile transcript "$WORK/transcript.json" \
    '{abort: "Claude Code hit a usage or rate limit of the Claude subscription",
      failure_reason: "rate_limited", stats: $stats[0]}
     + (if $resets_at != "" then {rate_limit_resets_at: $resets_at} else {} end)
     + (if $transcript[0] then {transcript: $transcript[0]} else {} end)' > "$WORK/abort-upload.json"
  post_json "$WORK/abort-upload.json"
  exit 1
}
