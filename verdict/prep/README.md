# Kernel preparation

What runs in the Kubernetes Job that prepares a kernel for one upcoming report. The image is
`infra/Dockerfile.analyst-prep`, released by `.github/workflows/release-analyst-prep.yml` as
`nexus-analyst-prep` (tags `analyst-prep-v*`). The service that starts the Job and checks what it
uploads is `analyst` (`analyst/`).

| File | What it is |
|---|---|
| `entrypoint.sh` | The Job's entrypoint: sets up `/work`, downloads the reports, runs Claude Code, builds, uploads. |
| `workspace.sh` | The workspace and cargo setup, shared with `smoke.sh`. |
| `PROMPT.md` | The task Claude Code is given. Its system prompt is the analyst agent guide (`infra/agents/analyst.md`, installed as agent `analyst`). |
| `smoke.sh` | Checks the image from the inside, no API key needed. |
| `test_entrypoint.sh` | Tests `entrypoint.sh` with a fake `claude` and a local MFN/upload server. Runs in CI. |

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
   when the agent wrote `/work/abort.json`. It exits non-zero when Claude Code failed, wrote no
   `kernel.json`, the kernel does not build or the upload is not answered with 2xx.

## Claude Code flags (pinned version 2.1.285)

```
claude -p "$(cat PROMPT.md)" --agent analyst --model opus --output-format json \
  --max-turns 80 --max-budget-usd 15 --permission-mode dontAsk \
  --allowedTools Read Write Edit Glob Grep WebSearch WebFetch 'Bash(cargo *)' \
  --add-dir /work --no-session-persistence
```

* `--agent analyst` works non-interactively. It reads `~/.claude/agents/analyst.md` and refuses an
  unknown name locally (`--agent 'x' not found. Available agents: ...`), so no `--append-system-prompt`
  fallback is needed. `HOME` is `/work/home` at runtime and the entrypoint installs the guide there.
* `--max-turns` is not in `claude --help` for this version but is accepted (the run starts and the
  limit is not rejected). `--max-budget-usd` is documented; it is added as a hard cost limit.
* `--permission-mode dontAsk` denies every tool that is not in `--allowedTools` instead of waiting for
  an answer nobody can give. `Bash(cargo *)` is the only command allowed.

## `PREP_INPUT`

```json
{
  "company": {"ticker": "", "exchange_mic": "", "name": "", "mfn_slug": "", "currency": "", "news_url": "https://mfn.se/all/a/<slug>"},
  "report": {"kind": "interim|annual", "fiscal_period": null, "expected_at": "RFC 3339", "expected_time_known": true},
  "languages": ["en", "sv"],
  "previous_reports": [{"news_id": "", "lang": "", "title": "", "published_at": "RFC 3339", "url": ""}],
  "notes": [{"note_id": "", "author": "", "created_at": "RFC 3339", "fiscal_period": null, "text": ""}],
  "prep_started_at": "RFC 3339"
}
```

`previous_reports` are the company's 8 latest report releases published before `prep_started_at`.

## The upload

`POST $PREP_UPLOAD_URL`, `Authorization: Bearer $PREP_UPLOAD_TOKEN`, JSON:

```json
{
  "source": "contents of src/lib.rs",
  "tests": {"kernel.rs": "contents"},
  "wasm": "base64",
  "kernel": {"...": "the agent's kernel.json, schema in PROMPT.md"},
  "fixtures": [{"news_id": "", "lang": "", "foreign": false, "text": ""}],
  "transcript_summary": {"...": "Claude Code's final JSON result: cost, turns, duration"}
}
```

or `{"abort": "<reason>"}`.

The kernel exports `memory`, `verdict_input`, `verdict_run`, `verdict_find` and
`verdict_decide` (`export_kernel!(crate::find, crate::decide)` in `verdict-sdk`). `kernel.json`
declares its `metrics`, the values it read by hand from each fixture, and `decision_cases`
(invented metrics and the decision the rule gives, at least one `buy`, `no_buy` and `abstain`).

The analyst (`analyst/src/api.rs`, validator `analyst/src/acceptance.rs`) answers:

| Status | When |
|---|---|
| 201 `{"status":"accepted","kernel_id","version"}` | Every check passed; the kernel is stored, loaded and the run succeeded. |
| 422 `{"status":"rejected","kernel_id","version","failures":[...]}` | A check failed (`load`, `declared`, `find`, `undeclared_key`, `foreign`, `decide`, `consistency`); the kernel is kept as `rejected` and the scheduler retries. Each failure has `check`, `subject` (fixture `lang:news_id` or `case N`), `key`, `expected`, `got`, `detail`. |
| 200 `{"status":"aborted"}` | An abort: the run fails with the reason and is retried; `already_released` cancels the target instead. |
| 401 | No bearer token, or one that belongs to no run. |
| 409 | The run is no longer running (timed out, already uploaded): one upload per run. |
| 413 | The body is over 16 MiB. |
| 400 | Not JSON, not an upload, or `wasm` is not base64. |

The checks are listed in `infra/agents/analyst.md` ("What gets a kernel rejected") and
`PROMPT.md`. The entrypoint exits non-zero on anything but 2xx.

## Checks

* `bash verdict/prep/test_entrypoint.sh` (needs bash, curl, jq, python3, cargo with the wasm32 target).
* `verdict/prep/smoke.sh` inside the image, as the release workflow does (see the header of the script).
