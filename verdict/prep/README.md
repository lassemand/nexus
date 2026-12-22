# Kernel preparation

What runs in the Kubernetes Job that prepares a kernel for one upcoming report. The image is
`infra/Dockerfile.analyst-prep`, released by `.github/workflows/release-analyst-prep.yml` as
`nexus-analyst-prep` (tags `analyst-prep-v*`). The service that starts the Job and checks what it
uploads is `analyst` (`analyst/`).

| File | What it is |
|---|---|
| `entrypoint.sh` | The Job's entrypoint: sets up `/work`, downloads the reports, runs Claude Code, builds, uploads. With `PROFILE_MODE` set it runs `profile.sh` instead. |
| `common.sh` | What both flows share: timing, logging, Claude Code's result, the Job's own numbers, the transcript, the upload. |
| `profile.sh` | The profile flow (`PROFILE_MODE=static`), see "The profile flow". |
| `workspace.sh` | The workspace and cargo setup, shared with `smoke.sh`. |
| `PROFILE_DYNAMIC.md` | The task of a dynamic or section run (`PROFILE_MODE=dynamic` or `section`). |
| `PROFILE.md` | The task of a static profile run. Its system prompt is the profiler agent guide (`infra/agents/profiler.md`, installed as agent `profiler`). |
| `PROMPT.md` | The task Claude Code is given. Its system prompt is the analyst agent guide (`infra/agents/analyst.md`, installed as agent `analyst`). |
| `smoke.sh` | Checks the image from the inside, no real token needed (a fake one is refused by the API, so nothing is spent). |
| `test_entrypoint.sh` | Tests `entrypoint.sh` with a fake `claude` and a local MFN/upload server. Runs in CI. |

## Credential: the Claude subscription token

The Job runs Claude Code on the analyst's Claude subscription: the launcher gives it
`CLAUDE_CODE_OAUTH_TOKEN` (a `claude setup-token` token, from the Secret `analyst-prep-secret`) and never
`ANTHROPIC_API_KEY`, which Claude Code would prefer and bill on the API. Claude Code reads the variable
itself; the entrypoint only checks that it is set and fails at once with a clear message when it is not,
before anything is downloaded or run (static, dynamic and section profile runs too). Storing and rotating
the token: the analyst chart README, "Claude subscription token".

**Usage limits.** When Claude Code fails (non-zero exit, or `is_error` in its result) on a usage or rate
limit, the Job posts an abort with a machine-readable reason instead of failing silently:

```json
{"abort": "Claude Code hit a usage or rate limit of the Claude subscription",
 "failure_reason": "rate_limited", "stats": {...}, "transcript": {...}}
```

and then exits non-zero. Only Claude Code's own error fields count, never the model's text: the `result`
line's `api_error_status` 429, an `assistant` line with `error: "rate_limit"` (or `api_error_status` 429),
or a `rate_limit_event` line whose `rate_limit_info.status` is `rejected` (`claude_failure_reason` in
`common.sh`). The analyst records the run as failed with `failure_reason = 'rate_limited'` and retries it by
the usual rules; there is no fallback credential.

**Budgets.** `--max-budget-usd` stays (`PREP_MAX_BUDGET_USD`, 15; `PROFILE_MAX_BUDGET_USD`, 10, set per kind
by the analyst): nothing is billed on a subscription, so it caps how much work one run may do, in Claude
Code's own cost estimate. Claude Code 2.1.285 checks it against that estimate whatever the credential (read
from the client; a live run on the token is still to confirm it). Should it not hold, `--max-turns` and the
Job's deadline are the cap.

## What the entrypoint does

1. Copies the SDK and the template (`verdict/template`) to `/work/sdk` and `/work/kernel`, and the
   pre-built target directory to `/work/target`. `HOME`, `CARGO_HOME` and `CARGO_TARGET_DIR` all point
   into `/work`, the only writable path; cargo builds offline from the vendored crates.
2. Writes `PREP_INPUT` to `/work/input.json`.
3. Downloads the exact text of each previous report and of one other company's report from MFN's JSON
   feeds into `/work/kernel/tests/fixtures/` (`<lang>__<news_id>.txt`, `foreign__<lang>__<news_id>.txt`),
   in the form the analyst's runtime will see: the title, a blank line, `content.text`. The model never
   copies a fixture (a page fetched by `WebFetch` is a summary, not the text).
4. Runs Claude Code non-interactively (flags below) with the prompt in `PROMPT.md`.
5. Builds the kernel once more, and POSTs the result to `PREP_UPLOAD_URL`, or POSTs `{"abort": "..."}`
   when the agent wrote `/work/abort.json`, or the rate-limited abort ("Credential") when Claude Code ended on a usage limit. All carry `stats` and `transcript` (below). It exits non-zero when Claude Code failed (also after the rate-limited abort), wrote no
   `kernel.json`, the kernel does not build or the upload is not answered with 2xx.

## Claude Code flags (pinned version 2.1.285)

```
claude -p "$(cat PROMPT.md)" --agent analyst --model opus --output-format stream-json --verbose \
  --max-turns 80 --max-budget-usd 15 --permission-mode dontAsk \
  --allowedTools Read Write Edit Glob Grep WebSearch WebFetch 'Bash(cargo *)' \
  --add-dir /work --no-session-persistence
```

* `--agent analyst` works non-interactively. It reads `~/.claude/agents/analyst.md` and refuses an
  unknown name locally (`--agent 'x' not found. Available agents: ...`), so no `--append-system-prompt`
  fallback is needed. `HOME` is `/work/home` at runtime and the entrypoint installs the guide there.
* `--output-format stream-json` prints one JSON object per line: a `system` `init` line (the model and
  `claude_code_version`), the conversation, and a final `result` line (`num_turns`, `usage`,
  `total_cost_usd`). `-p` with `stream-json` is refused without `--verbose` (checked on 2.1.285). The
  entrypoint keeps the whole stream as the transcript and reads the summary fields from the `result` line.
* `--max-turns` is not in `claude --help` for this version but is accepted (the run starts and the
  limit is not rejected). `--max-budget-usd` is documented; it caps the size of one run (see
  "Credential": on the subscription nothing is billed).
* `--permission-mode dontAsk` denies every tool that is not in `--allowedTools` instead of waiting for
  an answer nobody can give. `Bash(cargo *)` is the only command allowed.

## Test mode (`PREP_TEST_CUTOFF`)

A test run (`analyst/README.md`, "Test runs") sets `PREP_TEST_CUTOFF` to an RFC 3339 instant in UTC
(`2026-11-09T06:00:00Z`; anything else fails the Job at once). The entrypoint then:

* appends the prompt's test section (between the `test-mode` markers of `PROMPT.md`, which a live Job
  strips) with the cutoff as the date the agent is told it is and `report.expected_at` as when the report
  is due; the section forbids using anything dated after the cutoff and the `already_released` abort;
* pages the company's feed up to `FEED_PAGES` (40 instead of 6) so reports from before the cutoff are
  reached under the newer items;
* takes the foreign fixture from the first report in the Nordic interim stream published before the cutoff,
  paging back through it.

`PREP_INPUT` is then built as of the cutoff by the analyst: `prep_started_at` is the cutoff, the previous
reports and notes predate it, and the target report is not among them. The Job keeps `WebSearch` and
`WebFetch`; the analyst lists those calls from the transcript.

## `PREP_INPUT`

```json
{
  "company": {"ticker": "", "exchange_mic": "", "name": "", "mfn_slug": "", "currency": "", "news_url": "https://mfn.se/all/a/<slug>"},
  "report": {"kind": "interim|annual", "fiscal_period": null, "expected_at": "RFC 3339", "expected_time_known": true},
  "languages": ["en", "sv"],
  "previous_reports": [{"news_id": "", "lang": "", "title": "", "published_at": "RFC 3339", "url": ""}],
  "notes": [{"note_id": "", "author": "", "created_at": "RFC 3339", "fiscal_period": null, "text": ""}],
  "prep_started_at": "RFC 3339",
  "profile": {
    "as_of": "RFC 3339 (prep_started_at)",
    "sections": {"<section>": {"<key>": {"value": {}, "source_name": "", "source_url": "", "as_of": "RFC 3339"}}},
    "derived": {"upcoming_events": [], "insider_transactions": []}
  }
}
```

`previous_reports` are the company's 8 latest report releases published before `prep_started_at`.

`profile` is the company's profile (`analyst/README.md`, "Company profiles") **as of `prep_started_at`**: per
section and key the version known then, with its `value`, `source_name`, `source_url` and `as_of`, and the
`derived` sections as signal knew them then. For a live preparation that is the instant it started; for a
test run it is the cutoff, so no fact from after the report it replays can be in it. The field is absent for
a company with no stored fact yet (the preparation goes ahead without it and the analyst logs that) and when
the profile could not be read. The input travels in one environment variable, so it is kept under 120,000
bytes: when it would be larger, the analyst drops the `announcements_summary` section first, then the derived
`insider_transactions`, and only then the whole profile, and logs what it dropped.

The agent records the profile facts it relied on in `kernel.json` as `profile_facts_used:
[{"section", "key"}]`; the analyst stores it with the rest of `kernel.json` and does not check it.

## The upload

`POST $PREP_UPLOAD_URL`, `Authorization: Bearer $PREP_UPLOAD_TOKEN`, JSON:

```json
{
  "source": "contents of src/lib.rs",
  "tests": {"kernel.rs": "contents"},
  "wasm": "base64",
  "kernel": {"...": "the agent's kernel.json, schema in PROMPT.md"},
  "fixtures": [{"news_id": "", "lang": "", "foreign": false, "text": ""}],
  "transcript_summary": {"...": "Claude Code's final `result` line: cost, turns, duration"},
  "stats": {
    "claude_code_version": "2.1.285", "model": "claude-opus-5-5",
    "cpu_seconds": 812.5, "memory_peak_bytes": 2147483648,
    "wall_seconds": 1500.2, "fetch_seconds": 12.5, "claude_seconds": 1300.0, "build_seconds": 40.7,
    "turns": 61, "input_tokens": 12345, "output_tokens": 6789
  },
  "transcript": {"gzip_base64": "...", "truncated": false},
  "agent_version": "2026-12-20.a1b2c3d"
}
```

or `{"abort": "<reason>", "stats": {...}, "transcript": {...}}`, with `"failure_reason": "rate_limited"`
when Claude Code ended on a usage limit ("Credential").

`stats` is measured by the Job itself at the end of the run: CPU from its cgroup (v2) `cpu.stat`
`usage_usec`, peak memory from `memory.peak` (`null` when the file is absent), the wall time of the whole
Job and of three phases (fetching the reports, Claude Code, the final build; an abort has no build time),
and the turns and the `usage` input and output tokens of Claude Code's final `result` line (no dollar
cost). The model and version come from the stream's `init` line. `CGROUP_DIR` (default `/sys/fs/cgroup`)
points the entrypoint at another directory in tests. A Job that dies without uploading sends nothing, so
those columns stay empty.

`agent_version` (NEX-365) is the agent definition the kernel was written from: the commit date and short
hash of the newest commit that touched `infra/agents/analyst.md`, `verdict/prep/PROMPT.md`,
`verdict/template` or `verdict/sdk` (`scripts/release/analyst-agent-version.sh`). The release workflow
computes it from the full history (`fetch-depth: 0`), passes it as the build arg `AGENT_VERSION`, and the
image carries it as `ANALYST_AGENT_VERSION`; the smoke check compares the two. A release for anything else
(the profile or order-limit scripts, the toolchain) keeps the same value. The entrypoint leaves the field out
when the variable is empty (a local build without the arg sends `unknown`), and the analyst stores an upload
without one, or with a value that is not a version, as `unknown`, never rejecting it. With the analyst's
`KERNEL_INPUT_VERSION` it makes the model version `<agent_version>/i<input_version>` every kernel, test run
and decision records (`docs/guides/analyst.md`, "Model versions").

`transcript` is the whole `stream-json` output, gzip-compressed and base64 encoded. It is capped at
8 MiB of gzip (`PREP_TRANSCRIPT_MAX_BYTES`): a longer stream is cut after the last whole line that
fits, and `truncated` is `true`. The analyst stores it in `prep_transcripts` and deletes it with the
kernel's code (`analyst/README.md`, "Code retention").

The kernel exports `memory`, `verdict_input`, `verdict_run`, `verdict_find` and
`verdict_decide` (`export_kernel!(crate::find, crate::decide)` in `verdict-sdk`). `kernel.json`
declares its `metrics`, the values it read by hand from each fixture, and `decision_cases`
(invented metrics and the decision the rule gives, at least one `buy`, `no_buy` and `abstain`).

The analyst (`analyst/src/api.rs`, validator `analyst/src/acceptance.rs`) answers:

| Status | When |
|---|---|
| 201 `{"status":"accepted","kernel_id","version"}` | Every check passed; the kernel is stored, loaded and the run succeeded. |
| 422 `{"status":"rejected","kernel_id","version","failures":[...]}` | A check failed (`load`, `declared`, `roles`, `mechanism`, `expectation`, `lookahead`, `find`, `undeclared_key`, `foreign`, `decide`, `drivers`, `consistency`); the kernel is kept as `rejected` and the scheduler retries. Each failure has `check`, `subject` (fixture `lang:news_id` or `case N`), `key`, `expected`, `got`, `detail`. |
| 200 `{"status":"aborted"}` | An abort: the run fails with the reason and is retried; `already_released` cancels the target instead. |
| 401 | No bearer token, or one that belongs to no run. |
| 409 | The run is no longer running (timed out, already uploaded): one upload per run. |
| 413 | The body is over 32 MiB (a 8 MiB module and an 8 MiB transcript, both base64 encoded, fit). |
| 400 | Not JSON, not an upload, or `wasm` is not base64. |

The checks are listed in `infra/agents/analyst.md` ("What gets a kernel rejected") and
`PROMPT.md`. The entrypoint exits non-zero on anything but 2xx.

## The profile flow

The same image builds a company's **static profile** when `PROFILE_MODE=static` is set, and refreshes its
**dynamic profile** with `PROFILE_MODE=dynamic`, or one dynamic section with `PROFILE_MODE=section` and
`PROFILE_SECTION` (the analyst's profile launcher sets them; `analyst/README.md`, "Static profile runs" and
"Dynamic profile refreshes"). The kernel crate, the SDK, cargo and
the pre-built target are not used: `/work/profile` is the working directory and `HOME` is `/work/home`.

1. `PROFILE_INPUT` is written to `/work/profile/input.json`, and the profile schema
   (`analyst/profile/schema.json`, installed at `/verdict/profile/schema.json`) to `schema.json`.
2. The releases named in the input are downloaded from MFN's feed: for a static run the newest annual and
   interim reports named in `reports`, into `reports/<kind>__<lang>__<news_id>.txt`, as for a preparation; for
   a dynamic or section run the `announcements` since the last refresh, into
   `announcements/<lang>__<news_id>.txt`, each cut after 40000 characters (up to `PROFILE_FEED_PAGES`, 15,
   pages of the feed are read). A company without a slug has none.
3. Claude Code runs with the prompt `PROFILE.md` (`PROFILE_DYNAMIC.md` for a dynamic or section run) and
   `--agent profiler`:

```
claude -p "$(cat PROFILE.md)" --agent profiler --model "$PROFILE_MODEL" --output-format stream-json --verbose \
  --max-turns "$PROFILE_MAX_TURNS" --max-budget-usd "$PROFILE_MAX_BUDGET_USD" --permission-mode dontAsk \
  --allowedTools Read Write Edit Glob Grep WebSearch WebFetch --add-dir /work --no-session-persistence
```

   There is no shell and no `cargo`. The agent writes `facts.json` (`{"facts": [...]}`) or `abort.json`
   (`{"abort": "<reason>"}`).
4. `POST $PREP_UPLOAD_URL` (the analyst's `/profiles`) with `{"facts", "stats", "transcript"}` (the
   `stats` and `transcript` as for a kernel, without a build time), or `{"abort", "stats", "transcript"}`.
   The analyst validates the facts against the schema. On **422** (`{"status": "rejected", "problems":
   [{"path", "problem"}]}`) the agent runs once more with the problems in its prompt, the stats add both
   runs up (turns, tokens, Claude Code seconds) and the transcript holds both, and the corrected facts
   are uploaded; a second rejection, or any other status but 2xx, fails the Job.

Settings: `PROFILE_MODEL` (`opus`), `PROFILE_MAX_TURNS` (80), `PROFILE_MAX_BUDGET_USD` (10, per Claude
Code run); the analyst sets them per kind (`PROFILE_STATIC_*`, `PROFILE_DYNAMIC_*`). `PROFILE_INPUT`:

```json
{
  "mode": "static",
  "company": {"ticker": "", "exchange_mic": "", "name": "", "isin": null, "mfn_slug": null, "currency": "", "news_url": null},
  "languages": ["en", "sv"],
  "reports": [{"kind": "annual|interim", "news_id": "", "lang": "", "title": "", "published_at": "RFC 3339", "url": ""}],
  "current_profile": {"<section>": {"<key>": {"value": null, "source_name": "", "source_url": null, "as_of": null}}},
  "section": null,
  "since": null,
  "announcements": [],
  "started_at": "RFC 3339"
}
```

`current_profile` is `null` for a company without facts; with one, the agent refreshes it. `mode` is
`static`, `dynamic` or `section`. A static run has `reports`; a dynamic or section run has none and instead
`since` (RFC 3339, when the profile was last refreshed) and `announcements`
(`{"news_id", "lang", "title", "published_at", "url"}`, newest first); a section run also has `section`.
A dynamic run uploads facts for the dynamic sections, a section run for its section only; a fact that did not
change is sent again with its original `as_of` and stores nothing.

| Status of `POST /profiles` | When |
|---|---|
| 201 `{"status":"stored","stored","unchanged"}` | The facts match the schema; they are stored and the run succeeded. |
| 422 `{"status":"rejected","problems":[...]}` | Unknown section or key, a section the run may not upload (derived, or not static), a wrong shape, a missing `as_of` on a dated key, an `as_of` in the future. Nothing is stored and the run stays running. |
| 200 `{"status":"aborted"}` | An abort: the run fails with the reason. |
| 401, 409, 413, 400 | As for `POST /kernels`. |

## The order-limit flow

With `ORDER_LIMITS_INPUT` set the same image proposes one company's **order limits** (NEX-350,
`order_limits.sh`; `analyst/README.md`, "Order-limit runs"). Like the profile flow it needs no kernel crate,
SDK, cargo or pre-built target: `/work/orders` is the working directory and `HOME` is `/work/home`, with the
agent `order-limits` (`infra/agents/order-limits.md`) installed.

1. `ORDER_LIMITS_INPUT` is written to `/work/orders/input.json`.
2. The reports named in `reports` are downloaded from MFN's feed into `reports/<kind>__<lang>__<news_id>.txt`,
   as for a static profile. The past order announcements are only in the input (title, the parser's reading,
   the moves), as data.
3. Claude Code runs with the prompt `ORDER_LIMITS.md` and `--agent order-limits` (the same flags as the
   profile flow, with `ORDER_LIMITS_MODEL`, `ORDER_LIMITS_MAX_TURNS`, `ORDER_LIMITS_MAX_BUDGET_USD`; no shell,
   web access kept). The agent writes `limits.json` (`{"limits": {...}}`), `no_limits.json`
   (`{"no_limits": "<reason>"}`) or `abort.json`.
4. `POST $PREP_UPLOAD_URL` (the analyst's `/order-limits`) with the answer, `stats` and `transcript`. On
   **422** `{"status": "failed_checks", "failed": [{check, expected, actual}], "uploads_left"}` the agent runs
   again with the failed checks and may correct the limits or answer `no_limits`; a 422 with
   `"status": "rejected"` (the analyst's third failed upload) ends the Job cleanly, the run being over. A 400
   (fields the analyst does not know) also gets one more run with the field names. At most four Claude Code
   runs; any other status fails the Job. A usage limit is reported as for the other flows
   (`failure_reason: "rate_limited"`).

Settings: `ORDER_LIMITS_MODEL` (`opus`), `ORDER_LIMITS_MAX_TURNS` (60), `ORDER_LIMITS_MAX_BUDGET_USD` (5);
the analyst sets them (`ORDER_LIMITS_*`). Unlike the profile flow's, the budget and turns bound the whole Job:
each correction run gets what the earlier runs left (their cost and turns from Claude Code's results), and
with less than 0.05 USD or one turn left the Job fails instead of running again. `ORDER_LIMITS_INPUT`:

```json
{
  "mode": "order_limits",
  "run_id": 0,
  "trigger": "enabled|report|manual|retry",
  "now": "RFC 3339",
  "company": {"ticker": "", "exchange_mic": "", "name": "", "mfn_slug": null, "isin": null, "currency": ""},
  "history": {"as_of": "RFC 3339", "rows": [{"news_id": "", "published_at": "", "title": "", "kind": "firm|framework|option|intent|negative",
              "value": {"amount": "decimal", "unit": "ISO currency or MW"}, "move_pct": "decimal", "release_session": "", "reaction_date": "",
              "moves": [{"horizon": "5m|15m|30m|60m|120m|close", "at": "RFC 3339", "pct": "decimal"}], "excluded": null}],
              "rows_left_out": 0, "exclusions": {}, "not_orders": 0},
  "current": {"state": "", "active": null, "latest_version": null, "latest_check": null},
  "checks": {"min_past_orders": 5, "min_bought": 3, "min_mean_move_pct": "0", "min_median_move_pct": "0",
             "hold_min_minutes": 5, "hold_max_minutes": 480, "default_hold_minutes": 120, "min_bar_orders": 5,
             "fx_max_age_days": 7, "min_post_entry_moves": 5, "in_sample": "..."},
  "profile": null,
  "reports": [{"kind": "annual|interim", "news_id": "", "lang": "", "title": "", "published_at": "", "url": ""}],
  "uploads_allowed": 3
}
```

`history.rows` holds only the announcements published after `history.since`, the watermark of what an earlier run was served
(`order_companies.limits_input_through`, set to the first run's start and moved to each launched run's input time; the first run
therefore has none), at most 300 rows, newest first (`rows_left_out` counts the rest); fewer when the input
would be over 120,000 bytes, where the analyst drops the oldest rows (after the profile's
`announcements_summary` and insider transactions, before the whole profile) to fit one environment variable. `checks` are the
analyst's fixed thresholds; the agent cannot change them. `profile` is the company profile as of `now`, or
`null`. The checks replay the limits over the same history, so their numbers are in-sample; the prompt says
so and forbids fitting the limits around a few past winners.

## Checks

* `bash verdict/prep/test_entrypoint.sh` (needs bash, curl, jq, python3, cargo with the wasm32 target); it covers both the kernel flow and `PROFILE_MODE=static`.
* `verdict/prep/smoke.sh` inside the image, as the release workflow does (see the header of the script).
