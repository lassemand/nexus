#!/usr/bin/env bash
# The preparation Job's entrypoint: lets Claude Code write, test and build a
# kernel for one report, then uploads it to the analyst for acceptance. With
# PROFILE_MODE set it runs the profile flow instead (profile.sh).
#
# Environment (set by the analyst's launcher):
#   CLAUDE_CODE_OAUTH_TOKEN  the analyst's Claude subscription token (from
#                       `claude setup-token`, Secret analyst-prep-secret); the
#                       Job fails early without it. A Job never gets
#                       ANTHROPIC_API_KEY, which Claude Code would prefer.
#   PREP_UPLOAD_URL     where to POST the result
#   PREP_UPLOAD_TOKEN   bearer token for that POST
#   PREP_INPUT          the JSON document described in verdict/prep/README.md
# Set by the image: ANALYST_AGENT_VERSION, the agent definition the kernel is
# written from (NEX-365), sent as the upload's agent_version.
# Optional: PREP_MAX_TURNS (80), PREP_MAX_BUDGET_USD (15), PREP_MODEL (opus),
# MFN_BASE (https://mfn.se), CLAUDE_BIN (claude), CGROUP_DIR (/sys/fs/cgroup),
# PREP_TRANSCRIPT_MAX_BYTES (8388608).
# PREP_TEST_CUTOFF (an RFC 3339 instant in UTC, like 2026-11-09T06:00:00Z) puts the
# Job in test mode: the prompt's test section tells the agent that date is today,
# the company's feed is paged back far enough to reach reports from before the
# cutoff (FEED_PAGES defaults to 40), the foreign fixture is a report published
# before the cutoff, and the agent is told not to abort as already released.
# Profile Jobs: PROFILE_MODE (static), PROFILE_INPUT, PROFILE_MODEL (opus),
# PROFILE_MAX_TURNS (80), PROFILE_MAX_BUDGET_USD (10); see profile.sh.
# Order-limit Jobs: ORDER_LIMITS_INPUT, ORDER_LIMITS_MODEL (opus),
# ORDER_LIMITS_MAX_TURNS (60), ORDER_LIMITS_MAX_BUDGET_USD (5); see
# order_limits.sh.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=common.sh
source "$here/common.sh"
# shellcheck source=workspace.sh
source "$here/workspace.sh"
started="$(now)"

[[ -n "${CLAUDE_CODE_OAUTH_TOKEN:-}" ]] || die "CLAUDE_CODE_OAUTH_TOKEN is not set: the Job runs Claude Code on the analyst's Claude subscription token (Secret analyst-prep-secret, Vault nexus/analyst-prep)"

CLAUDE_BIN="${CLAUDE_BIN:-claude}"
MFN_BASE="${MFN_BASE:-https://mfn.se}"
PREP_MODEL="${PREP_MODEL:-opus}"
PREP_MAX_TURNS="${PREP_MAX_TURNS:-80}"
PREP_MAX_BUDGET_USD="${PREP_MAX_BUDGET_USD:-15}"
TEST_CUTOFF="${PREP_TEST_CUTOFF:-}"
if [[ -n "$TEST_CUTOFF" ]]; then
  [[ "$TEST_CUTOFF" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z$ ]] || {
    printf 'prep: error: PREP_TEST_CUTOFF must look like 2026-11-09T06:00:00Z, got %s\n' "$TEST_CUTOFF" >&2
    exit 1
  }
  FEED_PAGES="${FEED_PAGES:-40}"
else
  FEED_PAGES="${FEED_PAGES:-6}"
fi
CGROUP_DIR="${CGROUP_DIR:-/sys/fs/cgroup}"
TRANSCRIPT_MAX_BYTES="${PREP_TRANSCRIPT_MAX_BYTES:-8388608}"

if [[ -n "${ORDER_LIMITS_INPUT:-}" ]]; then
  # shellcheck source=profile.sh
  source "$here/profile.sh"
  # shellcheck source=order_limits.sh
  source "$here/order_limits.sh"
  order_limits_main
  exit 0
fi

if [[ -n "${PROFILE_MODE:-}" ]]; then
  # shellcheck source=profile.sh
  source "$here/profile.sh"
  profile_main
  exit 0
fi

: "${PREP_UPLOAD_URL:?PREP_UPLOAD_URL is required}"
: "${PREP_UPLOAD_TOKEN:?PREP_UPLOAD_TOKEN is required}"
: "${PREP_INPUT:?PREP_INPUT is required}"

prepare_workspace
printf '%s' "$PREP_INPUT" | jq -e . > "$WORK/input.json" || die "PREP_INPUT is not valid JSON"
fixtures="$WORK/kernel/tests/fixtures"
mkdir -p "$fixtures"

fetch_started="$(now)"
slug="$(jq -r '.company.mfn_slug // empty' "$WORK/input.json")"
[[ -n "$slug" ]] || die "PREP_INPUT has no company.mfn_slug"
wanted="$(jq -r '.previous_reports[].news_id' "$WORK/input.json" | sort -u)"
remaining="$wanted"
url="$MFN_BASE/all/a/${slug}.json?limit=100"
for _ in $(seq 1 "$FEED_PAGES"); do
  [[ -n "$remaining" && -n "$url" ]] || break
  page="$(fetch_feed_page "$url")" || die "cannot read the company feed $url"
  while IFS= read -r id; do
    item="$(jq -c --arg id "$id" '.items // [] | map(select(.news_id == $id)) | first // empty' <<<"$page")"
    [[ -n "$item" ]] || continue
    lang="$(jq -r '.properties.lang // "xx"' <<<"$item")"
    item_text <<<"$item" > "$fixtures/${lang}__${id}.txt"
    remaining="$(grep -vxF "$id" <<<"$remaining" || true)"
  done <<<"$remaining"
  url="$(jq -r '.next_url // empty' <<<"$page")"
done
if [[ -n "$remaining" ]]; then
  log "previous reports not found in the feed: $(tr '\n' ' ' <<<"$remaining")"
fi

# One other company's report, for the "must abstain" fixture. In test mode it
# must have been published before the cutoff, so the sample is paged back until
# one is found.
foreign=""
foreign_pages=1
[[ -n "$TEST_CUTOFF" ]] && foreign_pages="$FEED_PAGES"
for ((foreign_page_no = 0; foreign_page_no < foreign_pages; foreign_page_no++)); do
  if ! foreign_page="$(curl -fsS -g -G --retry 3 --max-time 60 -A 'nexus-analyst-prep' "$MFN_BASE/all/s/nordic.json" \
    --data-urlencode 'limit=100' --data-urlencode "offset=$((foreign_page_no * 100))" \
    --data-urlencode 'filter=(and(or(.properties.tags@>["sub:report:interim"])))')"; then
    [[ "$foreign_page_no" -eq 0 ]] && die "cannot read the foreign sample"
    break
  fi
  foreign="$(jq -c --arg slug "$slug" --arg cutoff "$TEST_CUTOFF" \
    '.items // [] | map(select(.author.slug != $slug and ((.content.text // "") | length) > 200
       and ($cutoff == "" or ((.content.publish_date // "") < $cutoff)))) | first // empty' <<<"$foreign_page")"
  [[ -n "$foreign" ]] && break
  [[ "$(jq '.items // [] | length' <<<"$foreign_page")" -gt 0 ]] || break
done
if [[ -n "$foreign" ]]; then
  flang="$(jq -r '.properties.lang // "xx"' <<<"$foreign")"
  fid="$(jq -r '.news_id' <<<"$foreign")"
  item_text <<<"$foreign" > "$fixtures/foreign__${flang}__${fid}.txt"
else
  log "no foreign report found: the abstain fixture is missing"
fi

fetch_seconds="$(elapsed "$fetch_started" "$(now)")"

log "starting Claude Code (model $PREP_MODEL, max turns $PREP_MAX_TURNS, budget $PREP_MAX_BUDGET_USD USD)"
# The prompt: the test section is only for a test run, with its dates filled in.
if [[ -n "$TEST_CUTOFF" ]]; then
  report_due_at="$(jq -r '.report.expected_at // empty' "$WORK/input.json")"
  [[ "$report_due_at" =~ ^[0-9TZ:.+-]+$ ]] || die "PREP_INPUT has no usable report.expected_at"
  prompt="$(grep -v '^<!-- test-mode:' "$VERDICT_DIR/prep/PROMPT.md" \
    | sed -e "s|{{TEST_CUTOFF}}|$TEST_CUTOFF|g" -e "s|{{REPORT_DUE_AT}}|$report_due_at|g")"
  log "test mode: the cutoff is $TEST_CUTOFF"
else
  prompt="$(awk '/<!-- test-mode:start -->/ { skip = 1 } !skip { print } /<!-- test-mode:end -->/ { skip = 0 }' "$VERDICT_DIR/prep/PROMPT.md")"
fi
cd "$WORK/kernel"
claude_started="$(now)"
stream="$WORK/claude-stream.jsonl"
set +e
"$CLAUDE_BIN" -p "$prompt" \
  --agent analyst \
  --model "$PREP_MODEL" \
  --output-format stream-json \
  --verbose \
  --max-turns "$PREP_MAX_TURNS" \
  --max-budget-usd "$PREP_MAX_BUDGET_USD" \
  --permission-mode dontAsk \
  --allowedTools 'Read,Write,Edit,Glob,Grep,WebSearch,WebFetch,Bash(cargo *)' \
  --add-dir "$WORK" \
  --no-session-persistence \
  > "$stream" 2> "$WORK/claude-stderr.log"
claude_status=$?
set -e
claude_seconds="$(elapsed "$claude_started" "$(now)")"

: > "$WORK/claude-result.json"
stream_object '.type == "result"' tail > "$WORK/claude-result.json" || true
[[ -s "$WORK/claude-result.json" ]] || echo '{}' > "$WORK/claude-result.json"
stream_object '.type == "system" and .subtype == "init"' head > "$WORK/claude-init.json" || true
[[ -s "$WORK/claude-init.json" ]] || echo '{}' > "$WORK/claude-init.json"
log "Claude Code exited with $claude_status; $(jq -r '"cost \(.total_cost_usd // "?") USD, \(.num_turns // "?") turns"' "$WORK/claude-result.json")"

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
    --arg model_default "$PREP_MODEL" \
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

upload() {
  local body="$1" code
  code="$(curl -sS --max-time 300 -o "$WORK/upload-response.txt" -w '%{http_code}' \
    -X POST -H "Authorization: Bearer ${PREP_UPLOAD_TOKEN}" -H 'Content-Type: application/json' \
    --data-binary "@${body}" "$PREP_UPLOAD_URL")" || die "the upload failed"
  log "upload answered HTTP $code: $(head -c 400 "$WORK/upload-response.txt")"
  [[ "$code" =~ ^2 ]] || exit 1
}

if [[ -f "$WORK/abort.json" ]]; then
  jq -e '.abort | strings' "$WORK/abort.json" >/dev/null || die "abort.json has no abort reason"
  log "the agent aborted: $(jq -r .abort "$WORK/abort.json")"
  write_stats ""
  write_transcript
  jq -c --slurpfile stats "$WORK/stats.json" --slurpfile transcript "$WORK/transcript.json" \
    '{abort: .abort, stats: $stats[0]} + (if $transcript[0] then {transcript: $transcript[0]} else {} end)' \
    "$WORK/abort.json" > "$WORK/abort-upload.json"
  upload "$WORK/abort-upload.json"
  exit 0
fi

[[ "$(claude_failure_reason "$claude_status")" != rate_limited ]] || upload_rate_limited
[[ "$claude_status" -eq 0 ]] || { tail -c 2000 "$WORK/claude-stderr.log" >&2; die "Claude Code failed"; }
[[ -f "$WORK/kernel.json" ]] || die "the agent wrote no /work/kernel.json"
jq -e . "$WORK/kernel.json" >/dev/null || die "/work/kernel.json is not valid JSON"
[[ -f "$WORK/kernel/src/lib.rs" ]] || die "the kernel has no src/lib.rs"

log "building the kernel for wasm32"
build_started="$(now)"
(cd "$WORK/kernel" && cargo build --offline --release --target wasm32-unknown-unknown) >&2 || die "the kernel does not build"
wasm="$CARGO_TARGET_DIR/wasm32-unknown-unknown/release/verdict_kernel.wasm"
[[ -f "$wasm" ]] || die "no wasm at $wasm"
base64 -w0 "$wasm" > "$WORK/kernel.wasm.b64"
build_seconds="$(elapsed "$build_started" "$(now)")"

json_of_files() {
  # json_of_files <dir> <file...>: {"path relative to dir": "contents"} for each file
  local dir="$1"; shift
  local parts="$WORK/parts.$$"; rm -rf "$parts"; mkdir -p "$parts"
  local n=0 f rel
  for f in "$@"; do
    rel="${f#"$dir"/}"
    jq -n --arg path "$rel" --rawfile text "$f" '{($path): $text}' > "$parts/$n.json"
    n=$((n + 1))
  done
  if [[ "$n" -eq 0 ]]; then echo '{}'; else jq -s add "$parts"/*.json; fi
  rm -rf "$parts"
}

mapfile -t test_files < <(find "$WORK/kernel/tests" -path "$WORK/kernel/tests/fixtures" -prune -o -type f -name '*.rs' -print | sort)
json_of_files "$WORK/kernel/tests" "${test_files[@]}" > "$WORK/tests.json"

fixture_list="$WORK/fixture-list.json"
: > "$WORK/fixture-items.jsonl"
for f in "$fixtures"/*.txt; do
  [[ -e "$f" ]] || continue
  name="$(basename "$f" .txt)"
  lang="${name%%__*}"; rest="${name#*__}"
  foreign=false
  if [[ "$lang" == foreign ]]; then foreign=true; lang="${rest%%__*}"; rest="${rest#*__}"; fi
  jq -n -c --arg news_id "$rest" --arg lang "$lang" --argjson foreign "$foreign" --rawfile text "$f" \
    '{news_id: $news_id, lang: $lang, foreign: $foreign, text: $text}' >> "$WORK/fixture-items.jsonl"
done
jq -s '.' "$WORK/fixture-items.jsonl" > "$fixture_list"

write_stats "$build_seconds"
write_transcript

jq -n -c \
  --rawfile source "$WORK/kernel/src/lib.rs" \
  --rawfile wasm "$WORK/kernel.wasm.b64" \
  --slurpfile tests "$WORK/tests.json" \
  --slurpfile kernel "$WORK/kernel.json" \
  --slurpfile fixtures "$fixture_list" \
  --slurpfile summary "$WORK/claude-result.json" \
  --slurpfile stats "$WORK/stats.json" \
  --slurpfile transcript "$WORK/transcript.json" \
  --arg agent_version "${ANALYST_AGENT_VERSION:-}" \
  '{source: $source, tests: $tests[0], wasm: $wasm, kernel: $kernel[0], fixtures: $fixtures[0], transcript_summary: $summary[0], stats: $stats[0]}
   + (if $agent_version != "" then {agent_version: $agent_version} else {} end)
   + (if $transcript[0] then {transcript: $transcript[0]} else {} end)' \
  > "$WORK/upload.json"

log "uploading the kernel ($(wc -c < "$WORK/upload.json") bytes)"
upload "$WORK/upload.json"
log "done"
