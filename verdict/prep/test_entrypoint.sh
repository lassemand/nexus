#!/usr/bin/env bash
# Tests entrypoint.sh without Docker and without the Claude API: a fake `claude`
# stands in for the model, a local HTTP server for MFN's feed and for the
# analyst's upload endpoint. Needs bash, curl, jq, python3 and cargo and, unless
# PREP_CARGO_HOME points at a warm cargo home, network access for the crates.
# The kernel is built outside the repository, so the toolchain of
# rust-toolchain.toml is passed on, as the image makes it the default.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
tmp="$(mktemp -d)"
trap 'kill "${server_pid:-0}" 2>/dev/null || true; rm -rf "$tmp"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir -p "$tmp/www/all/a" "$tmp/www/all/s" "$tmp/uploads"
python3 - "$tmp/www" <<'PY'
import json, sys, os
root = sys.argv[1]
def item(news_id, lang, slug, title, text, published="2026-05-12T07:00:00Z"):
    return {"news_id": news_id, "properties": {"lang": lang, "tags": ["sub:report:interim"]},
            "author": {"slug": slug}, "content": {"title": title, "text": text,
            "publish_date": published}}
page2 = {"items": [item("id-3", "sv", "acme", "Acme: Delårsrapport", "Nettoomsättningen var 5 (4).\n")], "next_url": None}
page1 = {"items": [item("id-1", "en", "acme", "Acme: Interim report", "Net sales were 5 (4).\n"),
                   item("id-2", "en", "acme", "Acme: Q1", "Net sales were 3 (2).\n"),
                   item("id-4", "en", "acme", "Acme: Long announcement", "z" * 50000),
                   item("noise", "en", "acme", "Acme: Insider", "short")],
         "next_url": "http://127.0.0.1:PORT/all/a/acme.json?limit=100&offset=3"}
json.dump(page1, open(os.path.join(root, "all/a/acme.json"), "w"))
json.dump(page2, open(os.path.join(root, "all/a/acme.json.offset3"), "w"))
other = {"items": [item("acme-own", "en", "acme", "Acme again", "x" * 300),
                   item("other-9", "en", "other", "Other: Interim report", "Other Oyj revenue was 41.2 (38.0). " + "y" * 300,
                        "2026-08-19T07:00:00Z")]}
json.dump(other, open(os.path.join(root, "all/s/nordic.json"), "w"))
older = {"items": [item("other-old", "en", "other", "Other: Q1 report", "Other Oyj revenue was 39.9 (37.0). " + "z" * 300)]}
json.dump(older, open(os.path.join(root, "all/s/nordic.json.offset100"), "w"))
PY

cat > "$tmp/server.py" <<'PY'
import http.server, json, os, sys, urllib.parse
root, uploads, mode_file = sys.argv[1], sys.argv[2], sys.argv[3]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        name = os.path.join(root, u.path.lstrip("/"))
        if "offset=3" in u.query: name += ".offset3"
        elif "offset=100" in u.query: name += ".offset100"
        if not os.path.exists(name):
            self.send_response(404); self.end_headers(); return
        body = open(name, "rb").read().replace(b"PORT", str(self.server.server_port).encode())
        self.send_response(200); self.send_header("Content-Type", "application/json"); self.end_headers(); self.wfile.write(body)
    def do_POST(self):
        n = int(self.headers.get("Content-Length", 0)); body = self.rfile.read(n)
        k = len(os.listdir(uploads))
        open(os.path.join(uploads, f"{k}.json"), "wb").write(body)
        open(os.path.join(uploads, f"{k}.auth"), "w").write(self.headers.get("Authorization", ""))
        lines = open(mode_file).read().split() or ["200"]
        code, _, answer = lines[0].partition(":")
        status = int(code)
        if len(lines) > 1:
            open(mode_file, "w").write("\n".join(lines[1:]))
        self.send_response(status); self.end_headers()
        self.wfile.write(json.dumps({"status": answer or "x",
            "problems": [{"path": "facts[0].value", "problem": "bad shape"}],
            "failed": [{"check": "mean_move", "expected": "> 2", "actual": "1.1"}],
            "uploads_left": 1 if answer == "failed_checks" else 0,
            "error": "unknown fields", "fields": ["limits.colour"]}).encode())
srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H)
open(sys.argv[4], "w").write(str(srv.server_port))
srv.serve_forever()
PY
echo 200 > "$tmp/status"
python3 "$tmp/server.py" "$tmp/www" "$tmp/uploads" "$tmp/status" "$tmp/port" &
server_pid=$!
for _ in $(seq 1 50); do [[ -s "$tmp/port" ]] && break; sleep 0.1; done
port="$(cat "$tmp/port")"

cat > "$tmp/fake-claude" <<'SH'
#!/usr/bin/env bash
# A stand-in for `claude -p`: checks the flags it was started with, and either
# writes a kernel.json, aborts, or fails, as FAKE_MODE says.
if [[ "${1:-}" == "--version" ]]; then echo "2.1.355 (Claude Code)"; exit 0; fi
if [[ "${1:-}" == "-p" ]]; then printf '%s' "$2" > "$WORK/prompt-seen.txt"; fi
[[ "$CLAUDE_CODE_OAUTH_TOKEN" == sk-ant-oat01-test ]] || { echo "fake claude: no subscription token" >&2; exit 64; }
[[ -z "${ANTHROPIC_API_KEY+set}" ]] || { echo "fake claude: an API key reached the Job" >&2; exit 64; }
# A run that ends on a usage limit, as Claude Code reports it: the API's 429 on
# the assistant message and on the result. A run whose model merely writes
# about limits (text_only) is an ordinary failure.
limited() {
  echo '{"type":"system","subtype":"init","model":"claude-opus-5-6-fake","claude_code_version":"2.1.355","session_id":"s1"}'
  case "$1" in
    rate_limit) echo '{"type":"assistant","error":"rate_limit","message":{"content":[{"type":"text","text":"x"}]}}'
      echo '{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"num_turns":3,"result":"x","usage":{"input_tokens":10,"output_tokens":5}}' ;;
    event) echo '{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"five_hour","resetsAt":1797000000}}'
      echo '{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":3,"usage":{"input_tokens":10,"output_tokens":5}}' ;;
    text_only) echo '{"type":"assistant","message":{"content":[{"type":"text","text":"rate limit usage limit 429"}]}}'
      echo '{"type":"result","subtype":"success","is_error":true,"api_error_status":500,"num_turns":3,"result":"rate limit reached","usage":{"input_tokens":10,"output_tokens":5}}' ;;
  esac
  exit 1
}
case "${FAKE_MODE:-}" in
  rate_limited|profile_rate_limited|orders_rate_limited) limited rate_limit ;;
  rate_limit_event) limited event ;;
  text_only_limit) limited text_only ;;
esac
args=" $* "
if [[ "$args" == *" --agent order-limits "* ]]; then
  n="$(ls "$FAKE_ARGS_DIR" 2>/dev/null | wc -l)"
  printf '%s\n' "$@" > "$FAKE_ARGS_DIR/args-$n.txt"
  [[ "$PWD" == */orders ]] || { echo "fake claude: started in $PWD, not the order directory" >&2; exit 64; }
  [[ -f "$HOME/.claude/agents/order-limits.md" ]] || { echo "fake claude: the order-limits agent is not installed under HOME" >&2; exit 64; }
  jq -e '.mode == "order_limits" and (.history.rows | length) == 1' input.json >/dev/null || { echo "fake claude: input.json is not the order input" >&2; exit 64; }
  [[ "$args" != *"Bash"* ]] || { echo "fake claude: an order-limit run must have no shell" >&2; exit 64; }
  good='{"limits":{"currency":"SEK","min_firm_value":"40000000","min_framework_value":null,"hold_minutes":120,"fx_rates":[],"rationale":"10 % of revenue; in-sample checks only","sources":["reports/annual__en__id-1.txt"]}}'
  case "${FAKE_MODE:-orders_ok}" in
    orders_none) printf '{"no_limits":"orders of every size moved both ways"}' > no_limits.json ;;
    orders_abort) printf '{"abort":"the input is empty"}' > abort.json ;;
    orders_nothing) ;;
    orders_retry)
      if [[ "$n" -eq 0 ]]; then echo "$good" | jq -c '.limits.min_firm_value = "1000"' > limits.json
      else
        [[ "$args" == *"# Correction"* && "$args" == *"mean_move"* ]] || { echo "fake claude: the failed checks were not fed back" >&2; exit 64; }
        echo "$good" > limits.json
      fi ;;
    orders_give_up)
      if [[ "$n" -eq 0 ]]; then echo "$good" > limits.json
      else rm -f limits.json; printf '{"no_limits":"only fitted limits pass"}' > no_limits.json
      fi ;;
    *) echo "$good" > limits.json ;;
  esac
  echo '{"type":"system","subtype":"init","model":"claude-opus-5-6-fake","claude_code_version":"2.1.355","session_id":"s1"}'
  echo '{"type":"result","is_error":false,"total_cost_usd":0.2,"num_turns":5,"duration_ms":1000,"result":"done","usage":{"input_tokens":800,"output_tokens":100}}'
  exit 0
fi
if [[ "$args" == *" --agent profiler "* ]]; then
  n="$(ls "$FAKE_ARGS_DIR" 2>/dev/null | wc -l)"
  printf '%s\n' "$@" > "$FAKE_ARGS_DIR/args-$n.txt"
  [[ "$PWD" == */profile ]] || { echo "fake claude: started in $PWD, not the profile directory" >&2; exit 64; }
  [[ -f "$HOME/.claude/agents/profiler.md" ]] || { echo "fake claude: the profiler agent is not installed under HOME" >&2; exit 64; }
  [[ -f input.json && -f schema.json ]] || { echo "fake claude: input.json or schema.json missing" >&2; exit 64; }
  jq -e '.sections.watched_kpis' schema.json >/dev/null || { echo "fake claude: schema.json is not the schema" >&2; exit 64; }
  [[ "$args" != *"Bash"* ]] || { echo "fake claude: a profile run must have no shell" >&2; exit 64; }
  good='{"facts":[{"section":"identity","key":"reporting_currency","value":"SEK","source_name":"Annual report"},{"section":"business","key":"description","value":"Makes things","source_name":"Company website","as_of":"2026-05-01"}]}'
  if [[ "$args" == *"Refresh the dynamic profile"* ]]; then
    [[ -d announcements && -z "$(ls reports)" ]] || { echo "fake claude: a dynamic run reads announcements, not reports" >&2; exit 64; }
    good='{"facts":[{"section":"board","key":"members","value":[{"person":"A","role":"Chair"}],"source_name":"Company website","as_of":"2026-05-01"}]}'
  fi
  case "${FAKE_MODE:-profile_ok}" in
    profile_abort) printf '{"abort":"no public sources"}' > abort.json ;;
    profile_requests) echo "$good" | jq -c '. + {data_requests: [{source: "Reddit r/aktier (reddit.com)", access_needed: "account", fields: ["shareholders/top_holders"], why: "Retail sentiment moves the share after reports.", example: "A thread flagged the margin risk.", without_it: "News only."}]}' > facts.json ;;
    profile_abort_requests) printf '{"abort":"no public sources","data_requests":[{"source":"Forum (forum.example.com)","fields":["x/y"],"why":"w"}]}' > abort.json ;;
    profile_fail) echo "boom" >&2; exit 2 ;;
    profile_nofacts) ;;
    profile_bad) echo '{"facts":[{"section":"identity","key":"nope","value":1,"source_name":"x"}]}' > facts.json ;;
    profile_retry)
      if [[ "$n" -eq 0 ]]; then echo '{"facts":[{"section":"identity","key":"nope","value":1,"source_name":"x"}]}' > facts.json
      else
        [[ "$args" == *"bad shape"* && "$args" == *"# Correction"* ]] || { echo "fake claude: the problems were not fed back" >&2; exit 64; }
        echo "$good" > facts.json
      fi ;;
    *) echo "$good" > facts.json ;;
  esac
  echo '{"type":"system","subtype":"init","model":"claude-opus-5-6-fake","claude_code_version":"2.1.355","session_id":"s1"}'
  echo '{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}'
  echo 'not json, a line the parser must skip'
  echo '{"type":"result","is_error":false,"total_cost_usd":0.42,"num_turns":7,"duration_ms":1234,"result":"done","usage":{"input_tokens":1000,"output_tokens":250}}'
  exit 0
fi
for must in "--agent analyst" "--model opus" "--output-format stream-json" "--verbose" "--max-turns 80" "--permission-mode dontAsk" "--no-session-persistence"; do
  [[ "$args" == *"$must"* ]] || { echo "fake claude: missing $must in: $*" >&2; exit 64; }
done
allowed=""; prev=""
for a in "$@"; do [[ "$prev" == --allowedTools ]] && allowed="$a"; prev="$a"; done
[[ "$allowed" == 'Read,Write,Edit,Glob,Grep,WebSearch,WebFetch,Bash(cargo *)' ]] || { echo "fake claude: --allowedTools is not the one-value list: $allowed" >&2; exit 64; }
[[ "$PWD" == */kernel ]] || { echo "fake claude: started in $PWD, not the kernel crate" >&2; exit 64; }
[[ -f "$HOME/.claude/agents/analyst.md" ]] || { echo "fake claude: the analyst agent is not installed under HOME" >&2; exit 64; }
[[ -f /work-test-input-check ]] || true
case "${FAKE_MODE:-ok}" in
  abort) printf '{"abort":"already_released"}' > "$WORK/abort.json" ;;
  fail) echo "boom" >&2; exit 2 ;;
  nokernel) ;;
  ok|big) cat > "$WORK/kernel.json" <<'JSON'
{"lookup":"skeleton","fallback":"none","why_not_faster":null,"rung":1,"native_p50_us":1.0,"native_p99_us":2.0,
 "fallback_p50_us":1.0,"fallback_p99_us":2.0,"metrics":[],"decision_rule":"abstain","languages":["en","sv"],
 "fixtures":[],"decision_cases":[],"notes_used":[],"model":"fake","generated_at":"2026-11-13T00:00:00Z"}
JSON
  ;;
esac
echo '{"type":"system","subtype":"init","model":"claude-opus-5-6-fake","claude_code_version":"2.1.355","session_id":"s1"}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}'
echo 'not json, a line the parser must skip'
if [[ "${FAKE_MODE:-ok}" == big ]]; then
  for _ in $(seq 1 300); do
    printf '{"type":"assistant","message":{"content":[{"type":"text","text":"%s"}]}}\n' "$(head -c 1500 /dev/urandom | base64 -w0)"
  done
fi
echo '{"type":"result","is_error":false,"total_cost_usd":0.42,"num_turns":7,"duration_ms":1234,"result":"done","usage":{"input_tokens":1000,"output_tokens":250,"cache_read_input_tokens":99999}}'
SH
chmod +x "$tmp/fake-claude"

input="$(jq -n '{company: {ticker: "ACM", exchange_mic: "XSTO", name: "Acme", mfn_slug: "acme", currency: "SEK",
   news_url: "https://mfn.se/all/a/acme"},
   report: {kind: "interim", fiscal_period: "Q2 2026", expected_at: "2026-08-19T07:00:00Z", expected_time_known: true},
   languages: ["en", "sv"],
   previous_reports: [{news_id: "id-1", lang: "en"}, {news_id: "id-2", lang: "en"}, {news_id: "id-3", lang: "sv"}, {news_id: "gone", lang: "en"}],
   notes: [], prep_started_at: "2026-08-18T19:00:00Z",
   profile: {as_of: "2026-08-18T19:00:00Z",
     sections: {watched_kpis: {kpis: {value: [{name: "order intake", why: "leads sales"}], source_name: "annual report",
                                      source_url: "https://example.com/ar", as_of: "2026-03-01T00:00:00Z"}}},
     derived: {upcoming_events: [], insider_transactions: []}}}')"

mkdir -p "$tmp/cg-full" "$tmp/cg-nomem" "$tmp/cg-none"
printf 'usage_usec 812500000\nuser_usec 800000000\nsystem_usec 12500000\n' | tee "$tmp/cg-full/cpu.stat" > "$tmp/cg-nomem/cpu.stat"
echo 2147483648 > "$tmp/cg-full/memory.peak"

toolchain="$(sed -n 's/^channel *= *"\(.*\)"/\1/p' "$repo/rust-toolchain.toml")"
[[ -n "$toolchain" ]] || fail "no channel in rust-toolchain.toml"

run_entrypoint() {
  local mode="$1" work="$tmp/work-$1"
  rm -rf "$tmp/uploads"/*
  env -i PATH="$PATH" HOME="$tmp/realhome" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" RUSTUP_TOOLCHAIN="$toolchain" \
    ${CARGO_HOME:+CARGO_HOME="$CARGO_HOME"} ${PREP_CARGO_HOME:+PREP_CARGO_HOME="$PREP_CARGO_HOME"} \
    VERDICT_DIR="$repo/verdict" WORK="$work" AGENT_SRC="$repo/infra/agents/analyst.md" \
    CARGO_CONFIG_SRC="$tmp/none" PREBUILT_TARGET="$tmp/none" \
    MFN_BASE="http://127.0.0.1:$port" CLAUDE_BIN="$tmp/fake-claude" FAKE_MODE="$mode" \
    CGROUP_DIR="${CGROUP_FOR_TEST:-$tmp/cg-full}" \
    ANALYST_AGENT_VERSION="${AGENT_VERSION_FOR_TEST-2026-12-20.a1b2c3d}" \
    ${TRANSCRIPT_CAP:+PREP_TRANSCRIPT_MAX_BYTES="$TRANSCRIPT_CAP"} \
    ${TEST_CUTOFF_FOR_TEST:+PREP_TEST_CUTOFF="$TEST_CUTOFF_FOR_TEST"} \
    CLAUDE_CODE_OAUTH_TOKEN="${TOKEN_FOR_TEST-sk-ant-oat01-test}" PREP_UPLOAD_URL="http://127.0.0.1:$port/upload" PREP_UPLOAD_TOKEN="secret-token" \
    PREP_INPUT="$input" bash "$repo/verdict/prep/entrypoint.sh" > "$tmp/out-$mode.log" 2>&1
}

echo "== a normal run uploads the kernel"
run_entrypoint ok || { cat "$tmp/out-ok.log" >&2; fail "entrypoint failed in the normal run"; }
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 1 ]] || fail "expected one upload"
up="$tmp/uploads/0.json"
[[ "$(cat "$tmp/uploads/0.auth")" == "Bearer secret-token" ]] || fail "wrong Authorization header"
jq -e '.source | contains("export_kernel")' "$up" >/dev/null || fail "source is not the kernel's lib.rs"
jq -e '.wasm | length > 1000' "$up" >/dev/null || fail "no wasm"
[[ "$(jq -r .wasm "$up" | base64 -d | head -c4 | od -An -c | tr -d ' ')" == '\0asm' ]] || fail "wasm does not start with the magic number"
jq -e '.kernel.lookup == "skeleton"' "$up" >/dev/null || fail "kernel.json missing"
jq -e '.transcript_summary.total_cost_usd == 0.42 and .transcript_summary.num_turns == 7' "$up" >/dev/null || fail "no transcript summary"
jq -e '.stats | .claude_code_version == "2.1.355" and .model == "claude-opus-5-6-fake"' "$up" >/dev/null || fail "identity missing from the stats: $(jq -c .stats "$up")"
jq -e '.stats | .cpu_seconds == 812.5 and .memory_peak_bytes == 2147483648' "$up" >/dev/null || fail "the fake cgroup gave wrong resources: $(jq -c .stats "$up")"
jq -e '.stats | .turns == 7 and .input_tokens == 1000 and .output_tokens == 250' "$up" >/dev/null || fail "turns or tokens wrong: $(jq -c .stats "$up")"
jq -e '.stats | (.wall_seconds, .fetch_seconds, .claude_seconds, .build_seconds) | type == "number" and . >= 0' "$up" >/dev/null || fail "phases are not numbers: $(jq -c .stats "$up")"
jq -e '.stats.wall_seconds >= .stats.fetch_seconds and .stats.wall_seconds >= .stats.build_seconds' "$up" >/dev/null || fail "the wall time is shorter than a phase"
jq -e '.transcript.truncated == false' "$up" >/dev/null || fail "the transcript is marked truncated"
jq -e '.agent_version == "2026-12-20.a1b2c3d"' "$up" >/dev/null || fail "the image's agent version is not in the upload: $(jq -c .agent_version "$up")"
jq -r '.transcript.gzip_base64' "$up" | base64 -d | gunzip > "$tmp/transcript.txt" || fail "the transcript is not gzip"
[[ "$(wc -l < "$tmp/transcript.txt")" -eq 4 ]] || fail "the transcript is not the whole stream: $(wc -l < "$tmp/transcript.txt") lines"
grep -q '^not json' "$tmp/transcript.txt" || fail "the transcript dropped a line"
jq -e '.type == "system"' <(head -n1 "$tmp/transcript.txt") >/dev/null || fail "the transcript does not start with the init line"
jq -e 'has("abort") | not' "$up" >/dev/null || fail "an upload has an abort"
jq -e '.tests | has("kernel.rs")' "$up" >/dev/null || fail "tests not uploaded"
jq -e '[.fixtures[] | select(.foreign == false) | .news_id + ":" + .lang] | sort == ["id-1:en","id-2:en","id-3:sv"]' "$up" >/dev/null || fail "previous reports not uploaded as fixtures: $(jq -c '[.fixtures[]|{news_id,lang,foreign}]' "$up")"
jq -e '[.fixtures[] | select(.foreign == true)] | length == 1 and .[0].news_id == "other-9" and .[0].lang == "en"' "$up" >/dev/null || fail "foreign fixture wrong"
jq -e '.fixtures[] | select(.news_id == "id-1") | .text == "Acme: Interim report\n\nNet sales were 5 (4).\n"' "$up" >/dev/null || fail "fixture text is not exact (title, blank line, text)"
grep -q "previous reports not found in the feed: gone" "$tmp/out-ok.log" || fail "a missing report was not reported"

echo "== the profile reaches the agent in input.json as it was given, and a run without one works"
jq -e '.profile.as_of == "2026-08-18T19:00:00Z"
       and .profile.sections.watched_kpis.kpis.source_name == "annual report"
       and .profile.sections.watched_kpis.kpis.value[0].name == "order intake"
       and .profile.derived.upcoming_events == []' "$tmp/work-ok/input.json" >/dev/null \
  || fail "the profile did not reach input.json: $(jq -c '.profile' "$tmp/work-ok/input.json")"
input_with_profile="$input"
input="$(jq -c 'del(.profile)' <<<"$input")"
run_entrypoint ok || { cat "$tmp/out-ok.log" >&2; fail "entrypoint failed for a company without a profile"; }
jq -e 'has("profile") | not' "$tmp/work-ok/input.json" >/dev/null || fail "a profile appeared from nowhere"
jq -e '.kernel.lookup == "skeleton"' "$tmp/uploads/0.json" >/dev/null || fail "no kernel was uploaded without a profile"
input="$input_with_profile"
run_entrypoint ok || { cat "$tmp/out-ok.log" >&2; fail "entrypoint failed after restoring the profile"; }

echo "== an image without an agent version uploads none (the analyst stores unknown)"
AGENT_VERSION_FOR_TEST="" run_entrypoint ok || { cat "$tmp/out-ok.log" >&2; fail "entrypoint failed without an agent version"; }
jq -e 'has("agent_version") | not' "$tmp/uploads/0.json" >/dev/null || fail "an empty agent version was uploaded"
run_entrypoint ok || { cat "$tmp/out-ok.log" >&2; fail "entrypoint failed after restoring the agent version"; }

echo "== a live run's prompt has no test section"
prompt="$tmp/work-ok/prompt-seen.txt"
[[ -s "$prompt" ]] || fail "the fake claude did not record the prompt"
grep -q "TEST MODE" "$prompt" && fail "a live prompt carries the test section"
grep -q "test-mode" "$prompt" && fail "a live prompt carries the test markers"
grep -q "You are preparing a kernel for ONE upcoming company report" "$prompt" || fail "the live prompt is missing"
grep -q '"already_released"' "$prompt" || fail "the live prompt lost its already_released rule"
jq -e '[.fixtures[] | select(.foreign == true)] | .[0].news_id == "other-9"' "$up" >/dev/null || fail "a live run takes the first foreign report"

echo "== a test run: cutoff in the prompt, no already_released abort, a foreign report from before the cutoff"
TEST_CUTOFF_FOR_TEST=2026-08-18T19:00:00Z run_entrypoint ok || { cat "$tmp/out-ok.log" >&2; fail "entrypoint failed in test mode"; }
up="$tmp/uploads/0.json"
prompt="$tmp/work-ok/prompt-seen.txt"
grep -q 'Today is \*\*2026-08-18T19:00:00Z\*\*' "$prompt" || fail "the cutoff is not the date the agent is told"
grep -q 'due at \*\*2026-08-19T07:00:00Z\*\*' "$prompt" || fail "the report's publish time is not in the prompt"
grep -q 'Do not use, read or cite anything published after 2026-08-18T19:00:00Z' "$prompt" || fail "the look-ahead rule is not in the prompt"
grep -q 'Never write `{"abort":"already_released"}`' "$prompt" || fail "the prompt does not switch the already_released abort off"
grep -q '{{' "$prompt" && fail "a placeholder was left in the prompt"
grep -q 'test-mode:' "$prompt" && fail "a test marker was left in the prompt"
grep -q "test mode: the cutoff is 2026-08-18T19:00:00Z" "$tmp/out-ok.log" || fail "the test mode was not logged"
jq -e '[.fixtures[] | select(.foreign == true)] | length == 1 and .[0].news_id == "other-old"' "$up" >/dev/null || fail "the foreign report is not one published before the cutoff: $(jq -c '[.fixtures[]|select(.foreign)|.news_id]' "$up")"
jq -e '[.fixtures[] | select(.foreign == false) | .news_id] | sort == ["id-1","id-2","id-3"]' "$up" >/dev/null || fail "the previous reports were not downloaded in test mode"

echo "== a malformed cutoff fails the Job before anything runs"
if TEST_CUTOFF_FOR_TEST=yesterday run_entrypoint ok; then fail "expected a failure for a bad cutoff"; fi
grep -q "PREP_TEST_CUTOFF must look like" "$tmp/out-ok.log" || fail "the bad cutoff was not explained"

echo "== an abort is uploaded as it is"
run_entrypoint abort || { cat "$tmp/out-abort.log" >&2; fail "entrypoint failed on abort"; }
up="$tmp/uploads/0.json"
jq -e '.abort == "already_released"' "$up" >/dev/null || fail "abort body wrong: $(jq -c 'del(.transcript)' "$up")"
jq -e '.stats | .cpu_seconds == 812.5 and .memory_peak_bytes == 2147483648 and .turns == 7 and .model == "claude-opus-5-6-fake"' "$up" >/dev/null || fail "the abort has no stats: $(jq -c .stats "$up")"
jq -e '.stats.build_seconds == null and (.stats.fetch_seconds | type == "number")' "$up" >/dev/null || fail "an abort built nothing, so it has no build time: $(jq -c .stats "$up")"
jq -e '.transcript.truncated == false and (.transcript.gzip_base64 | length > 10)' "$up" >/dev/null || fail "the abort has no transcript"
jq -e 'keys | sort == ["abort", "stats", "transcript"]' "$up" >/dev/null || fail "unexpected abort keys: $(jq -c keys "$up")"

echo "== a cgroup without memory.peak (or without any file) gives nulls, not a failure"
CGROUP_FOR_TEST="$tmp/cg-nomem" run_entrypoint abort || { cat "$tmp/out-abort.log" >&2; fail "entrypoint failed without memory.peak"; }
jq -e '.stats | .cpu_seconds == 812.5 and .memory_peak_bytes == null' "$tmp/uploads/0.json" >/dev/null || fail "memory.peak absent should be null: $(jq -c .stats "$tmp/uploads/0.json")"
CGROUP_FOR_TEST="$tmp/cg-none" run_entrypoint abort || { cat "$tmp/out-abort.log" >&2; fail "entrypoint failed without a cgroup"; }
jq -e '.stats | .cpu_seconds == null and .memory_peak_bytes == null and .turns == 7' "$tmp/uploads/0.json" >/dev/null || fail "no cgroup should give null resources: $(jq -c .stats "$tmp/uploads/0.json")"

echo "== a transcript over the cap is cut at a whole line and marked truncated"
TRANSCRIPT_CAP=30000 run_entrypoint big || { cat "$tmp/out-big.log" >&2; fail "entrypoint failed with a long stream"; }
up="$tmp/uploads/0.json"
jq -e '.transcript.truncated == true' "$up" >/dev/null || fail "a long stream was not marked truncated"
[[ "$(jq -r '.transcript.gzip_base64' "$up" | base64 -d | wc -c)" -le 30000 ]] || fail "the truncated transcript is over the cap"
jq -r '.transcript.gzip_base64' "$up" | base64 -d | gunzip > "$tmp/cut.txt" || fail "the truncated transcript is not valid gzip"
[[ "$(wc -l < "$tmp/cut.txt")" -ge 2 && "$(wc -l < "$tmp/cut.txt")" -lt 300 ]] || fail "the cut is not a prefix of the stream: $(wc -l < "$tmp/cut.txt") lines"
[[ "$(tail -c1 "$tmp/cut.txt" | od -An -c | tr -d ' ')" == '\n' ]] || fail "the stream was cut inside a line"
jq -e '.stats.turns == 7' "$up" >/dev/null || fail "the result line must still give the stats when the transcript is cut"

echo "== a failing Claude Code fails the Job and uploads nothing"
if run_entrypoint fail; then fail "expected a failure"; fi
[[ -z "$(ls "$tmp/uploads")" ]] || fail "uploaded after a failure"

echo "== a missing subscription token fails the Job before anything runs"
if TOKEN_FOR_TEST= run_entrypoint ok; then fail "expected a failure without CLAUDE_CODE_OAUTH_TOKEN"; fi
grep -q "CLAUDE_CODE_OAUTH_TOKEN is not set" "$tmp/out-ok.log" || fail "the missing token was not explained: $(cat "$tmp/out-ok.log")"
[[ -z "$(ls "$tmp/uploads")" ]] || fail "uploaded without a token"
grep -q "starting Claude Code" "$tmp/out-ok.log" && fail "Claude Code ran without a token"

echo "== a run that ends on a usage limit is reported as rate_limited, then fails the Job"
for mode in rate_limited rate_limit_event; do
  if run_entrypoint "$mode"; then fail "$mode: expected the Job to fail"; fi
  up="$tmp/uploads/0.json"
  [[ -f "$up" ]] || { cat "$tmp/out-$mode.log" >&2; fail "$mode: nothing was reported"; }
  jq -e '.failure_reason == "rate_limited" and (.abort | length > 0) and .stats.turns == 3' "$up" >/dev/null || fail "$mode: wrong report: $(jq -c 'del(.transcript)' "$up")"
  jq -e '.transcript.gzip_base64 | length > 10' "$up" >/dev/null || fail "$mode: no transcript"
  if [[ "$mode" == rate_limit_event ]]; then
    jq -e '.rate_limit_resets_at == "2026-12-11T14:40:00Z"' "$up" >/dev/null || fail "$mode: the reset time was not reported: $(jq -c 'del(.transcript)' "$up")"
  else
    jq -e 'has("rate_limit_resets_at") | not' "$up" >/dev/null || fail "$mode: a reset time appeared from nowhere"
  fi
done

echo "== a failure whose model text only mentions a limit is an ordinary failure"
if run_entrypoint text_only_limit; then fail "expected a failure"; fi
[[ -z "$(ls "$tmp/uploads")" ]] || fail "a failure without Claude Code's error fields was reported as rate_limited"

echo "== a run with no kernel.json fails the Job"
if run_entrypoint nokernel; then fail "expected a failure"; fi
[[ -z "$(ls "$tmp/uploads")" ]] || fail "uploaded without a kernel"

echo "== a rejected upload fails the Job"
echo 422 > "$tmp/status"
if run_entrypoint ok; then fail "expected a failure on HTTP 422"; fi
grep -q "HTTP 422" "$tmp/out-ok.log" || fail "the rejection was not logged"

# ---- the profile flow (PROFILE_MODE=static)

profile_input="$(jq -n '{mode: "static",
   company: {ticker: "ACM", exchange_mic: "XSTO", name: "Acme", isin: "SE0000000001", mfn_slug: "acme", currency: "SEK",
             news_url: "https://mfn.se/all/a/acme"},
   languages: ["en", "sv"],
   reports: [{kind: "annual", news_id: "id-1", lang: "en"}, {kind: "interim", news_id: "id-3", lang: "sv"},
             {kind: "annual", news_id: "gone", lang: "en"}],
   current_profile: null, started_at: "2026-12-07T08:00:00Z"}')"

run_profile() {
  local mode="$1" work="$tmp/work-p-$1"
  rm -rf "$tmp/uploads"/* "$tmp/fake-args"; mkdir -p "$tmp/fake-args"
  env -i PATH="$PATH" HOME="$tmp/realhome" \
    VERDICT_DIR="$repo/verdict" WORK="$work" PROFILER_AGENT_SRC="$repo/infra/agents/profiler.md" \
    PROFILE_SCHEMA_SRC="$repo/analyst/profile/schema.json" \
    MFN_BASE="http://127.0.0.1:$port" CLAUDE_BIN="$tmp/fake-claude" FAKE_MODE="$mode" FAKE_ARGS_DIR="$tmp/fake-args" \
    CGROUP_DIR="$tmp/cg-full" ${PROFILE_ENV:-} \
    CLAUDE_CODE_OAUTH_TOKEN="${TOKEN_FOR_TEST-sk-ant-oat01-test}" PREP_UPLOAD_URL="http://127.0.0.1:$port/profiles" PREP_UPLOAD_TOKEN="secret-token" \
    PROFILE_MODE="${PROFILE_MODE_FOR_TEST:-static}" PROFILE_INPUT="${PROFILE_INPUT_FOR_TEST:-$profile_input}" \
    bash "$repo/verdict/prep/entrypoint.sh" > "$tmp/out-p-$mode.log" 2>&1
}

echo "== a profile run uploads the facts"
echo 201 > "$tmp/status"
run_profile profile_ok || { cat "$tmp/out-p-profile_ok.log" >&2; fail "entrypoint failed in the profile run"; }
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 1 ]] || fail "expected one profile upload"
up="$tmp/uploads/0.json"
[[ "$(cat "$tmp/uploads/0.auth")" == "Bearer secret-token" ]] || fail "wrong Authorization header on the profile upload"
jq -e 'keys | sort == ["facts", "stats", "transcript"]' "$up" >/dev/null || fail "unexpected profile upload keys: $(jq -c keys "$up")"
jq -e '.facts | length == 2 and .[0].section == "identity" and .[1].as_of == "2026-05-01"' "$up" >/dev/null || fail "facts not uploaded as written"
jq -e '.stats | .claude_code_version == "2.1.355" and .model == "claude-opus-5-6-fake" and .turns == 7 and .input_tokens == 1000 and .output_tokens == 250' "$up" >/dev/null || fail "profile stats wrong: $(jq -c .stats "$up")"
jq -e '.stats | .cpu_seconds == 812.5 and .memory_peak_bytes == 2147483648 and .build_seconds == null' "$up" >/dev/null || fail "profile resources wrong: $(jq -c .stats "$up")"
jq -e '.stats | (.wall_seconds, .fetch_seconds, .claude_seconds) | type == "number" and . >= 0' "$up" >/dev/null || fail "profile phases are not numbers: $(jq -c .stats "$up")"
jq -r '.transcript.gzip_base64' "$up" | base64 -d | gunzip > "$tmp/ptranscript.txt" || fail "the profile transcript is not gzip"
[[ "$(wc -l < "$tmp/ptranscript.txt")" -eq 4 ]] || fail "the profile transcript is not the whole stream"
args="$(cat "$tmp/fake-args/args-0.txt")"
for want in "--agent" "profiler" "--model" "opus" "--max-turns" "80" "--max-budget-usd" "10" "--permission-mode" "dontAsk" "--no-session-persistence" "stream-json" "Read,Write,Edit,Glob,Grep,WebSearch,WebFetch"; do
  grep -qxF -- "$want" <<<"$args" || fail "claude was not started with $want: $args"
done
grep -q "Bash" <<<"$args" && fail "a profile run was given a shell"
[[ "$(ls "$tmp/work-p-profile_ok/profile/reports" | sort | tr '\n' ' ')" == "annual__en__id-1.txt interim__sv__id-3.txt " ]] || fail "reports not downloaded: $(ls "$tmp/work-p-profile_ok/profile/reports")"
[[ "$(cat "$tmp/work-p-profile_ok/profile/reports/annual__en__id-1.txt")" == $'Acme: Interim report\n\nNet sales were 5 (4).' ]] || fail "report text is not exact"
grep -q "reports not found in the feed: gone" "$tmp/out-p-profile_ok.log" || fail "a missing report was not reported"
[[ ! -e "$tmp/work-p-profile_ok/kernel" ]] || fail "a profile run set up a kernel crate"

echo "== data requests the agent lists are forwarded, and only then"
run_profile profile_requests || { cat "$tmp/out-p-profile_requests.log" >&2; fail "entrypoint failed with data requests"; }
up="$tmp/uploads/0.json"
jq -e '.data_requests | length == 1 and .[0].source == "Reddit r/aktier (reddit.com)" and .[0].fields == ["shareholders/top_holders"]' "$up" >/dev/null || fail "data requests not forwarded: $(jq -c '.data_requests' "$up")"
jq -e 'keys | sort == ["data_requests", "facts", "stats", "transcript"]' "$up" >/dev/null || fail "unexpected keys with data requests: $(jq -c keys "$up")"
run_profile profile_ok || { cat "$tmp/out-p-profile_ok.log" >&2; fail "entrypoint failed without data requests"; }
jq -e 'has("data_requests") | not' "$tmp/uploads/0.json" >/dev/null || fail "an upload without requests carries an empty data_requests"
run_profile profile_abort_requests || { cat "$tmp/out-p-profile_abort_requests.log" >&2; fail "entrypoint failed on an abort with data requests"; }
jq -e '.abort == "no public sources" and (.data_requests | length) == 1 and (keys | sort == ["abort", "data_requests", "stats", "transcript"])' "$tmp/uploads/0.json" >/dev/null || fail "an abort does not carry its data requests: $(jq -c 'del(.transcript)' "$tmp/uploads/0.json")"
echo 201 > "$tmp/status"

echo "== the profile settings reach Claude Code"
PROFILE_ENV="PROFILE_MODEL=sonnet PROFILE_MAX_TURNS=30 PROFILE_MAX_BUDGET_USD=3.5" run_profile profile_ok || { cat "$tmp/out-p-profile_ok.log" >&2; fail "entrypoint failed with profile overrides"; }
args="$(cat "$tmp/fake-args/args-0.txt")"
for want in "sonnet" "30" "3.5"; do grep -qxF -- "$want" <<<"$args" || fail "override $want missing: $args"; done
jq -e '.stats.model == "claude-opus-5-6-fake"' "$tmp/uploads/0.json" >/dev/null || fail "the model of the init line is the model used"

echo "== a company without an MFN slug is profiled from the web alone"
PROFILE_INPUT_FOR_TEST="$(jq '.company.mfn_slug = null | .reports = []' <<<"$profile_input")" run_profile profile_ok || { cat "$tmp/out-p-profile_ok.log" >&2; fail "entrypoint failed without a slug"; }
[[ -z "$(ls "$tmp/work-p-profile_ok/profile/reports")" ]] || fail "reports were downloaded for a company without a slug"

echo "== a profile abort is uploaded as it is"
run_profile profile_abort || { cat "$tmp/out-p-profile_abort.log" >&2; fail "entrypoint failed on a profile abort"; }
up="$tmp/uploads/0.json"
jq -e '.abort == "no public sources" and (keys | sort == ["abort", "stats", "transcript"])' "$up" >/dev/null || fail "profile abort body wrong: $(jq -c 'del(.transcript)' "$up")"
jq -e '.stats.turns == 7' "$up" >/dev/null || fail "the profile abort has no stats"

echo "== a rejected upload is corrected once with the problems, then accepted"
printf '422\n201\n' > "$tmp/status"
run_profile profile_retry || { cat "$tmp/out-p-profile_retry.log" >&2; fail "entrypoint failed on the retry"; }
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 2 ]] || fail "expected two profile uploads"
first="$(ls "$tmp/uploads"/*.json | sort -V | head -n1)"
second="$(ls "$tmp/uploads"/*.json | sort -V | tail -n1)"
jq -e '.facts[0].key == "nope"' "$first" >/dev/null || fail "the first upload should carry the bad facts"
jq -e '.facts | length == 2 and .[0].key == "reporting_currency"' "$second" >/dev/null || fail "the second upload should carry the corrected facts"
jq -e '.stats.turns == 14 and .stats.input_tokens == 2000' "$second" >/dev/null || fail "the retry's stats should add both runs: $(jq -c .stats "$second")"
jq -r '.transcript.gzip_base64' "$second" | base64 -d | gunzip | wc -l | grep -qx 8 || fail "the transcript should hold both runs"
[[ "$(ls "$tmp/fake-args" | wc -l)" -eq 2 ]] || fail "Claude Code should have run twice"
grep -q "the facts were rejected" "$tmp/out-p-profile_retry.log" || fail "the rejection was not logged"

echo "== a second rejection fails the Job"
printf '422\n422\n' > "$tmp/status"
if run_profile profile_bad; then fail "expected a failure after two rejections"; fi
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 2 ]] || fail "expected exactly two uploads before failing"
[[ "$(ls "$tmp/fake-args" | wc -l)" -eq 2 ]] || fail "Claude Code should not run a third time"

echo "== an upload that is not a validation failure is not retried"
echo 500 > "$tmp/status"
if run_profile profile_ok; then fail "expected a failure on HTTP 500"; fi
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 1 ]] || fail "an HTTP 500 must not be retried"

echo "== a failing Claude Code, no facts, or a wrong mode fail the Job and upload nothing"
echo 201 > "$tmp/status"
if run_profile profile_fail; then fail "expected a failure when Claude Code fails"; fi
[[ -z "$(ls "$tmp/uploads")" ]] || fail "uploaded after a failing profile run"
if run_profile profile_nofacts; then fail "expected a failure without facts.json"; fi
[[ -z "$(ls "$tmp/uploads")" ]] || fail "uploaded without facts"
if PROFILE_MODE_FOR_TEST=weekly run_profile profile_ok; then fail "expected a failure for PROFILE_MODE=weekly"; fi
[[ -z "$(ls "$tmp/uploads")" ]] || fail "uploaded for an unsupported mode"

echo "== a profile run without the token fails before anything runs"
if TOKEN_FOR_TEST= run_profile profile_ok; then fail "expected a failure without CLAUDE_CODE_OAUTH_TOKEN"; fi
grep -q "CLAUDE_CODE_OAUTH_TOKEN is not set" "$tmp/out-p-profile_ok.log" || fail "the missing token was not explained"
[[ -z "$(ls "$tmp/fake-args")" && -z "$(ls "$tmp/uploads")" ]] || fail "a profile run went ahead without a token"

echo "== a profile run that ends on a usage limit is reported as rate_limited"
if run_profile profile_rate_limited; then fail "expected the profile Job to fail"; fi
jq -e '.failure_reason == "rate_limited" and (.abort | length > 0)' "$tmp/uploads/0.json" >/dev/null || fail "profile rate limit not reported: $(cat "$tmp/uploads/0.json" 2>/dev/null | jq -c 'del(.transcript)')"

dynamic_input="$(jq -n '{mode: "dynamic",
   company: {ticker: "ACM", exchange_mic: "XSTO", name: "Acme", isin: null, mfn_slug: "acme", currency: "SEK",
             news_url: "https://mfn.se/all/a/acme"},
   languages: ["en", "sv"], reports: [], section: null, since: "2026-11-01T00:00:00Z",
   current_profile: {board: {members: {value: [{person: "A", role: "Member"}], source_name: "Annual report",
                                       source_url: null, as_of: "2026-03-01T00:00:00Z"}}},
   announcements: [{news_id: "id-2", lang: "en", title: "Acme: Q1", published_at: "2026-11-20T08:00:00Z", url: "https://mfn.se/a/acme/id-2"},
                   {news_id: "id-3", lang: "sv", title: "Acme: Delårsrapport", published_at: "2026-11-18T08:00:00Z", url: "https://mfn.se/a/acme/id-3"},
                   {news_id: "id-4", lang: "en", title: "Acme: Long announcement", published_at: "2026-11-10T08:00:00Z", url: "https://mfn.se/a/acme/id-4"},
                   {news_id: "gone", lang: "en", title: "Gone", published_at: "2026-11-02T08:00:00Z", url: ""}],
   started_at: "2026-12-07T08:00:00Z"}')"

echo "== a dynamic run reads the announcements since the last refresh and uploads dynamic facts"
echo 201 > "$tmp/status"
PROFILE_MODE_FOR_TEST=dynamic PROFILE_INPUT_FOR_TEST="$dynamic_input" run_profile profile_ok || { cat "$tmp/out-p-profile_ok.log" >&2; fail "entrypoint failed in the dynamic run"; }
up="$tmp/uploads/0.json"
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 1 ]] || fail "expected one dynamic upload"
jq -e '.facts | length == 1 and .[0].section == "board" and .[0].key == "members" and .[0].as_of == "2026-05-01"' "$up" >/dev/null || fail "dynamic facts not uploaded as written: $(jq -c .facts "$up")"
jq -e 'keys | sort == ["facts", "stats", "transcript"]' "$up" >/dev/null || fail "unexpected dynamic upload keys"
ann="$tmp/work-p-profile_ok/profile/announcements"
[[ "$(ls "$ann" | sort | tr '\n' ' ')" == "en__id-2.txt en__id-4.txt sv__id-3.txt " ]] || fail "announcements not downloaded: $(ls "$ann")"
[[ "$(cat "$ann/en__id-2.txt")" == $'Acme: Q1\n\nNet sales were 3 (2).' ]] || fail "announcement text is not exact"
[[ "$(wc -m < "$ann/en__id-4.txt")" -lt 40100 ]] || fail "a long announcement was not cut: $(wc -m < "$ann/en__id-4.txt") characters"
[[ "$(wc -m < "$ann/en__id-4.txt")" -gt 39900 ]] || fail "a long announcement was cut too short"
grep -q "announcements not found in the feed: gone" "$tmp/out-p-profile_ok.log" || fail "a missing announcement was not reported"
[[ -e "$tmp/work-p-profile_ok/profile/schema.json" && "$(jq -r .mode "$tmp/work-p-profile_ok/profile/input.json")" == dynamic ]] || fail "the dynamic input was not written"
args="$(cat "$tmp/fake-args/args-0.txt")"
grep -q "Refresh the dynamic profile" <<<"$args" || fail "a dynamic run was not given the dynamic prompt"
grep -q "Bash" <<<"$args" && fail "a dynamic run was given a shell"

echo "== a dynamic run forwards the data requests its facts.json lists, like a static one"
echo 201 > "$tmp/status"
PROFILE_MODE_FOR_TEST=dynamic PROFILE_INPUT_FOR_TEST="$dynamic_input" run_profile profile_requests || { cat "$tmp/out-p-profile_requests.log" >&2; fail "entrypoint failed in a dynamic run with data requests"; }
up="$tmp/uploads/0.json"
jq -e '.facts[0].section == "board" and (.data_requests | length) == 1 and .data_requests[0].source == "Reddit r/aktier (reddit.com)"' "$up" >/dev/null || fail "a dynamic run does not carry its data requests: $(jq -c '{facts, data_requests}' "$up")"
jq -e 'keys | sort == ["data_requests", "facts", "stats", "transcript"]' "$up" >/dev/null || fail "unexpected keys in a dynamic upload with data requests: $(jq -c keys "$up")"
PROFILE_ENV="PROFILE_SECTION=board" PROFILE_MODE_FOR_TEST=section PROFILE_INPUT_FOR_TEST="$(jq '.mode = "section" | .section = "board"' <<<"$dynamic_input")" run_profile profile_requests || { cat "$tmp/out-p-profile_requests.log" >&2; fail "entrypoint failed in a section run with data requests"; }
jq -e '(.data_requests | length) == 1' "$tmp/uploads/0.json" >/dev/null || fail "a section run does not carry its data requests"
PROFILE_MODE_FOR_TEST=dynamic PROFILE_INPUT_FOR_TEST="$dynamic_input" run_profile profile_abort_requests || { cat "$tmp/out-p-profile_abort_requests.log" >&2; fail "entrypoint failed on a dynamic abort with data requests"; }
jq -e '.abort == "no public sources" and (.data_requests | length) == 1' "$tmp/uploads/0.json" >/dev/null || fail "a dynamic abort does not carry its data requests"

echo "== a section run is the same flow with PROFILE_SECTION, and needs it"
PROFILE_ENV="PROFILE_SECTION=board" PROFILE_MODE_FOR_TEST=section PROFILE_INPUT_FOR_TEST="$(jq '.mode = "section" | .section = "board"' <<<"$dynamic_input")" run_profile profile_ok || { cat "$tmp/out-p-profile_ok.log" >&2; fail "entrypoint failed in the section run"; }
grep -q "profile section board" "$tmp/out-p-profile_ok.log" || fail "the section was not logged"
jq -e '.facts[0].section == "board"' "$tmp/uploads/0.json" >/dev/null || fail "section facts not uploaded"
for bad in "" "PROFILE_SECTION=Board;rm" "PROFILE_SECTION=../x"; do
  if PROFILE_ENV="$bad" PROFILE_MODE_FOR_TEST=section PROFILE_INPUT_FOR_TEST="$dynamic_input" run_profile profile_ok; then fail "expected a failure for a section run with '$bad'"; fi
done
[[ -z "$(ls "$tmp/uploads")" ]] || fail "uploaded for a section run without a valid section"

echo "== a dynamic run is corrected once like a static one"
printf '422\n201\n' > "$tmp/status"
PROFILE_MODE_FOR_TEST=dynamic PROFILE_INPUT_FOR_TEST="$dynamic_input" run_profile profile_retry || { cat "$tmp/out-p-profile_retry.log" >&2; fail "entrypoint failed on the dynamic retry"; }
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 2 ]] || fail "expected two dynamic uploads"
grep -q "Refresh the dynamic profile" "$tmp/fake-args/args-1.txt" || fail "the correction run lost the dynamic prompt"
echo 201 > "$tmp/status"

# ---- the order-limit flow (ORDER_LIMITS_INPUT set)

order_input="$(jq -n '{mode: "order_limits", run_id: 9, trigger: "enabled", now: "2026-12-07T08:00:00Z",
   company: {ticker: "ACM", exchange_mic: "XSTO", name: "Acme", mfn_slug: "acme", isin: null, currency: "SEK"},
   history: {as_of: "2026-12-07T08:00:00Z", rows: [{news_id: "o1", title: "Acme wins order worth 50 MSEK", kind: "firm",
             value: {amount: "50000000", currency: "SEK"}, move_pct: "4.2"}], rows_left_out: 0, exclusions: {}, not_orders: 3},
   current: {state: "no_limits", active: null, latest_version: null, latest_check: null},
   checks: {min_past_orders: 5}, profile: null,
   reports: [{kind: "annual", news_id: "id-1", lang: "en"}, {kind: "annual", news_id: "gone", lang: "en"}],
   uploads_allowed: 3}')"

run_orders() {
  local mode="$1" work="$tmp/work-o-$1"
  rm -rf "$tmp/uploads"/* "$tmp/fake-args"; mkdir -p "$tmp/fake-args"
  env -i PATH="$PATH" HOME="$tmp/realhome" \
    VERDICT_DIR="$repo/verdict" WORK="$work" ORDER_AGENT_SRC="$repo/infra/agents/order-limits.md" \
    MFN_BASE="http://127.0.0.1:$port" CLAUDE_BIN="$tmp/fake-claude" FAKE_MODE="$mode" FAKE_ARGS_DIR="$tmp/fake-args" \
    CGROUP_DIR="$tmp/cg-full" ${ORDER_ENV:-} \
    CLAUDE_CODE_OAUTH_TOKEN="sk-ant-oat01-test" PREP_UPLOAD_URL="http://127.0.0.1:$port/order-limits" PREP_UPLOAD_TOKEN="secret-token" \
    ORDER_LIMITS_INPUT="${ORDER_INPUT_FOR_TEST:-$order_input}" \
    bash "$repo/verdict/prep/entrypoint.sh" > "$tmp/out-o-$mode.log" 2>&1
}

echo "== an order-limit run uploads the limits with its numbers"
echo 201 > "$tmp/status"
run_orders orders_ok || { cat "$tmp/out-o-orders_ok.log" >&2; fail "entrypoint failed in the order-limit run"; }
up="$tmp/uploads/0.json"
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 1 ]] || fail "expected one order-limit upload"
[[ "$(cat "$tmp/uploads/0.auth")" == "Bearer secret-token" ]] || fail "wrong Authorization header on the order-limit upload"
jq -e 'keys | sort == ["limits", "stats", "transcript"]' "$up" >/dev/null || fail "unexpected order-limit upload keys: $(jq -c keys "$up")"
jq -e '.limits.min_firm_value == "40000000" and .limits.sources == ["reports/annual__en__id-1.txt"]' "$up" >/dev/null || fail "limits not uploaded as written: $(jq -c .limits "$up")"
jq -e '.stats | .model == "claude-opus-5-6-fake" and .turns == 5 and .build_seconds == null' "$up" >/dev/null || fail "order-limit stats wrong: $(jq -c .stats "$up")"
args="$(cat "$tmp/fake-args/args-0.txt")"
for want in "--agent" "order-limits" "--model" "opus" "--max-turns" "60" "--max-budget-usd" "5" "--permission-mode" "dontAsk" "--no-session-persistence"; do
  grep -qxF -- "$want" <<<"$args" || grep -qF -- "$want" <<<"$args" || fail "order-limit run is missing $want"
done
grep -qxF -- "Read,Write,Edit,Glob,Grep,WebSearch,WebFetch" <<<"$args" || fail "order-limit run's --allowedTools is not the one-value list: $args"
grep -q "Bash" <<<"$args" && fail "an order-limit run was given a shell"
grep -q "fitting a limit tightly\|Do not fit a limit tightly" <<<"$args" || fail "the order-limit prompt was not given"
[[ "$(ls "$tmp/work-o-orders_ok/orders/reports")" == "annual__en__id-1.txt" ]] || fail "reports not downloaded: $(ls "$tmp/work-o-orders_ok/orders/reports")"
grep -q "reports not found in the feed: gone" "$tmp/out-o-orders_ok.log" || fail "a missing report was not reported"
[[ ! -e "$tmp/work-o-orders_ok/kernel" && ! -e "$tmp/work-o-orders_ok/profile" ]] || fail "an order-limit run set up another workspace"

echo "== the order-limit settings reach Claude Code"
ORDER_ENV="ORDER_LIMITS_MODEL=sonnet ORDER_LIMITS_MAX_TURNS=20 ORDER_LIMITS_MAX_BUDGET_USD=2.5" run_orders orders_ok || fail "entrypoint failed with order-limit overrides"
args="$(cat "$tmp/fake-args/args-0.txt")"
for want in sonnet 20 2.5; do grep -qxF -- "$want" <<<"$args" || fail "override $want did not reach Claude Code"; done

echo "== no limits and an abort are uploaded as they are"
run_orders orders_none || { cat "$tmp/out-o-orders_none.log" >&2; fail "entrypoint failed on no limits"; }
jq -e '.no_limits == "orders of every size moved both ways" and (keys | sort == ["no_limits", "stats", "transcript"])' "$tmp/uploads/0.json" >/dev/null || fail "no-limits body wrong: $(jq -c 'del(.transcript)' "$tmp/uploads/0.json")"
run_orders orders_abort || { cat "$tmp/out-o-orders_abort.log" >&2; fail "entrypoint failed on an order-limit abort"; }
jq -e '.abort == "the input is empty" and (keys | sort == ["abort", "stats", "transcript"])' "$tmp/uploads/0.json" >/dev/null || fail "order-limit abort body wrong"

echo "== failed checks are fed back and the corrected limits uploaded"
printf '422:failed_checks\n201\n' > "$tmp/status"
run_orders orders_retry || { cat "$tmp/out-o-orders_retry.log" >&2; fail "entrypoint failed on the order-limit retry"; }
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 2 ]] || fail "expected two order-limit uploads"
second="$(ls "$tmp/uploads"/*.json | sort -V | tail -n1)"
jq -e '.limits.min_firm_value == "1000"' "$tmp/uploads/0.json" >/dev/null || fail "the first upload should carry the first limits"
jq -e '.limits.min_firm_value == "40000000" and .stats.turns == 10' "$second" >/dev/null || fail "the second upload should carry the corrected limits and both runs' turns: $(jq -c 'del(.transcript)' "$second")"

args="$(cat "$tmp/fake-args/args-1.txt")"
grep -qxF -- "4.8" <<<"$args" && grep -qxF -- "55" <<<"$args" || fail "a correction should get the budget and turns the first run left: $(tr '\n' ' ' <<<"$args" | head -c 400)"

echo "== a correction needs budget left in the Job"
printf '422:failed_checks\n201\n' > "$tmp/status"
if ORDER_ENV="ORDER_LIMITS_MAX_BUDGET_USD=0.22" run_orders orders_retry; then fail "expected a failure with the budget used up"; fi
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 1 && "$(ls "$tmp/fake-args" | wc -l)" -eq 1 ]] || fail "no correction run without budget"
grep -q "budget is used up" "$tmp/out-o-orders_retry.log" || fail "the used-up budget was not explained"

echo "== the agent may answer failed checks with no limits"
printf '422:failed_checks\n201\n' > "$tmp/status"
run_orders orders_give_up || { cat "$tmp/out-o-orders_give_up.log" >&2; fail "entrypoint failed when the agent gave up"; }
jq -e 'has("no_limits") and (has("limits") | not)' "$(ls "$tmp/uploads"/*.json | sort -V | tail -n1)" >/dev/null || fail "the second upload should be no limits"

echo "== the analyst's last failed upload ends the run without another Claude Code run"
printf '422:failed_checks\n422:rejected\n' > "$tmp/status"
run_orders orders_ok || { cat "$tmp/out-o-orders_ok.log" >&2; fail "a rejected run should end the Job cleanly"; }
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 2 && "$(ls "$tmp/fake-args" | wc -l)" -eq 2 ]] || fail "expected two runs and two uploads before the rejection"
grep -q "the run is rejected" "$tmp/out-o-orders_ok.log" || fail "the rejection was not logged"

echo "== an answer the analyst cannot read gets one more run; other errors fail"
printf '400\n201\n' > "$tmp/status"
run_orders orders_ok || fail "entrypoint failed after a 400"
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 2 ]] || fail "expected a second upload after a 400"
grep -q "limits.colour" "$tmp/fake-args/args-1.txt" || fail "the unknown fields were not fed back"
echo 409 > "$tmp/status"
if run_orders orders_ok; then fail "expected a failure on HTTP 409"; fi
[[ "$(ls "$tmp/uploads"/*.json | wc -l)" -eq 1 ]] || fail "an HTTP 409 must not be retried"

echo "== no answer, a usage limit, or a broken input fail the Job"
echo 201 > "$tmp/status"
if run_orders orders_nothing; then fail "expected a failure without an answer file"; fi
[[ -z "$(ls "$tmp/uploads")" ]] || fail "uploaded without an answer"
if run_orders orders_rate_limited; then fail "expected the order-limit Job to fail on a usage limit"; fi
jq -e '.failure_reason == "rate_limited"' "$tmp/uploads/0.json" >/dev/null || fail "order-limit rate limit not reported"
if ORDER_INPUT_FOR_TEST='{"mode":"static"}' run_orders orders_ok; then fail "expected a failure for an input that is not an order input"; fi
[[ -z "$(ls "$tmp/uploads")" ]] || fail "uploaded for a broken order input"

echo "All entrypoint checks passed."
