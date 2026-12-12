# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

`nexus` is a Rust workspace (edition 2021) for deriving insider trading signals from public market data.

## Crates

| Crate | Role |
|---|---|
| `model` | Common types and protobuf-generated messages shared across the workspace (`Bar`, `Asset`, `Price`, `MarketEvent`, `EarningsEvent`, etc.) |
| `alpha` | Library providing data-fetching interfaces (`BarProvider`, `PolygonBarProvider`, `PriceProvider`). Pure data access — no Kafka, no analysis. |
| `chronicle` | Ingestion binaries: `chronicle` (SEC EDGAR → `earnings.calendar`), `market` (Polygon EOD bars → `market.bars`), `earnings` (Polygon quarterly earnings → `earnings.calendar`), `nordic-reports` (MFN JSON news feed `mfn.se/all/a/<slug>.json` → `special.events`: publishes every report and correction as a `SpecialEvent`, keyed `ticker:exchange_mic`, and every financial-calendar release as a `report_calendar_release` event, and every other release (not a report, correction, calendar notice or calendar release) as a `company_announcement` event carrying its plain `text`; Finnish and Danish companies' managers' transaction releases are parsed and published to `insider.transactions` (`FIN_MAR` from the Finnish FSA layout; `DK_MAR` from ESMA's template in the text, `chronicle_lib::nordic::esma_release`, PDF-only and short-form releases counted and skipped, an amendment replacing the original in signal), as the fallback and backfill of `nordic-live`, see `docs/guides/nordic-companies.md`; incremental from a per-company cursor in `mfn_ingest_state`, `--backfill` pages the full history; daily 22:00 Europe/Stockholm CronJob, after a calendar announcement it also refreshes that company's calendar), `nordic-live` (Deployment: reads MFN's unofficial WebSocket, publishes each new report and correction, and each `company_announcement`, to `special.events` within seconds (announcements through a bounded queue and a producer task, never blocking the socket reader), is the live path of Finnish and Danish managers' transactions to `insider.transactions` (same parser, messages and keys as `nordic-reports`; its own bounded queue and a producer task that parses off the reader; the first language copy is published, the other only when its trades are identical, else counted as `conflict`; signal keeps the English role, price and filing date) and posts results releases and company announcements to Slack (separate channels, same bot; live-only; only items from the last `SLACK_MAX_AGE_MINUTES`); after every (re)connect a catch-up reads MFN's HTTP feed back to a persisted watermark (`nordic_live_state`) and feeds the same path; the poll is the fallback and the backfill; one OpenTelemetry trace per item of a registered company, started at MFN's publish instant and carried on `special.events` and `insider.transactions` in a `traceparent` header, `docs/guides/tracing.md`), and `nordic-calendar` (MFN company page "Kalender" → one `report_calendar` snapshot per company on `special.events`, only when changed; daily 06:30 Europe/Stockholm CronJob). Reports are stored only by signal, in `special_events`; see `docs/guides/nordic-companies.md`. Shared Nordic code lives in the `chronicle_lib` library target. |
| `signal` | Consumes Kafka topics, derives trading signals, and persists results to Postgres. Also stores the analyst's `analyst.decisions` and `analyst.trades` (`analyst_decisions`, `simulated_trades`, `simulated_trade_observations`, upsert by version; see `docs/guides/analyst.md`) and traces those two topics plus `special.events` messages with a `traceparent` header (`docs/guides/tracing.md`). |
| `insight` | MCP server exposing derived results from `signal` to LLM clients, including `fetch_analyst_trades` and `summarise_analyst_trades` over the analyst's simulated trades. With `ANALYST_DATABASE_URL` set (a read-only, lazy connection to the `analyst` database; unset, the tools are not registered) it also offers `list_analyst_kernels`, `get_analyst_kernel` (`kernel.json`, checks, run stats; source, tests and the gunzipped transcript on request, until the analyst clears the code after 30 days) and `get_analyst_kernel_results` (decisions with the metrics read, the drivers behind each and their simulated trades), all three with each metric's role and `why`, and leaving out the kernels of emulated test runs unless `include_tests`; plus the company profile tools `get_company_profile` (point-in-time via `as_of`, grouped by section with source and `as_of` per fact), `list_company_profiles`, `profile_changes` and `find_companies` (`insight/src/profiles.rs`, read SQL duplicated from `analyst::profile` because insight cannot depend on the analyst crate), and `list_analyst_tests` and `get_analyst_test` (a test run's report as the CLI prints it: banner, rule, metrics with role/why/expected/found/surprise/effect, decision, trade, flagged URLs; emulated, not live insight, `insight/src/test_runs.rs`); never the WASM bytes, never a write (`insight/src/kernels.rs`). |
| `cli` (`nexus`) | Operator CLI: `register`/`unregister`/`expect`, `calendar sync`, `saxo auth`, `conductor claude-token`, `nexus analyst claude-token` (rotates the analyst Jobs' Claude token in Vault `secret/nexus/analyst-prep`, force-syncs `analyst-prep-secret` and `analyst-credential-meta`, waits for the Secret by SHA-256 and reads `analyst_claude_credential_expiry_timestamp_seconds` through a port-forward; restarts nothing; `cli/src/analyst_token.rs`, shares `conductor_token.rs`), `nexus analyst profile show|refresh|status` (a company's profile with sources as footnotes, `--as-of`; a manual `--static`/`--dynamic` run queued through the admin API, followed with `status <id>`; `cli/src/analyst_profile.rs`), and `nexus analyst test <TICKER> [--mic] [--no-follow] [--json] [--context orbstack]` (with `test status <id>` and `test list [--limit]`): starts an analyst test run through the loopback-only admin API (a `kubectl port-forward` to `deploy/analyst` port 8082 held for the command), follows it every 5 s printing each step and its time (preparing, accepted or rejected with every failed check, deciding, simulating, done; Ctrl-C stops following, not the run) and ends with the report: banner `TEST RUN: emulated past report, not live results`, web-allowed and flagged-URL count, the decision rule, one row per metric (role, expected with source and date, found, surprise, effect, why; primary first), the decision, what the share did (1-minute bar high/low, `pnl_pct`, horizons, shadow decisions labelled) and the look-ahead audit; exit 1 for a rejected or failed run (`cli/src/analyst_test.rs`, rendering in `analyst_report.rs`; `docs/guides/analyst.md`, "Test runs"). |
| `telemetry` | Shared metrics setup: `serve(service, port)` exposes `/metrics` for long-running services, `batch(job)` pushes a CronJob's metrics to the Pushgateway at the end of the run. Conventions in `docs/guides/metrics.md`. Also `trace::init(service)`: JSON logs with `trace_id`/`span_id`, OpenTelemetry spans exported over OTLP HTTP only when `OTEL_EXPORTER_OTLP_ENDPOINT` is set, `trace::span_from` for a span starting at a past instant, and (feature `kafka`) W3C `traceparent` in Kafka headers (`kafka::inject_current`, `kafka::extract`); see `docs/guides/tracing.md`. |
| `analyst` | Kernel runtime for the analyst feature: loads a WASM kernel (compiled from the stored bytes, never a persisted `.cwasm`), validates it (size, no imports, exact `memory`/`verdict_input`/`verdict_run`/`verdict_find`/`verdict_decide` exports), instantiates it with a 64 MiB memory cap and a 50 ms epoch deadline (a thread ticks the epoch every 1 ms of wall time), warms it, and runs it on a release text (`KernelRuntime`, `LoadedKernel::run`; `find` and `decide` call the kernel's two halves alone, for the validator). After any error the instance is rebuilt. Lib, bin `analyst` (the runtime, `/metrics`, the database migrations, the scheduler, the notes consumer, and the HTTP API on `API_PORT` 8081: `/healthz`, `/readyz` (200 once the accepted kernels are preloaded) and `POST /kernels`, where a preparation Job uploads its kernel or abort, authorised by the SHA-256 of its bearer token against `prep_runs.upload_token_hash` (constant time; 401, 409 for a run no longer running, 413 over 32 MiB); the validator `analyst::acceptance` checks the agent's own `kernel.json` claims (`load`, `declared`, `roles` (each metric `primary`/`secondary`/`context`, one `primary`), `mechanism` (a `why` of more than one word for `primary`/`secondary`), `expectation` (a dated `expected` `{value, unit, source, source_url?, source_date}` for `primary`/`secondary`), `lookahead` (no `source_date` after the cutoff: `prep_runs.started_at`, or a test run's cutoff), `find` as decimals, `undeclared_key`, `foreign`, `decide` on invented `decision_cases`, `drivers` (each case's result names declared drivers and its reason names one), `consistency` of `verdict_run` with `verdict_find`), and an accepted kernel is stored with the next version, supersedes the previous one, goes into the `KernelRegistry` and succeeds the run (201), a rejected one is kept as `rejected` and the scheduler retries (422); `already_released` aborts cancel the target; each run's stats are stored in `prep_runs` when it ends: the image (set by the launcher), what the Job measured of itself (cgroup CPU and peak memory, wall time and phases, Claude Code version, model, turns, tokens), what the analyst measured of the upload (sizes, counts, `kernel_id`, the validator's `checks`), and the Job's gzip transcript in `prep_transcripts`; an hourly sweep clears `source`, `wasm`, the tests in `metadata` and the transcript `KERNEL_CODE_RETENTION` (30 d) after a kernel became rejected, superseded or spent, never an accepted one; `analyst/README.md`) and the benchmark `analyst-bench`, which lives outside this workspace in its own workspace `verdict/bench/` (native against WASM on the `verdict/bench/kernels/bench-*` kernels; run with `cargo run --release --manifest-path verdict/bench/Cargo.toml --bin analyst-bench`; CI builds and tests it; results in `analyst/BENCHMARK.md`). Every preparation and test run starts from the company profile as of its cutoff (`profile/input.rs`, NEX-322): `PREP_INPUT.profile` is `Profiles::profile(ticker, mic, as_of = started_at)` (the start of a live preparation, a test run's cutoff, so no look-ahead), absent when the company has no fact yet, trimmed (`announcements_summary`, then derived insider transactions, then all) to stay under `MAX_PREP_INPUT_BYTES` (120,000), and the agent records what it used in `kernel.json` as `profile_facts_used` (`verdict/prep/README.md`). **Test runs** (`analyst/src/testrun/`, NEX-314): `POST /tests {ticker, exchange_mic}` on the **loopback-only** admin listener (`ADMIN_PORT` 8082, in no Service, shared with the profile trigger `POST /profiles/<ticker>/<mic>/static`; `GET /tests/<id>`, `GET /tests?limit=`) replays the company's latest released report with only information from before `published_at - PREP_LEAD` (the cutoff): the prep Job runs in test mode (`PREP_TEST_CUTOFF`, web access kept, every `WebSearch`/`WebFetch` listed and flagged when dated after the cutoff), the acceptance's `lookahead` uses the cutoff, the target text is fetched from MFN only after the kernel is accepted, the kernel runs through the same `KernelRuntime`, and the trade is priced from saxo-stream's `GET /bars` (entry at the minute's high, exits at the low). Results live in `test_runs`, `test_decisions`, `test_trades` and `test_observations`; the run's `prep_runs` and `kernels` rows have `test_run_id` instead of `target_id` and are never live (not in the registry, the scheduler, `insight` or the "Analyst prep" dashboard); nothing goes to Kafka; `TEST_MAX_CONCURRENT` (1) runs at once apart from `PREP_MAX_CONCURRENT`; `analyst/README.md`, "Test runs". It also owns the `analyst` database (`analyst/migrations/`: report targets, kernels that are never deleted, preparation runs, notes, and the **company profiles**: `profile_runs` and the append-only, versioned `profile_facts` with source and `as_of`, validated against `analyst/profile/schema.json` on `POST /profiles` (422 listing every problem) and read point-in-time by `analyst::profile::Profiles` (`profile(ticker, mic, as_of)`, `changes`; the derived `upcoming_events` and `insider_transactions` read live from signal with the same instant), run transcripts cleared after 30 days; `analyst/README.md`, "Company profiles"), and the **static profile runs** (always on with `PREP_IMAGE` set; the retired `PROFILE_ENABLED` is ignored with a warning): a consumer of `company.tickers` (group `analyst-profiles`), a startup backfill, a released annual report and the loopback admin API (`POST /profiles/<ticker>/<mic>/static`, `ADMIN_PORT`) queue a `static` run in `profile_runs`, and a `ProfileScheduler` starts each as a Job of the prep image with `PROFILE_MODE=static` (agent `infra/agents/profiler.md`, prompt `verdict/prep/PROFILE.md`), at most `PROFILE_MAX_CONCURRENT` (1) at a time apart from the preparation slots, uploading to `POST /profiles`; a `ProfileWatcher` closes runs whose Job ended without an upload; metrics `analyst_profile_runs_total`, `analyst_profile_run_seconds`, `analyst_profile_queue_depth` (`analyst/README.md`, "Static profile runs"), and the **dynamic profile refresh** (with `PROFILE_DYNAMIC_ENABLED`): a planner gives each registered company a stored phase inside `PROFILE_DYNAMIC_INTERVAL` (21 d; balanced per day, hash-preferred, never moved by a new company; slots inside `PROFILE_DAILY_WINDOW`) and queues a `dynamic` run per slot (the first after the static profile, missed slots caught up once with `run_after` times spread over `PROFILE_CATCHUP_SPREAD`), and a `special.events` consumer (group `analyst-profile-events`) queues a `section` run (`board`/`management`, at most one per company, section and day) for an announcement that reads like a change of either (patterns per language in `profile/events.rs`); Jobs with `PROFILE_MODE=dynamic`/`section` read the announcements since the last refresh (`PROFILE_DYNAMIC_*`, prompt `verdict/prep/PROFILE_DYNAMIC.md`); metrics `analyst_profile_next_run_timestamp`, `analyst_profile_last_success_timestamp`, alert `AnalystProfileStale` (`analyst/README.md`, "Dynamic profile refreshes"), and **data requests**: a profile Job lists the sources it cannot reach in `data_requests` of its upload (`{source, url?, access_needed, fields, why, example, without_it}`; one without a `why`, `fields` or a source domain is dropped and logged, never rejects the upload; the Job holds no Linear key), the analyst stores each in `profile_data_requests` and a `FilingWorker` (with `LINEAR_API_KEY`, `PROFILE_REQUEST_ASSIGNEE`, `PROFILE_REQUEST_TEAM`, behind a `LinearApi` trait) files one open Linear issue per source domain (comment for another company, 3 new issues a day, one comment per issue and company in 30 days, 90 days of silence after a Canceled issue; title `Data request: <source>`, label `data-request`, Backlog, no `session:` label, assigned to the owner), retrying Linear errors with backoff (`analyst/README.md`, "Data requests"), applied at startup, and its settings (`Config`, `analyst/README.md`), and the **report scheduler** (every `SCHEDULER_TICK`: reads the winning scheduled reports of signal's `special_events` read-only, keeps one `report_targets` row per report, and starts a preparation `PREP_LEAD` (12 h) before it through a `PrepLauncher`, at most `PREP_MAX_CONCURRENT` at a time, never inside `PREP_MIN_LEAD`; with `PREP_IMAGE` set the `KubeLauncher` starts each as a Kubernetes Job in `PREP_NAMESPACE` with `PREP_INPUT` and a per-run upload token (only its SHA-256 stored); every Job the analyst starts (preparation, test, profile) runs Claude Code on the analyst's own Claude subscription token `CLAUDE_CODE_OAUTH_TOKEN` from `analyst-prep-secret`, never `ANTHROPIC_API_KEY` and no fallback (NEX-330): the token's expiry is read from the Secret `analyst-credential-meta` every 10 min (`analyst_claude_credential_expiry_timestamp_seconds`, `_known`, alerts `AnalystClaudeCredential*`, `src/credential.rs`), and a Job that ends on a usage limit (Claude Code's error fields) aborts with `failure_reason: "rate_limited"` and optionally `rate_limit_resets_at`, which starts the **shared pause** of every Claude Job (NEX-335, `analyst/src/pause.rs`, table `claude_pause`: backoff `RATE_LIMIT_PAUSE` 30 min doubling to `RATE_LIMIT_PAUSE_MAX` 5 h or the reported reset, one probe Job after it, preparations before test runs before profiles, the limited run put back in its queue without using a preparation attempt, alerts `AnalystClaudeRateLimited` and `AnalystPrepMissedRateLimited`; `analyst/README.md`, "Usage limits"), stored in `prep_runs`/`profile_runs.failure_reason` and counted as outcome `rate_limited`; chart README, "Claude subscription token", and the `PrepWatcher` (kube watch plus a 60 s re-list, a startup reconciliation) reports each Job's end to `Scheduler::finish_run`; without it a `NoopLauncher`) and the consumer of `analyst.notes` (`ReportNote`, produced by `nexus expect`; a new note makes a `ready` target prepare again, and gives a `failed` one one more attempt). Its queries are plain `sqlx::query`/`query_as`, like every other crate. The **release path** consumes `special.events` (group `analyst-releases`, latest offset), and for each released report matches its target, runs the prepared kernel from the `KernelRegistry`, hands the decision to the trade scheduler, writes the `decisions` row and emits `AnalystDecision` on `analyst.decisions` (see its README), all inside the release's trace: `process special.events` continues the `traceparent` of the event, steps are child spans, the trace id is stored in `decisions.trace_id` and the decision event carries `traceparent` (`docs/guides/tracing.md`). The **trade runner** (`TradeRunner`) simulates a trade for every `buy` and every shadow decision (`no_buy`, `abstain`, `skipped_no_kernel`): the ask of the first tradable quote from a `QuoteBook` (latest streamed quote per watched instrument, fed by `saxo-stream`'s `/quotes/stream`; `GET /quote` is only the fallback while the stream is unhealthy, accepted only if Saxo's timestamp is at most `QUOTE_MAX_AGE` old, else `quote_too_old`) once the market is in continuous trading (at once, or at the next open from the exchange calendar of `model::session::Sessions`), the bid after `HOLD` trading minutes (never past `close - CLOSE_BUFFER`), a bid at each `OBS_HORIZONS` horizon, stored in `sim_trades`/`sim_observations` and emitted as `AnalystTrade` on `analyst.trades`; read-only, per share, no fees (README). Metrics in `docs/guides/metrics.md`. Grafana dashboards "Analyst", "Analyst results" and "Analyst prep" (preparation coverage, outcomes, resources, output, live extraction and simulated P&L per kernel and per prep image, from the `analyst` database through the datasource `Analyst Postgres`; alerts `AnalystPrepCoverageLow`, `AnalystPrepFailing`, `AnalystPrepJobStuck`, `AnalystKernelRetentionStale`), see `docs/guides/analyst.md`. |
| `verdict-sdk` (`verdict/sdk`) | SDK for analyst **kernels**: per-report Rust crates compiled to WASM that read a release and return `buy` / `no_buy` / `abstain` with the metrics found. A kernel has two halves: `find(&Report) -> Vec<Metric>` reads, `decide(&[Metric]) -> Decided` decides from the metrics alone (no text); `export_kernel!(find, decide)` exports `verdict_input`, `verdict_run` (find then decide in one call, the release path's `Verdict` JSON with the `drivers`, each metric's `expected` filled from its driver; stored in `decisions.drivers`, not on Kafka), `verdict_find` (`{"metrics":[...]}`) and `verdict_decide` (a JSON metrics array in, `Decided` out; invalid JSON abstains). Holds only the WASM ABI (`export_kernel!`, `run_into`, `find_into`, `decide_into`), the types (`Lang`, `Report`, `Metric`, `Decision`, `Decided`, `Driver` `{key, expected, found, surprise, verdict, effect}` with `Driver::compare`, `Verdict`) and, behind the `harness` feature, a test and timing harness (`assert_fixtures`, `assert_decisions`, `assert_drivers`, `assert_abstains`); no search or parsing: each kernel owns its lookup. `verdict/kernels/sample` (`verdict-sample`) is a skeleton kernel that reads nothing and assumes no language; `verdict/kernels/test-kernel` (`verdict-test-kernel`) is the tiny kernel the analyst's upload tests build; `verdict/template` (excluded from the workspace) is what the agent edits; rules in `infra/agents/analyst.md`. `verdict/prep/` is what the preparation Job runs (entrypoint, `PROMPT.md`, and, for `PROFILE_MODE=static`, `profile.sh` and `PROFILE.md`; smoke and entrypoint tests, README): the image `infra/Dockerfile.analyst-prep` (release workflow `release-analyst-prep.yml`, tags `analyst-prep-v*`, image `nexus-analyst-prep`) holds the pinned Claude Code, the toolchain, vendored crates and a pre-built target, and the entrypoint lets Claude Code (`--agent analyst`) write, test and build one kernel, then uploads it for acceptance. |
| `analyst` (deployment) | Chart `infra/charts/analyst/analyst/` (namespace `analyst`): Deployment (1 replica, Recreate), Job RBAC, `analyst-prep` NetworkPolicy, secrets `nexus/analyst` and `nexus/analyst-prep`; guide `docs/guides/analyst.md`. |
| `conductor` | Webhook router on the cluster: receives Linear/GitHub webhooks via in-pod Hookdeck sidecars and runs one Claude Code session per task set, each in its own worktree. Agent definitions (`infra/agents/*.md`, ConfigMap `conductor-agents`) are re-copied atomically to the author home and, for `reviewer.md`, the reviewer home before every session start and resume (`conductor/src/agents.rs`), so a change reaches the next session without a pod restart or image release. |

Calendar sources: chronicle only emits source data (`report_calendar` for the MFN page, `report_calendar_release` for each calendar release); signal keeps each source's scheduled rows in `special_events` and resolves which wins, newest source (`calendar_fetched_at`) first (`docs/guides/nordic-companies.md`).

Every Nordic country fact (currency, time zone, venues and session hours, Yahoo/Saxo ids, holiday rules, insider-source kind, languages) lives in `model/src/nordic/` (one file per country, `COUNTRIES` is the list); see `docs/guides/adding-a-nordic-country.md`.

## Data flow

```
SEC EDGAR ──► chronicle ──► earnings.calendar (EarningsEvent)
                                                               ──► signal ──► Postgres ──► insight
Polygon ────► market ────► market.bars       (MarketEvent)
```

## Data sources

| Market | Source | Notes |
|---|---|---|
| US equities (XNAS/XNYS) | Polygon API | Used by `chronicle/market` and `alpha::PolygonBarProvider` |
| Nordic (FNSE, XSTO, XCSE, FNDK, XHEL, FNFI) | Saxo Bank OpenAPI | Official daily bars from `saxo-stream` (below); live quotes via `GET /quote` and the `/quotes/stream` info-price WebSocket (below); the 1-minute bar stream was removed (NEX-193). See `docs/adr/0001-saxo-openapi-nordic-data-source.md` |

### Nordic daily prices

`signal.daily_bars` (`ticker, exchange_mic, date`, `NUMERIC(20,6)` OHLC, volume) is the **source of truth for Nordic daily prices**. It is fed by `market.daily_bars` (`DailyBar` protobuf, prices as decimal strings), which `saxo-stream` publishes from Saxo's chart API (`/chart/v1/charts`, `Horizon=1440`): a full backfill to 2015-01-01 per ticker on first sight, then the last 10 weekdays again on startup and daily at 18:30 Europe/Stockholm (signal upserts, so corrections overwrite). `saxo-stream` covers every registered company on a MIC in `SAXO_MICS` (default `FNSE,XSTO,XCSE,FNDK,XHEL,FNFI`; the Helsinki ExchangeIds `HSE`/`HSE_FN-FI` are still unverified against `/ref/v1/exchanges`, override with `SAXO_EXCHANGE_IDS` if they are wrong). Instruments are resolved on Saxo by ISIN (else ticker text, also with `-` as a space) **and the expected ExchangeId** (`alpha::saxo::exchange_ids`, overridable with `SAXO_EXCHANGE_IDS=MIC=Id,...`; ambiguity is an error). It runs inside `saxo-stream` because Saxo refresh tokens rotate on use: `saxo-stream` owns the token refresh, and the chart client only reads its access token and never authenticates. Progress is kept in chronicle's `saxo_daily_bars_state` (delete a row to re-backfill that ticker). The bar date is the date of Saxo's sample `Time` in the exchange's own time zone (`model::exchange`, agreeing with `exchanges.timezone`). Days Saxo omits are absent, never filled forward. Metrics: `saxo_daily_bars_last_success_timestamp`, `saxo_daily_bars_failures_total`, and per instrument `saxo_daily_bars_latest_date_timestamp_seconds{ticker,exchange_mic}`; the rest in `docs/guides/metrics.md`, dashboard "Saxo".

### Nordic report reactions

`signal` also stores every `company_announcement` event as a `special_events` row (`event_type = 'company_announcement'`, the release text in `body_text`, language twins merged, English preferred; `docs/guides/nordic-companies.md`); their share-price reaction is computed like a report's, see below. `signal` stores each released Nordic report's and company announcement's share-price reaction **on its own `special_events` row** (`release_session`, `reaction_date`, `base_date`, `base_close`, `reaction_close`, `move_pct`, `reaction_volume`, `data_status`, `needs_review`, `reaction_computed_at`; NULL for every other event; qualifying rows are quarterly and annual reports and `company_announcement` rows, never corrections). Announcements use exactly the same definitions as reports. Several releases of one company on one reaction day (a report and an announcement, or two announcements) get the same reaction day and the same `move_pct`: it is the raw price change of that day and is not attributed to one release. A language twin merge keeps the earliest `occurred_at`, so the reaction comes from the first publish instant. Definitions (`signal/src/reactions.rs`): the release instant in the exchange's own time zone is `pre_open` (before the open), `intraday` (until the close), `after_close`, or `non_trading_day`; open, close, half-day close, time zone and country come from the `exchanges` table (`FNSE`/`XSTO`: Europe/Stockholm 09:00–17:30, half day 13:00; `XCSE`/`FNDK`: Europe/Copenhagen 09:00–17:00, no half days); the reaction day is the release day for the first two and the next trading day otherwise; the base is the last close on or before the previous trading day; `move_pct = (close[r] - close[b]) / close[b] * 100` in `NUMERIC`. Trading days come from `trading_holidays` for the exchange's country (`exchanges.country`: `FNSE`/`XSTO` -> `SE`, `XCSE`/`FNDK` -> `DK`); outside the years the table covers, or for a MIC missing from `exchanges`, the status is `calendar_unknown` (never guessed). `data_status` is `ok` or why there is no move (`missing_reaction_bar`, `missing_base_bar`, `future`, `zero_base`, `stale_base`, `calendar_unknown`). `needs_review` flags `|move| > 40` (usually a split or share issue in unadjusted prices). Recomputed when a report is stored (all the company's rows), when an announcement is stored (that row only, so a backfill of thousands stays linear), when daily bars arrive (debounced per instrument), and once at signal startup, where the sweep is bounded to rows never computed, not `ok`, or with a reaction day within 10 days of today.

Known limitations: `bars` (fed by `market.bars`) holds only the **last minute bar** of each day for Nordic tickers, so its OHLC and volume are not daily values; use `daily_bars`. It is **unverified** whether Saxo's daily samples are adjusted for splits and share issues (the docs are silent and `/chart/v1` is unavailable on SIM): treat them as unadjusted. Production check (NEX-215): Saxo's closes are **not** dividend-adjusted, so a reaction whose day is the company's ex-dividend day includes the dividend drop; this is not flagged (no dividend source) and is documented on the dashboard and in `docs/guides/nordic-companies.md`.

### Nordic live quotes

`saxo-stream` serves the system's only live-price read: `GET /quote?ticker=<TICKER>&mic=<MIC>` on `QUOTE_PORT` (8080, exposed by the chart's ClusterIP Service `saxo-quotes` on port 8080; the NetworkPolicy `saxo-quotes` admits only namespace `analyst` to it). `/health`, `/metrics` and `POST /tokens` are on `HEALTH_PORT` (8081, NodePort 32080). It calls Saxo `/trade/v1/infoprices` once (`alpha::saxo::quote`, own keep-alive client, no throttle, sleep or retry) and answers bid/ask/sizes as **decimal strings** (raw JSON digits, padded to `DisplayAndFormat.Decimals`, never via `f64`), Saxo's `PriceType*`/`MarketState` strings unchanged, `null` for anything Saxo omits. Without a valid token every request is 503 `{"retry_after_ms"}` (checked before the map, so bootstrap never reports a registered company missing); with one, 404 for a pair without a Uic in the in-memory map (warmed at startup from the registered companies before the first daily-bar sweep, then kept current by each sweep's company reload; an unknown pair is resolved in the background), 503 `{"retry_after_ms"}` for no token or a 429 (`Retry-After`, capped at 2000), 502 for any other Saxo error, 400 for missing parameters. The client can only build info-price URLs; no order, position or account endpoint may exist. Metrics `saxo_quote_*` (`docs/guides/metrics.md`).

`GET /bars?ticker=&mic=&from=&to=` on the same port (NEX-313, test runs only, `alpha::saxo::BarsClient`) pages Saxo's 1-minute chart (`Horizon=1`) backwards over at most 7 days and answers `{"bars":[...],"price_kind":"trade"|"bid_ask","earliest_available"}` with decimal strings padded to the instrument's decimals (read from one info-price call); 503 `retry_after_ms` for no token or a 429, 404 unknown pair, 400 bad parameters or range over 7 days, 422 `before_available_history` (also for an empty first page, `earliest_available` null), 502 for a range Saxo could not return completely, 503 `timeout` after a 5 s deadline. Metrics `saxo_bars_*`. How far back Saxo serves minute bars is unverified (ADR-0001).

`GET /quotes/stream` on the same port is a WebSocket of streamed Saxo **info prices** (NEX-270, `chronicle_lib::saxo_quote_stream`, Saxo client `alpha::saxo::stream`). A client sends `{"watch":[{"ticker","mic"},...]}` (each message replaces its list); saxo-stream subscribes the union of all lists on Saxo's streaming info prices (`POST /trade/v1/infoprices/subscriptions`, Uics batched, changes debounced 200 ms, Uics from the same map as `GET /quote`), merges every delta into a full quote per Uic, and pushes `{"type":"quote",...,"seq"}` (decimal strings, same fields as `GET /quote`, `saxo_time` = Saxo's `LastUpdated`, `received_at`), a snapshot of the current quote when a pair is added, `{"type":"heartbeat","saxo_connected","unresolved"}` every second and `{"type":"error","pair","reason"}`. One task owns the Saxo connection and the quotes; each client has a bounded queue (`QUOTE_STREAM_CLIENT_QUEUE`, 1024) that coalesces to the latest quote per instrument when full, and a client full for 5 s is closed (`slow_consumer`). The Saxo connection exists only while someone watches (closed after 5 minutes of an empty union), is re-authorized with each rotated token, and is reopened (1 s doubling to 30 s) after an error, `_disconnect` or `SAXO_STREAM_HEARTBEAT_TIMEOUT` (15 s) of silence; then everything is subscribed again and snapshots replace the quotes. Settings (chart `saxo.streaming`, not Vault): `SAXO_STREAMING_WS_URL`, `SAXO_STREAMING_AUTHORIZE_URL` (live defaults, SIM values in the ADR), `SAXO_STREAM_HEARTBEAT_TIMEOUT`, `SAXO_STREAM_MAX_UICS_PER_SUBSCRIPTION` (100; a refused batch is retried one Uic each), `QUOTE_STREAM_CLIENT_QUEUE`. Saxo's limits are documented, not yet verified on SIM (`docs/adr/0001-saxo-openapi-nordic-data-source.md`). Metrics `saxo_quote_stream_*`, alert `SaxoQuoteStreamDown`, "Quote stream" row on the Saxo dashboard.

### Companies are runtime data

Companies are registered at runtime (`nexus register` / `nexus unregister`) and
mapped in the `companies` tables. Never hard-code an individual company in code,
migrations, dashboards or docs: no seed `UPDATE`s, no per-company branches, no
per-company guide sections. Docs use placeholders (`<TICKER>`, `<slug>`); tests
may use real tickers as example fixtures. (Two early migrations seed GomSpace
and Novo Nordisk; they are applied and cannot be edited, and do nothing on a
database without those rows.)

### Recorded fixtures: do not read

Never read the files in `chronicle/tests/fixtures/mfn/e2e/`, neither the recorded
MFN feed pages (`*.json`) nor the captured events (`*.pb`). They are large raw
recordings (hundreds of KB each, protobuf is binary) and add nothing a task needs.
Everything about them (what they contain, how to re-record them, the expected
values) is in the doc comments of `chronicle/tests/announcements_e2e.rs` and
`signal/src/e2e_announcements.rs`; work from those, and regenerate the `*.pb`
files with `REFRESH_E2E_FIXTURES=1` instead of editing them.

## Commands

```bash
cargo build                  # compile all crates
cargo build -p <crate>       # compile a single crate
cargo run --bin <binary>     # run a binary
cargo test                   # run all tests
cargo test -p <crate>        # test a single crate
cargo clippy                 # lint
cargo fmt                    # format

# moon (version pinned in .prototools) runs only what a change affects; docs/guides/ci.md
moon run :test --affected --include-relations --downstream deep --upstream none   # tests of uncommitted changes
moon run :test :lint --affected --base origin/main --include-relations --downstream deep --upstream none  # the branch
moon ci --include-relations --downstream deep --upstream none   # CI mode, every task type
scripts/ci/moon-ci.sh        # what CI runs: that moon ci on the diff to origin/main; every task when in doubt
scripts/ci/test-affected.sh  # proves the selection (also check-moon-graph.py, check-cross-crate-inputs.py)
```

Without `--include-relations --downstream deep`, `moon run --affected` and
`moon ci` miss the crates that depend on a changed crate.

Plain `cargo` still works; moon only runs cargo per crate. When a crate reads a
file from another project's folder (`include_str!`/`include_bytes!`, `#[path]`,
`sqlx::migrate!("../...")` or `#[sqlx::test(migrations = "../...")]`, `CARGO_MANIFEST_DIR` joined with `..`), declare it
as an input in that crate's `moon.yml` (`/<path>/**/*` under `tasks.test.inputs`,
and `tasks.lint.inputs` if it is compiled in); `scripts/ci/check-cross-crate-inputs.py` fails otherwise.

## Infrastructure

The cluster is managed via ArgoCD (GitOps). All manifests live under `infra/`. The cluster runs on OrbStack — use the `orbstack` kubectl context.

### Layout

```
infra/
  argocd/
    apps/
      nexus-appset.yaml      # ApplicationSets — nexus-infra-charts (wildcard infra/charts/*/*, minus app namespaces and analyst) and nexus-app-charts (signal, chronicle, market, insight)
    overlays/orbstack/
      argocd-server-service.yaml  # argocd-server as a LoadBalancer, pinned to 192.168.139.11
    root-app.yaml            # Bootstrap: apply once, then ArgoCD self-manages
    README.md                # Bootstrap steps and Kafka CLI reference
  agents/                    # Claude agent definitions (backend.md, analyst.md); the conductor chart's files/agents is a symlink to it
  charts/                    # Layout: infra/charts/<namespace>/<chart>/
    nexus/
      kafka/                 # Strimzi operator + Kafka cluster CRs (NodePort 32092 external)
      postgres-operator/     # Zalando Postgres Operator (umbrella Helm chart)
      postgres/              # nexus-postgres cluster CR
      vault/                 # HashiCorp Vault standalone (umbrella Helm chart)
      external-secrets/      # External Secrets Operator + ClusterSecretStore (Vault backend)
      prometheus/            # kube-prometheus-stack umbrella (operator, Prometheus, Alertmanager, node-exporter, kube-state-metrics, nexus alert rules; Grafana disabled)
      loki/                  # Grafana Loki (SingleBinary) umbrella on Backblaze B2, 30-day retention; see docs/guides/loki.md
      pushgateway/           # Prometheus Pushgateway umbrella (CronJob metrics, ServiceMonitor, persistent); see docs/guides/metrics.md
      alloy/                 # Grafana Alloy DaemonSet shipping all pod logs to Loki; also the OTLP entry point (4317/4318, ClusterIP) forwarding traces to Tempo; see docs/guides/loki.md
      tempo/                 # Grafana Tempo (single binary) umbrella on Backblaze B2, 30-day retention, ClusterIP only; see docs/guides/tracing.md
      servicelb/             # label-only Node manifest that turns off k3s ServiceLB (MetalLB serves LoadBalancers)
    signal/
      signal/                # nexus signal service (Helm chart, Deployment)
    analyst/
      analyst/               # analyst service: Deployment, Job RBAC, prep NetworkPolicy, secrets, PodMonitor (1 replica; images tracked by Image Updater)
    chronicle/
      chronicle/             # chronicle, market and earnings CronJobs (shared Helm chart)
    market/
      market/                # legacy market CronJob chart (superseded by chronicle/)
    conductor/
      conductor/             # conductor webhook router + Hookdeck sidecars (namespace `conductor`)
```

### Images and new crates

`infra/Dockerfile` (nexus) and `infra/Dockerfile.conductor` build with cargo-chef (`ARG CARGO_CHEF_VERSION`, pinned): `cargo chef prepare` reads the real workspace and `cargo chef cook` caches the dependency layer. A new workspace crate or `[[bin]]` needs **no** Dockerfile change; only a binary the nexus runtime stage should ship needs a `COPY --from=builder` line. If that binary is in a crate the image did not ship before, add the crate to `dependsOn` of `infra/release/nexus/moon.yml`, or merges to it will not release the image (`scripts/ci/check-release-projects.py` fails until you do).

### Adding a new infrastructure component

Drop a Helm chart directory under `infra/charts/<namespace>/<chart>/` containing at minimum `Chart.yaml` and `values.yaml`. The ApplicationSet `nexus-infra-charts` picks it up through its wildcard `infra/charts/*/*` on ArgoCD's next git poll, **without image tracking** — no Application CR and no list to edit. The namespace is derived from the directory path (`infra/charts/<namespace>/`). An application whose image Image Updater should bump also needs its namespace in `nexus-app-charts` (and an `exclude: true` entry in `nexus-infra-charts`) and an `applicationRefs` entry in the `ImageUpdater` CR (`infra/charts/argocd/argocd-image-updater/templates/image-updater-cr.yaml`); never move an existing Application between the two sets (a new owner can delete and recreate it). `scripts/ci/check-argocd-chart-coverage.py` (moon task `infra/argocd:coverage`) fails when a chart folder is deployed by no ApplicationSet or by both, or a generator path matches no folder; see `infra/argocd/README.md`.

Node metrics (`node_*` from node-exporter) describe the OrbStack Linux VM that hosts the cluster, not the Mac mini's macOS.

A chart only runs against the image it pins now, so a chart change that needs something new in the image ships after that image's release, in a second PR (`docs/guides/ci.md`, `scripts/ci/check-chart-image-compat.py`).

### Releases

Images are released automatically, never by a hand-pushed tag in the normal
flow (`docs/guides/releases.md`). When `CI` passes on a push to `main`,
`.github/workflows/release-auto.yml` releases **each image whose contents
changed since its last successful release** (the newest tag of the image
whose image is on Docker Hub): `nexus` (`release.yml`, tag `v*`),
`nexus-conductor` (`release-conductor.yml`, `conductor-v*`) and
`nexus-analyst-prep` (`release-analyst-prep.yml`, `analyst-prep-v*`). A red
run releases nothing; the next green one catches up. moon decides what is
affected: one project per image, `infra/release/<image>/moon.yml` (task
`image`, never run in CI), depends on the crates whose binaries the image
holds, and through each crate's `code` task (`src/**`, `Cargo.toml`,
`build.rs`, `migrations/**`, `proto/**`; never tests or docs) on everything
below them; its other inputs are the Dockerfile, `Cargo.lock`,
`rust-toolchain.toml`, `conductor/deploy/**` or `verdict/template`,
`verdict/prep` and `infra/agents/analyst.md`. Charts, docs, `.github/**` and
`.moon/**` never release. The bump comes from the titles of the pull requests
that touched the image (`feature` minor; `bug`/`fix`/`chore`/`migration`/
`test`/`perf`/`refactor`/`docs` patch; `!` or a `## Breaking changes` section
minor below 1.0, major from 1.0; 1.0.0 only by hand). Each image has its own
concurrency group; the image is built through the workflow's `workflow_call`,
then the commit is tagged and a GitHub Release created. A failure opens the
issue `Release failed: <image> <version>`, closed by the next success. Hand
releases: push a tag, or Actions → Release → Run workflow (bump, force,
`dry_run`, `first_release` for an image none of whose tags has an image yet,
such as analyst-prep today; without it such an image fails closed); locally
`scripts/release/release.py plan` prints the plan. The
`production` environment must admit branch `main` (and tag
`analyst-prep-v*`).

### Key addresses

| Service | In-cluster | Host |
|---|---|---|
| Postgres (primary) | `nexus-postgres.nexus.svc.cluster.local:5432` | — |
| Kafka bootstrap (internal) | `nexus-kafka-bootstrap.nexus.svc.cluster.local:9092` | — |
| Kafka bootstrap (external) | — | `localhost:32092` |
| Vault | `vault.nexus.svc.cluster.local:8200` | `localhost:32200` |
| Prometheus | `prometheus-kube-prometheus-prometheus.nexus.svc.cluster.local:9090` | `localhost:32090` |
| Alertmanager (ClusterIP, not exposed) | `prometheus-kube-prometheus-alertmanager.nexus.svc.cluster.local:9093` | — |
| Loki (ClusterIP, not exposed; Grafana datasource `Loki`) | `loki.nexus.svc.cluster.local:3100` | — |
| Tempo (ClusterIP, not exposed; Grafana datasource `Tempo`; OTLP gRPC `4317`, query HTTP `3200`) | `tempo.nexus.svc.cluster.local:3200` | — |
| Alloy OTLP (ClusterIP, not exposed; services set `OTEL_EXPORTER_OTLP_ENDPOINT` to this) | `http://alloy.nexus.svc.cluster.local:4318` | — |
| Pushgateway (ClusterIP, not exposed; CronJobs POST to `/metrics/job/<job>`) | `pushgateway.nexus.svc.cluster.local:9091` | — |
| Grafana | — | `localhost:32300` |
| ArgoCD | — | `localhost:30443` |

The `localhost:` addresses are what you use from a laptop, through a port
forward. On the Mac mini itself they are not listening; there, services are
reached through MetalLB LoadBalancer IPs in `192.168.139.10-50`. Pinned:
Kafka external bootstrap `192.168.139.10:9093` (use this for `KAFKA_BROKERS` on
the host), ArgoCD `192.168.139.11`, Grafana `192.168.139.12`, Kafka broker 0
`192.168.139.13`. The pinned addresses are their own MetalLB pool
(`orbstack-pinned`, `.10-.13`, never assigned automatically; chart
`infra/charts/metallb-system/metallb-pools/`), so a new pin must be in that
range and requested with `metallb.universe.tf/loadBalancerIPs`. The others come
from `orbstack-pool` (`.14-.50`) and are reassigned when the VM restarts, so
read them with `kubectl --context orbstack get svc -A | grep LoadBalancer`.

### Postgres credential secret

Auto-created by the Zalando operator:
```
nexus.nexus-postgres.credentials.postgresql.acid.zalan.do
```
Keys: `username`, `password`.

## Session sets

`conductor` (namespace `conductor`) turns Linear and GitHub webhooks into Claude Code work. Tasks are grouped into **sets**; each set has one Claude session (resumed with `--resume`) and one git worktree.

- Issues with the same Linear label `session:<name>` form a set. An issue without a session label is a set of one.
- Names must match `^[a-z0-9][a-z0-9-]{0,62}$`. An issue with more than one `session:` label runs on its own, and a warning is logged.
- Moving an issue into Todo dispatches it to its set's session. Runs within a set are serial; different sets run in parallel, up to `CONDUCTOR_MAX_SESSIONS` (5).
- Per-pull-request sets (`gh-*`) close once their PR is merged or closed and they have been idle for 24h ("GitHub PR comment handling" below).
- When every issue in a set is Done or Canceled, conductor closes the set automatically: the worktree is removed and the registry row deleted; branches and transcripts are kept. It never closes on a failed or empty Linear answer, and never forces a dirty worktree (shown as `close blocked`).
- A task added to a set after it closed starts a fresh session.
- The model is per set. `CONDUCTOR_CLAUDE_MODEL` (chart `claude.model`) is the default; a set overrides it with a `model: <alias-or-id>` line in its `session:<name>` label's description in Linear. It is read each time the set's session is started or resumed (a live session is never switched), validated like the global value, and any problem (no label, invalid value, Linear error) falls back to the default with a warning. Sets of one and PR sets always use the default. `sessions list` shows the effective model and whether it came from the set or the default.
- All sessions share one cargo build directory, `/data/target` (`CARGO_TARGET_DIR`, chart `cargoTargetDir`; empty gives each worktree its own `target/`). Parallel builds wait on cargo's lock. A nightly CronJob, `conductor-cache-sweep` (03:30 Europe/Copenhagen, `cacheSweep.*`, NEX-324), sweeps `/data/target` (uid 1000, budget 60 GiB) and `/data/review/target` (uid 1001, 15 GiB). It runs one container per uid, each mounting only its own `subPath`, and deletes only while holding cargo's own `flock` build locks (it waits up to `lockWaitMinutes`, 20, or skips the dir for the night). It works through three rules, stopping once the dir is under budget: units of an uninstalled rustc, then units not rebuilt for `unusedDays` (14; the fingerprint mtime, because `/data` is `noatime`), then the least recently used (`incremental/` first). It also deletes leftover `worktrees/*/target` dirs not modified for 3 days. Metrics `conductor_cache_*`, alerts `ConductorCacheSweepStale` and `ConductorDataDiskFull`, "Disk" row on the Conductor dashboard; chart README, "Disk".
- Put the same label on tasks that build on the same code, and a different or no label on unrelated work.
- **Lost turns are resumed (NEX-323).** A turn whose session dies before `Stop` (container OOMKilled or restarted without a clean shutdown: found at startup, cause `pod restart`; tmux session gone while conductor runs: cause `session vanished`) is recorded `Lost`, and when its event was a task or an author follow-up (`issue_todo`, `review_feedback`, `pr_checks_failed`, `pr_checks_passed`, a PR comment) a `resume_lost` event wrapping it is queued in the same transaction at the front of the set's queue, delivered no earlier than `CONDUCTOR_LOST_RESUME_DELAY` (2m). Before delivery conductor reads the issue in Linear: anything but In Progress or Todo drops it (log line only), a Linear error keeps it queued; without `LINEAR_API_KEY` it goes ahead unchecked. The set restarts with `--resume` in the same worktree and model (a fresh session once if that fails to start), with a fixed preamble (check `git status`/`git log`, find the existing PR with `gh pr list --head <branch>`, continue, push to it, never open a second PR) before the original task. At most `CONDUCTOR_LOST_RESUME_MAX` (2, `0` off) resumes per issue in a row (`lost_resumes`, reset when a turn for it completes or it enters Todo again); past the limit one Linear comment (`Run lost N times in a row ...`) and nothing starts. Each loss comments `Run interrupted (<cause>) at <time>; resuming in <delay> (attempt k of N).` (outbox `recovery_notices`). Review sets, clean shutdowns, timeouts and operator interrupts are not resumed. `sessions list` shows the pending resume (`RESUME` column); metrics `conductor_lost_turns_total{path}`, `conductor_lost_resume_total{outcome}`, row "Lost turns" on the Conductor dashboard; chart README, "Lost turns are resumed".
- Metrics (`conductor_*`, port 9464, own `PodMonitor`) and alerts are on the Grafana dashboard "Conductor" (folder Nexus).

### Who changes an issue's state

Agents keep exactly one state change: Todo -> In Progress when they start a task or a send-back. They tell conductor their work is finished through the pull request's draft / ready for review flag (GitHub MCP, never `gh`). Conductor does every later move.

| Transition | Who | When |
| -- | -- | -- |
| Backlog -> Todo | Human | Dispatches the task to its set. |
| Todo -> In Progress | **Agent** | When it starts a task, or a send-back. This is the agent's only state change. |
| Todo / In Progress -> In Review | **Conductor** | The PR is ready for review and its head is green (NEX-295). |
| In Review -> Todo | Conductor | A review send-back. |
| In Review -> Todo / In Progress | Conductor | The CI gate bounces a move into In Review that a human made by hand on a red or pending PR. |
| In Review -> Done | Merge (human) | Unchanged. |
| Any -> Canceled, any move by hand | Human | A hand move into In Review still goes through the CI gate. |

When every check run on the head of an open PR has completed (`conductor/src/review/pr_checks.rs`): a **ready** PR that is green moves its issue (Todo / In Progress) to In Review, once per head, only if the head was not sent back by a review and its checks completed after the issue entered its current state; a **draft** that is green wakes the owning set with `pr_checks_passed`; **red** on any PR wakes it with `pr_checks_failed`, leaving the state alone. `ready_for_review` is a new chance to promote the head. Issues in the CI gate's watch are left to the gate; PRs no set owns, review sets, closed PRs and issues in In Review, Done or Canceled are ignored. At most one action per `(repo, pr_number, head_sha)` (`pr_checks_actions`), metric `conductor_pr_checks_total{outcome}`; details in the conductor chart README, "Pull request CI results".

### Reviews

- An issue moving **into** `In Review` (`CONDUCTOR_REVIEW_STATE`, a real transition) gets an automatic review: a fresh session, agent `reviewer`, model `CONDUCTOR_REVIEW_MODEL` (`opus`), in its own set `review-<identifier>` with a standalone clone detached at the PR head (`/data/review/checkouts/review-<identifier>`, created by the switch's `--checkout` mode as uid 1001, owned by 1001 and read-only to the author), reviews every open PR attached to the issue. Reviews have their own slots (`CONDUCTOR_MAX_REVIEW_SESSIONS`, 1), apart from `CONDUCTOR_MAX_SESSIONS`; a turn longer than `CONDUCTOR_REVIEW_TIMEOUT` (45m) fails.
- The reviewer writes `.review/verdict.json`; conductor does the side effects: `changes_requested` posts `Review send-back k of N` in Linear and moves the issue to Todo (the author's set picks it up), `approve` comments and leaves it in review; a failed review only comments. The review set is closed after every verdict.
- The limit: after `CONDUCTOR_REVIEW_MAX_ITERATIONS` (3) send-backs, entering review starts no review; the PR gets `needs-human` and Linear one comment. A `/review` comment on the PR from a `GITHUB_WEBHOOK_USERS` login, or adding the `review` label, queues a review at any time and is not sent to the author.
- Review comments and state changes in Linear are made by the reviewer's OAuth app (Annette, client credentials `REVIEW_LINEAR_CLIENT_ID`/`REVIEW_LINEAR_CLIENT_SECRET`), else `LINEAR_API_KEY`. Comments by `CONDUCTOR_REVIEW_BOT_LOGIN` are never dispatched.
- On GitHub the reviewer is a second GitHub App (Annette, `REVIEW_GITHUB_APP_ID`/`_INSTALLATION_ID`/`_PRIVATE_KEY`; so she can approve the author app's PRs; her session only ever holds a Contents-read token and never the key, so it cannot push, see below). The entrypoint prepares her identity in `CONDUCTOR_REVIEW_IDENTITY_DIR` (`/data/review/identity`) and reads her bot login from the app. **A review session runs as another uid (1001 `reviewer`), never as the author:** its pane starts `conductor-review-launch`, which goes through `conductor-review-switch` (a file-capability helper that can only become uid 1001) to `conductor-review-session`, in `--permission-mode dontAsk` with `conductor/deploy/reviewer-settings.json`. As 1001 it cannot read the author's home, GitHub App key, credential cache or any process environment, nor write author worktrees; it has its own review checkout under `/data/review/checkouts` (a standalone clone made and owned by 1001, never a `git worktree`; the author uid can read but not change it, and conductor never runs git inside it), `HOME`, `CARGO_HOME` and `CARGO_TARGET_DIR` under `/data/review`. It runs `git`, `cargo` and `gh` only through the argument-checking wrappers `conductor-review-git|cargo|gh` (no `gh api`), and its Linear MCP uses `LINEAR_API_KEY` (or the optional `REVIEW_LINEAR_READ_API_KEY`) with the Linear write tools denied; the key is readable by the session, an accepted risk. It **fails closed**: a review whose identity is not ready (`identity/not-ready` holds the reason) starts no session, posts `Review not started: the reviewer identity is not ready (<reason>)` in Linear and leaves the issue in review; there is no fallback to the author app, and a review never gets `--dangerously-skip-permissions`. Conductor acts on a verdict only if `.review/verdict.json` belongs to uid 1001 and is not writable by others, and every `review_id` in it exists on that PR on GitHub, was posted by Annette's bot login and is on the verdict's `head_sha`; otherwise the review fails (Linear comment, no state change, `conductor_review_verdicts_rejected_total`). Her instructions are `infra/agents/reviewer.md`; how the author handles a send-back is in `infra/agents/backend.md` ("When a task comes back from review"). GitHub cannot request a review from an app, so a manual review is also started by adding the `review` label (`CONDUCTOR_REVIEW_LABEL`, chart `review.label`, empty turns it off) to the PR: a `pull_request` `labeled` event from a `GITHUB_WEBHOOK_USERS` login queues it like `/review`, and conductor then removes the label.
- **Every posted review is answered.** The limit only stops new automatic reviews; every posted review is answered. An approval with non-blocking findings and a discarded verdict with a posted review reach the author as `review_feedback` (below, "GitHub PR comment handling"); neither moves the issue. Conductor changes the review flow's labels (removing `review`, adding and removing `needs-human`) as Annette's installation, not the author app's; if her identity is not ready it falls back to the author app with a warning and `conductor_review_label_identity_fallback_total`.
- **Who is reviewed.** A review session runs the pull request's code and reads its text, so only a pull request whose GitHub author is allowed is reviewed: a login in `GITHUB_WEBHOOK_USERS` (the same list and parser as the comment filter) or the author app's own bot login (read from the app at startup, overridable with `CONDUCTOR_AUTHOR_BOT_LOGIN`; never added to `GITHUB_WEBHOOK_USERS`, which would route the agent's own comments back to it). Case-insensitive, checked at trigger time for every trigger (In Review, `/review`, the `review` label), before the CI gate and any side effect; other pull requests are skipped with a Linear comment, and with none left no review starts (`conductor_review_skipped_total{reason="author_not_allowed"}`).
- **Annette's tokens and key (NEX-298).** Her app has Contents read and write (GitHub lets only someone with write access resolve a conversation), but her review session never holds anything that can use it. Her private key is readable by conductor's uid only (`$HOME/.config/review-app/private-key.pem`, 0600); no copy exists under `/data/review`, and the entrypoint deletes the old `identity/private-key.pem` and `app.env`. Before each session conductor mints an installation token limited to `contents: read`, `pull_requests: write`, `issues: read`, `metadata: read` (the credential helper's `token` mode with `GITHUB_APP_PERMISSIONS`), rejects a response with `contents` above read or any `administration`/`workflows` permission (fail closed: `Review not started: the reviewer identity is not ready (...)`, `conductor_review_token_rejected_total`), and writes it to `identity/token`, renewed every 30 minutes; `github-mcp-server` gets it as `GITHUB_PERSONAL_ACCESS_TOKEN` through `conductor-review-github-mcp` (read once at start, so the timeout bound keeps it valid), the git credential helper and `conductor-review-gh` read the file per call. `.review/verdict.json` may carry `resolved_threads` (`PRRT_…` per PR); after the verdict passes its checks conductor resolves them with a per-verdict in-memory token limited to `contents: write` and `pull_requests: write`, only for threads on that PR whose first comment is Annette's and that are unresolved (`conductor_review_threads_resolved_total{outcome}`); failures are listed in the Linear comment, never fail the review. **Rollout order:** deploy with the app on Contents read-only, check `/data/review` holds no key and the identity is ready, only then grant Contents read and write (chart README, "Tokens and the private key").
- `scripts/conductor reviews list` shows send-backs, last verdict and time per issue; `scripts/conductor reviews reset <identifier>` sets send-backs to 0. `CONDUCTOR_REVIEW_ENABLED=false` turns every trigger off (chart default `true` since NEX-285 closed the reviewer sandbox boundary findings from PR 325; conductor keeps reviews off when `CONDUCTOR_REVIEW_IDENTITY_DIR` is unset). Only pull requests of `CONDUCTOR_REVIEW_REPO` (default: the `origin` repository) are reviewed; an automatic review acts on its verdict only while the issue is still `In Review`; the send-back is counted when its comment is posted; the limit notice is posted once per send-back count. Details in `infra/charts/conductor/conductor/README.md`, "Reviews".

#### CI gate

- No review starts for an issue whose PR checks are not all green (`conductor/src/review/ci_gate.rs`, called from `Reviews::trigger` before anything is created, and again right before queueing). Green means every check run on the head of every open PR is `completed` with `success`, `neutral` or `skipped`; no check runs yet is pending; a GitHub error counts as not green.
- An issue entering `In Review` is bounced: pending or unreadable -> **In Progress** with `CI not finished on <repo> PR <n>; moved back until it passes.` and a row in `ci_watch`; failed -> **Todo** with the failed checks and log links (`send_backs` unchanged). Conductor's own moves are never gated; only entries into In Review.
- A watched issue whose checks all turn green is moved to In Review by conductor (the move runs through the gate again). A failure sends it to Todo and ends the watch; a push resets the watch to the new head; Done/Canceled or closed PRs drop it; an issue moved by hand is left alone; after `CONDUCTOR_CI_MAX_WAIT` (2h) conductor comments and stops watching.
- Driven by GitHub `check_suite` / `check_run` (`completed`) and `pull_request` `synchronize` events, with a poll every `CONDUCTOR_CI_POLL_INTERVAL` (60s) as the fallback. **Subscribe the GitHub App and the Hookdeck source `github` to `check_suite`, `check_run` and `pull_request`** (the App also needs the Checks: read permission).
- `/review` skips the gate. Metrics `conductor_ci_gate_total{outcome}` (`green`, `pending`, `failed`, `promoted`, `timeout`, `github_error`) and `conductor_ci_watch_issues`; row "CI gate" on the Conductor dashboard.

### Live sessions

Each set is an interactive Claude running in a tmux session inside the pod.

- Any number of people can attach at once. Attach is read-write by default; use `--read-only` to watch.
- Detach with `Ctrl-a d` (the pod's tmux prefix is `Ctrl-a`; press it twice inside a local tmux that also uses `Ctrl-a`).
- A prompt you type is your turn: the set becomes busy, and conductor waits for it to finish before pasting the next task.
- `delivery blocked` means a pasted task was not confirmed. Attach, check the input box, then `release`.

### Operator commands

Conductor only runs in the pod, so use the wrapper, which `kubectl exec`s into it:

```bash
scripts/conductor sessions list [--json]       # live sets and their state
scripts/conductor sessions list --closed       # recently closed sets (audit trail)
scripts/conductor sessions attach <set> [--read-only]
scripts/conductor sessions interrupt <set>     # Escape: interrupt the current turn, session stays alive
scripts/conductor sessions release <set>       # clear delivery blocked / a stuck state
scripts/conductor sessions kill <set> [--drain]  # kill the tmux session; --drain also discards queued events
scripts/conductor sessions reset <set>         # fresh Claude conversation, keeps the worktree
scripts/conductor sessions close <set> [--force] # remove worktree and forget the set; --force detaches clients, kills a running turn, discards queued events and uncommitted changes
```

Rotate conductor's Claude token from your own machine with `nexus conductor claude-token` (`--wait` for busy sets, `--force`, `--dry-run`): it runs `claude setup-token`, patches Vault, syncs the ExternalSecret, restarts the pod and registers the estimated expiry (`CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT`); chart README, "Rotating the token".

## GitHub PR comment handling

GitHub PR comments arrive as channel events (`pr_comment` or `pr_review_comment`) with fields: `repo`, `pr_number`, `comment_id`, `body`, and (for review comments) `file_path`.

When a comment arrives, apply this decision process:

1. **Clear and actionable** — implement the fix on the PR branch, push it, reply on the comment describing what was changed and why, then resolve the thread using `pull_request_review_write` with `method: resolve_thread`.
2. **Unclear or ambiguous** — reply asking a focused question about what specifically should change. Do not guess or make changes.
3. **Does not make sense** — reply explaining why the current code is correct and the comment does not apply.

Three more channel events are queued by conductor itself for the set that owns the PR branch (never for a `gh-<repo>-pr-<n>` set) when every check run on a head has finished (the first two): `pr_checks_failed` (any PR; fields `repo`, `pr_number`, `head_ref`, `head_sha`, `issue`, and `failed_runs`, each with `name` and `html_url`) and `pr_checks_passed` (draft PRs only; the same fields without `failed_runs`). At most one per head. The agent fixes and pushes on failure, and continues its work (or marks the PR ready) on a pass; neither changes the issue's state (`infra/agents/backend.md`). The third is `review_feedback` (NEX-296), queued when a verdict is applied, not on CI, for the owning set (never a `gh-<repo>-pr-<n>` set, never for a closed PR) when Annette posted a review that does not send the issue back: an `approve` verdict with `non_blocking > 0`, or a discarded verdict whose GitHub review was posted; fields `repo`, `pr_number`, `head_sha`, `review_id`, `review_url`, `blocking`, `non_blocking`, `verdict`, `issue`, `discarded`, `discarded_reason`. Once per `review_id` (`review_feedback_sent`), no state change, no send-back counted; the agent replies on every thread ("When Annette approves with comments"). Metric `conductor_review_feedback_total{reason}`.

Comments are routed to the set whose worktree produced the PR branch. A PR that no set owns gets a `gh-<repo>-pr-<n>` set (its repo and number are stored on the set, `pr_repo`/`pr_number`). The close sweep (`CONDUCTOR_CLOSE_SWEEP_MINS`) closes it automatically (NEX-325) once three things hold: the PR is merged or closed (read from GitHub through the author app), the set has been idle with nothing queued for `CONDUCTOR_PR_SET_CLOSE_GRACE` (24h), and no client is attached. It goes through the same `closing.rs` auto close: never forced, queued events never discarded, a dirty worktree shown as `close blocked`. A GitHub error or unknown PR never closes; the next sweep retries. A set made before the PR was stored is matched only when its slug equals `fallback_key(<CONDUCTOR_REVIEW_REPO>, n)`; any other is still closed with `scripts/conductor sessions close`. A new comment after the close starts a fresh set. Metric `conductor_set_closes_total{kind="pr"}`.

Never silently ignore a comment. Always reply.

Comments are dispatched only from `GITHUB_WEBHOOK_USERS`. Reviews use that same list **plus** the author app's own bot login, and only for deciding whose pull requests are reviewed ("Reviews" above); the bot is never a watched user.

## Metrics retention

Prometheus keeps 14 days of full-detail metrics (`retention: 14d`, plus `retentionSize: 9GB` as a hard cap) on a 20Gi `local-path` PVC; Alertmanager has a 1Gi PVC. A Thanos sidecar uploads every 2-hour block to the Backblaze B2 bucket `nexus-metrics`, where the compactor keeps raw data 14 days, 5-minute data 30 days and 1-hour data 90 days, then deletes it (`docs/guides/metrics-longterm.md`). Grafana datasource `Thanos` (`nexus-thanos`) queries both; `Prometheus` stays the default. Data survives pod restarts. **Deleting the PVC deletes the last 14 days of local history** (B2 keeps everything uploaded). `local-path` does not enforce PVC size, hence the size cap.
