# Metrics

Every service records metrics with the `metrics` facade (`metrics::counter!`,
`gauge!`, `histogram!`). The `telemetry` crate installs the exporter. Prometheus
(kube-prometheus-stack) scrapes long-running services and a Pushgateway receives
the metrics of short-lived CronJobs.

## Long-running services (scrape)

Call once at startup, before recording anything:

```rust
telemetry::serve("signal", 9464).await?;
```

* Serves `GET /metrics` on `0.0.0.0:<port>` and sets `nexus_build_info{service, version} = 1`.
* Errors (never panics) if a global recorder is already installed or the port is taken.
* Port `9464`, container port named `metrics`. Never expose it through a Service that
  faces the internet; Prometheus reaches the pod directly.
* Scrape it with a `PodMonitor` in the service's own chart (`jobLabel: app` makes the `job`
  label the pod's `app` label). Prometheus selects PodMonitors, ServiceMonitors, Probes and
  ScrapeConfigs in every namespace; do not add `additionalScrapeConfigs`. Example:
  `infra/charts/chronicle/chronicle/templates/podmonitor-nordic-live.yaml`.

The endpoint is a minimal handler on tokio instead of the exporter's `http-listener`
feature, which would add hyper's server stack and `ipnet` to every service.

## CronJobs (push)

```rust
let batch = telemetry::batch("market")?;
let result = run().await;
batch.finish(result.as_ref().map(|_| ())).await;
result
```

`finish` sets `nexus_job_last_run_timestamp_seconds`, `nexus_job_last_run_success` (1/0),
`nexus_job_duration_seconds` and, on success only, `nexus_job_last_success_timestamp_seconds`
(all `{job}`), then pushes everything recorded during the run with one HTTP **POST** to
`$PUSHGATEWAY_URL/metrics/job/<job>` (10 s timeout, one immediate retry, only for a transport error, 408, 429 or 5xx; other 4xx fail at once).

* POST, never PUT: PUT replaces every metric in the group, which would erase
  `last_success_timestamp` after a failed run. The exporter's own `push-gateway` feature
  uses PUT and pushes periodically, so it is not used.
* No `PUSHGATEWAY_URL`: one `warn!`, no push. A failed push is logged at `error` and never
  changes the job's exit code.
* Set `PUSHGATEWAY_URL=http://pushgateway.nexus.svc.cluster.local:9091` on the CronJob.

**Pushed values describe the last run.** Read them as gauges; never `rate()` or `increase()`
them. A pushed series keeps its last value until the next run replaces it.

### saxo-stream

Keeps its own hand-written `/metrics` route (the health server is shared with `/tokens`), and
sets `nexus_build_info{service="saxo-stream"}` by hand. Series: the original four
(`saxo_refresh_token_seconds_remaining`, `saxo_refresh_token_failures_total`,
`saxo_daily_bars_last_success_timestamp`, `saxo_daily_bars_failures_total`) plus
`saxo_token_refreshes_total{outcome}`, `saxo_daily_bars_sweep_duration_seconds` (histogram),
`saxo_daily_bars_sweep_instruments`, `saxo_daily_bars_published_total{exchange_mic}` (recent days are
re-published every sweep), `saxo_daily_bars_backfills_total{outcome}`,
`saxo_daily_bars_latest_date_timestamp_seconds{ticker,exchange_mic}` (midnight UTC of the newest bar),
`saxo_api_requests_total{endpoint,status_class}`, `saxo_api_request_duration_seconds{endpoint}` and
`saxo_api_rate_limited_total`, and (NEX-337) `saxo_unresolved_instruments` (registered companies on
`SAXO_MICS` that Saxo could not resolve to a Uic, so no daily bars and no quotes) with
`saxo_instrument_unresolved{ticker,exchange_mic}` (1 while that company is unresolved, 0 once it
resolves or is unregistered), both set at each company reload: at startup, on every registration on
`company.tickers`, every `COMPANY_RELOAD_INTERVAL` (5 minutes) and at the start of each daily-bar
sweep. `endpoint` is `token`, `chart`, `instruments`, `infoprices`,
`infoprice_subscriptions` (streaming subscribe/delete) or `streaming_authorize`;
`status_class` is `2xx`, `4xx`, `5xx` or `error` (no response). The HTTP series are recorded in
`alpha::saxo`.

The internal quote endpoint (`GET /quote` on `QUOTE_PORT`, NEX-249) adds
`saxo_quote_requests_total{outcome}` (`ok`, `not_found`, `no_token`, `rate_limited`, `saxo_error`,
`bad_request`), the histograms `saxo_quote_seconds` (our total time, Saxo included) and
`saxo_quote_upstream_seconds` (Saxo only), buckets 1 ms to 2.5 s, and
`saxo_quote_instruments` (registered companies with a Uic in the quote map). Our own overhead is
the difference of the two histograms; the target is p99 under 300 ms in all, under 5 ms of it ours.

The 1-minute bars endpoint (`GET /bars` on `QUOTE_PORT`, NEX-313, test runs only) adds
`saxo_bars_requests_total{outcome}` (`ok`, `not_found`, `no_token`, `rate_limited`, `saxo_error`,
`bad_request`, `before_available_history`, `unreadable`, `timeout`; `before_available_history` also when Saxo
refuses a range older than its 36 months of minute bars, `400 RequestNotAllowed`, which is not a failure and
not in `saxo_bars_failures_total`, NEX-368) and the histogram `saxo_bars_request_seconds`
(our total time, every Saxo page included; buckets 50 ms to 10 s; a request over its 5 s deadline answers 503 `timeout`). Its Saxo calls also count in
`saxo_api_requests_total{endpoint="chart"}`. `saxo_bars_failures_total{status}` (NEX-336) counts the failed
Saxo calls behind it (chart pages and the decimals' info price) by Saxo's HTTP status (`404`, `502`, ...,
`429`), or `no_response`, `unreadable`, `timeout`; a `404` is a chart API version the gateway does not serve
(`SAXO_CHART_VERSION`, default `v3`). The error body names the cause (`"cause": "Saxo chart API 404 Not
Found"`), which a test run reports as `no bars: <cause>`. Alert `SaxoBarsFailing` (warning): every
`/bars` request of the last hour failed at Saxo (`saxo_error`, `rate_limited`, `unreadable`, `timeout`) and
at least one did. Row "1-minute bars" on the Saxo dashboard.

The streaming quotes (`GET /quotes/stream` on `QUOTE_PORT`, NEX-270) add:

| Series | Type | Meaning |
|---|---|---|
| `saxo_quote_stream_connected` | gauge | 1 while the Saxo streaming connection is up and every subscription made since (re)connecting has its snapshot; 0 while down, reconnecting, idle or without a token |
| `saxo_quote_stream_reconnects_total` | counter | Saxo connections lost (socket error, close, `_disconnect`, no message within the inactivity timeout plus `SAXO_STREAM_HEARTBEAT_TIMEOUT` while subscribed) and reopened |
| `saxo_quote_stream_reauthorize_failures_total` | counter | failed PUTs of a rotated token to the streaming authorize URL (retried with exponential backoff) |
| `saxo_quote_stream_updates_total` | counter | instrument updates merged from Saxo (snapshot entries and deltas) |
| `saxo_quote_stream_watched_instruments` | gauge | pairs in the union of every client's watch list |
| `saxo_quote_stream_clients` | gauge | connected `/quotes/stream` clients |
| `saxo_quote_stream_client_closed_total{reason}` | counter | clients gone: `client` (it left), `slow_consumer` (queue full for 5 s even after coalescing), `send_failed` |
| `saxo_quote_stream_fanout_seconds` | histogram | Saxo frame received to the quote written to a client's socket, buckets 0.1 ms to 0.5 s; target p99 under 5 ms |
| `saxo_quote_stream_saxo_lag_seconds` | histogram | `received_at - saxo_time` (Saxo's `LastUpdated`) per update, buckets 10 ms to 60 s; includes Saxo's push delay, and a delayed feed shows here |

Alerts: `SaxoQuoteStreamDown` (watched instruments but not connected for 2 minutes, Mon–Fri
07:00–17:00 UTC) and `SaxoQuoteStreamReauthFailing` (3 or more failed re-authorizations in 10 minutes).
`SaxoInstrumentUnresolved` (warning) fires when `saxo_unresolved_instruments` has been above 0 for
15 minutes; the fix is usually `nexus register <TICKER> --mic <MIC> --isin <ISIN>`
(`docs/guides/nordic-companies.md`, "Share-class tickers").

A deregistered ticker keeps no stale series: on every sweep, instruments that had a freshness gauge
and are no longer registered are set to 0 (the `metrics` crate cannot delete a series) and
`SaxoDailyBarsStaleInstrument` ignores 0. They stay at 0 until the pod restarts.
Alerts: `SaxoDailyBarsStaleInstrument` (latest bar > 4 days, weekdays from 18:00 UTC),
`SaxoApiRateLimited` (> 5 429s in 30 minutes).

### Run helper

`telemetry::run_batch(job, body)` does `batch` + `finish` around a future, so an early `?` or an
error can never skip the push; it returns the body's result unchanged. Every chronicle CronJob
binary uses it (`main` -> `run_job` -> `run_batch(JOB, run(args))`), and each has a test that a
forced error still pushes a failed run. `Ok(_)` of any value counts as a successful run: a partial
failure (some companies failed, exit code non-zero) still updates `last_success` and shows up in
`*_companies_total{outcome="failed"}` instead.

### Conductor cache sweep

The nightly `conductor-cache-sweep` CronJob (NEX-324) pushes one job per container: `conductor-cache-sweep-author` and `conductor-cache-sweep-review`. Two jobs because a POST replaces every series of a metric name within its group. Each pushes `conductor_cache_bytes{path,phase}` (`before`, `after`), `conductor_cache_removed_bytes_total{path,rule}` (`old_toolchain`, `unused`, `budget`, `stale_worktree`; this run's bytes, zero included), `conductor_cache_sweep_skipped_total{path,reason="locked"}` and `conductor_cache_sweep_last_success_timestamp` (only when every removal succeeded), plus the usual `nexus_job_*`. Rules and alerts are in the conductor chart README, "Disk".

### Chronicle jobs

| Job | Run metrics (last run) |
|---|---|
| `chronicle`, `market`, `earnings`, `filings` | `<job>_items_fetched_total`, `<job>_events_published_total`, `<job>_api_errors_total{status_class}` (`4xx`, `5xx`, `network`, `other`). Units: filings found (8-K), bars, earnings records, Form 4 filings; published `EarningsEvent`s, bars, `UnifiedInsiderTransaction`s |
| `pdmr` | `pdmr_rows_fetched_total`, `pdmr_transactions_published_total`, `pdmr_parse_errors_total`, gauge `pdmr_companies_without_issuer` |
| `nordic-reports` | `nordic_reports_companies_total{outcome}`, `nordic_reports_items_seen_total`, `nordic_reports_events_published_total{event_type}`, `nordic_reports_calendar_refreshes_total{outcome}`, `nordic_mar_*{exchange_mic,country}` (managers' transaction releases of Finnish and Danish companies: `nordic_mar_transactions_published_total`, `nordic_mar_parse_errors_total` (only releases the run reads for the first time, after the company's cursor; every one with `--backfill`, NEX-303), `nordic_mar_suspicious_zero_price_total`, `nordic_mar_form_not_in_text_total` (the form is only in a PDF attachment), `nordic_mar_unsupported_form_total` (the older Danish short form without a unit price); `country` is `FI` or `DK`) |
| `nordic-calendar` | `nordic_calendar_companies_total{outcome}` (`published`, `unchanged`, `no_slug`, `failed`), `nordic_calendar_upcoming_reports` |

`nordic-reports --backfill` and `--insiders-only` are manual runs and push as job
`nordic-reports-backfill`, so they never replace the daily job's `last_success`. The backfill has no
staleness alert. Dashboard `Chronicle Jobs`; alerts group `nexus.chronicle-jobs`:
`ChronicleJobStale` (30 h daily jobs, 78 h weekday jobs `market`/`filings`/`pdmr`),
`ChronicleJobNeverSucceeded` (no `last_success` series 48 h / 78 h after the rules load),
`ChronicleJobPartialFailure`, `NordicMarParseErrors`. `ChronicleJobFailed` (Kubernetes Job failed)
is kept next to `NexusJobLastRunFailed`: only the former sees a job that died before it could push.

### nordic-live: WebSocket connections

The connections to MFN's WebSocket (`chronicle_lib::nordic::live`): the rotation (NEX-379) and the pings
(NEX-376). See `docs/guides/nordic-companies.md`, "Connection rotation".

| Metric | Meaning |
|---|---|
| `nordic_live_connected` | Open connections: 0, 1, or 2 while the next one replaces the current one |
| `nordic_live_rotations_total{outcome}` | `handed_over`: the next connection was up before the current one ended (about 320 a day). `open_failed`: a rotation's connect attempt failed or timed out (10 s); it is retried while the current connection is up |
| `nordic_live_uncovered_seconds_total` | Seconds without any open connection, added when a connection comes up again; the time before the first connection after startup is not counted. Exported as a gauge, because the `metrics` crate's counters hold whole numbers and a gap is usually a fraction of a second; it only grows, so use `increase()` as on a counter |
| `nordic_live_reconnects_total{reason}` | Ended connections and failed connects. `rotated`: ended after its replacement was up, expected. `error`, `timeout`, `other`: a real loss, or a connect that failed while no connection was open. `server_close_3000`: MFN asked for a reconnect |
| `nordic_live_duplicate_items_total{path}` | Items of registered companies dropped because their news id was seen before, read from the `socket` (normally the second copy in a rotation's overlap) or by the `catch_up` |
| `nordic_live_pings_sent_total` | Pings sent |
| `nordic_live_pong_timeouts_total` | Connections dropped because a ping had no pong within 2 intervals; also counted as a `timeout` reconnect (`rotated` if its replacement was up) |
| `nordic_live_pong_seconds` | Time from a ping to its pong (buckets 10 ms to 60 s) |

Alerts (group `nexus.nordic-live`): `NordicLiveDisconnected` (`nordic_live_connected == 0` for 10 minutes) and
`NordicLiveSocketGaps` (in one hour, more than 5 uncovered seconds or more than 6 reconnects with a reason other than
`rotated`).

### nordic-live: Finnish and Danish insider transactions

The live path of Finnish (NEX-279) and Danish (NEX-282) managers' transactions
(`chronicle_lib::nordic::live_insiders`),
on nordic-live's `/metrics` and the `Nordic Live` dashboard:

| Metric | Meaning |
|---|---|
| `nordic_live_insider_transactions_total{outcome,country}` | `country` is `FI` or `DK` (NEX-282). `published`: one per message acknowledged on `insider.transactions`. Per release: `parse_error` (no transaction parsed), `form_not_in_text` (the form is only in a PDF attachment), `unsupported_form` (the older Danish short form), `skipped` (before MAR, another language, or a zero price on a buy or sell), `conflict` (a release with this reference was already sent with other trades: the other language copy parsed differently, or a correction reused the reference; the reference is the MAR reference number in Finland and a fingerprint of the release's trades in Denmark, whose template has none; not published), `dropped` (the queue was full or closed), `failed` (a message given up on after 5 minutes of retries). Dropped and failed ones are recovered by the 22:00 `nordic-reports` poll. Live sees one copy at a time, so a copy that does not parse counts as `parse_error` even when its twin in the other language was published; the poll does not count that case. `parse_error` therefore reads higher live than `nordic_mar_parse_errors_total` |
| `nordic_classifier_tag_conflicts_total{direction}` | `nordic-live` and the `nordic-reports` push (NEX-357): items of registered companies whose MFN `sub:` tags and title disagree about being a report; the tags decided. `tag_says_report` (tagged `sub:report*`, the title alone is no report, for example the annual report document; expected), `title_says_report` (tagged another `sub:` family, the title reads like a report: watch this one, a real report MFN tagged `sub:ci:other` would be missed), `both_tag_families` (`sub:ci*` and `sub:report*`: not a report). Each is logged with the news id. The poll and the live catch-up can count the same item |
| `nordic_live_insider_latency_seconds` | Receive time to Kafka acknowledgement per published message (buckets 5 ms to 30 s) |
| `nordic_live_insider_queue_depth` | Releases waiting in the insider queue (capacity 1 000) |

### nordic-live: Inderes newsrooms

The poller of Inderes newsrooms (NEX-362, `chronicle_lib::nordic::live_inderes`), on nordic-live's
`/metrics` and the `Nordic Live` dashboard:

| Metric | Meaning |
|---|---|
| `nordic_live_inderes_polls_total{outcome}` | One per poll of one company: `ok`, `first` (the company's first poll: watermark set to now, nothing published), `unauthorized` (the token was refused again after reading it anew), `rate_limited` (a 429: every company pauses for its `Retry-After`, 60 s without one, at most 5 minutes), `error` (a request failed, timed out or answered 5xx), `invalid` (the list is not of the expected shape, logged once per company). After any outcome but `ok`/`first` the company backs off: its interval doubled per failure in a row, at most 5 minutes |
| `nordic_live_inderes_items_total{outcome}` | Per listed entry or language version: `published` (handed to the announcement path), `regulatory_skipped` (`STOCK_EXCHANGE_RELEASE`, which MFN carries), `cision_skipped` (the id is not a UUID: a release distributed by Cision, which MFN carries from Cision under its own news id), `future` (dated after now, never published early; counted once), `duplicate` (an id the socket, the catch-up or another language version already had), `invalid` (an entry or text of an unexpected shape, or a release or translation answering a permanent 4xx such as 404; skipped, never holding the watermark back) |
| `nordic_live_inderes_publish_to_emit_seconds` | Inderes's `publishedAt` to the Kafka acknowledgement of the `company_announcement` (buckets 1 s to 15 min): the poll interval, Inderes's own delay before it lists the item, and the two requests |
| `nordic_live_inderes_last_success_timestamp_seconds{ticker,exchange_mic}` | Unix time of the company's last successful poll (`ok` or `first`) |
| `nordic_live_inderes_polling_hours{ticker,exchange_mic}` | 1 from 06:00 to 23:00 in the company's exchange's time zone on its trading days (polled every 5 s), 0 otherwise (every 60 s) |
| `nordic_live_inderes_companies` | Companies with an `inderes_widget_id` being polled |

Alert `NordicLiveInderesStale` (group `nexus.nordic-live`): a company's last
successful poll is more than 10 minutes old while its `nordic_live_inderes_polling_hours` is 1, for 2 minutes.

## Conventions

**Names:** `<service>_<subject>_<unit>`. Counters end in `_total`, durations are histograms
in `_seconds`, timestamps are gauges ending in `_timestamp_seconds`.

**Labels:** bounded values only, such as `topic`, `event_type`, `outcome`, `job`,
`exchange_mic`, `tool`, `reason`. Never a news id, URL, error message or user input.
`ticker` is allowed only on per-company freshness gauges, which are bounded by the
registered companies.

**Dashboards:** one per service as
`infra/charts/nexus/grafana/templates/dashboard-<service>.yaml`, following the existing
ConfigMaps (folder "Nexus", Prometheus datasource uid `nexus-prometheus`). The generic
`Nexus Overview` dashboard already lists every scraped service (`up`, `nexus_build_info`),
pod restarts, every pushed job and Kafka consumer lag.

**Alerts:** added to `infra/charts/nexus/prometheus/rules/nexus.rules.yml`, each with a test
in one of the three test files below. Generic alerts: `NexusScrapeTargetDown` (any target in the app
namespaces down for 5 m) and `NexusJobLastRunFailed`.

### Alert tests

`promtool test rules` evaluates **every** rule at **every** step of the file's
`evaluation_interval`, from the group's start up to its last `eval_time`, and a
step costs about 2-3 ms (all the rules), plus about 15 ms per test group. So a
test costs its horizon divided by the step: a 20-day test on a 1-minute step is
28,800 steps, a minute or more of CI. The tests are split by step, in
`infra/charts/nexus/prometheus/rules/`:

| File | Step | For tests that |
|---|---|---|
| `nexus.rules.test.yml` | 1m | need minute precision (a `for:` under 5m or not a multiple of it, `eval_time`s a minute apart) and at most a few hours of evaluation. The default. |
| `nexus.rules.5m.test.yml` | 5m | need hours, and whose alert's `for:` is a multiple of 5m (or none), whose range selectors are 10m or longer, and whose `eval_time`s are multiples of 5m. |
| `nexus.rules.1h.test.yml` | 1h | need days, and whose alert's `for:` is a multiple of 1h (or none), with no range selector under 2h and whole-hour `eval_time`s. |

A test's series use its file's step (`'a+bxN'` adds `b` per step), so when a
test moves to a coarser file, scale `b` and `N` (`'0+60x300'` at 1m is
`'0+300x60'` at 5m) and check that every `eval_time` lands on a step: one
between steps is checked against the step before it. An alert whose `for:` the
step cannot reach (`for: 5m` on a 10m step) is tested in a finer file.

A long horizon that is idle until shortly before the instant checked (a
weekend, a constant timestamp, a time-of-day window) does not need a coarser
file: start the group later with `start_timestamp` (seconds since 1970-01-01
00:00 UTC, a Thursday; `eval_time` and `time()` count from it) and give the
series their values at that instant. Leave enough before the first `eval_time`
for the rule's `for:` and its range selectors, so a silent case would still
fire if its condition held. Comment the absolute time next to each such
`eval_time` (`eval_time: 1h # Sat 10:00 (58h)`).

The moon task `infra/charts/nexus/prometheus:rules` (`test-rules.sh`) runs
`promtool check rules` and the three files as parallel `promtool` processes,
with the `promtool` of `PROMETHEUS_VERSION` (its `moon.yml`), installed once by
`scripts/ci/promtool.sh` from the release tarball, checked against a pinned
SHA-256 and cached in `~/.cache/nexus/promtool` (CI keeps it with
`actions/cache`). The task fails when `PROMETHEUS_VERSION` is not the
Prometheus of the kube-prometheus-stack version in the chart's `Chart.lock`,
read from that version's `values.yaml` on GitHub. Run it with
`moon run infra/charts/nexus/prometheus:rules`.

## signal report store

A Nordic report event that `signal` cannot store is handled by the kind of error.
A transient one (connection lost, pool exhausted, serialization failure) is retried
with backoff (1 s doubling to 60 s) and counts `signal_messages_total{outcome="db_error_retried"}`
and `signal_store_retries_total{topic}`; `signal_store_blocked` is 1 while it retries.
Any other error (a value the schema rejects) would block the partition forever, so the
report is logged at `error`, counted in `signal_report_db_errors_total` and its offset
committed (`outcome="db_error_committed"`). The producer does not resend it, so the
alert `SignalReportRejected` (`increase(signal_report_db_errors_total[15m]) > 0`,
warning) means the report was dropped and must be replayed from MFN.

## signal company mappings

`signal` stores the `name`, `mfn_slug` and `isin` of every `TickerRegistration` on its
`companies` row (`signal/src/companies.rs`, rules in `model::registry`), and once at startup
re-reads `company.tickers` to fill rows registered before it did. Each registration or listing
that gives at least one mapping counts `signal_company_mappings_total{outcome}`: `updated` (a
stored mapping changed), `unchanged` (the row had them already, or there is no row) or
`rejected` (a slug or ISIN another row has, or a malformed one: logged at `warn` with ticker,
MIC and values; the row keeps its mappings and the message still counts as stored). A
`rejected` count means a company the analyst may not be able to prepare or test; register it
again with the right `--mfn-slug` / `--isin`.

## signal analyst backtest

`signal` stores `analyst.decisions` and `analyst.trades` in `analyst_decisions`, `simulated_trades` and
`simulated_trade_observations` (`docs/guides/analyst.md`). They count in the same `signal_messages_total{topic,outcome}`,
`signal_store_duration_seconds{topic}` and `signal_last_processed_timestamp_seconds{topic}` as every topic, with outcomes
`stored` (also for a trade whose version is not newer: logged and the span carries `signal.upsert=older_version_ignored`),
`skipped_malformed` (does not decode), `skipped_invalid` (a decimal or trace id that does not parse, a required field empty),
`db_error_retried` and `db_error_committed`. A database error that waiting cannot fix is logged and counted in
`signal_analyst_db_errors_total{topic}`, and the offset is committed.

## analyst kernel runtime

`analyst` runs AI-written WASM kernels in `wasmtime` (`analyst/src/runtime.rs`) and records,
through `analyst::metrics`: `analyst_kernel_run_seconds` (histogram, every run, successful or
not), `analyst_kernel_errors_total{kind}` (`timeout`, `trap`, `bad_output`, `too_large`,
`input_too_large`), `analyst_kernel_load_seconds{step}` (histogram; `validate`, `compile`,
`instantiate`, `warm`) and `analyst_kernels_loaded` (gauge). The service passes explicit bucket
bounds (`RUN_BUCKETS` from 1 µs to 100 ms, `LOAD_BUCKETS` from 0.1 ms to 2.5 s) to
`telemetry::serve_with_buckets` so `histogram_quantile` works on them. Measured results are in
`analyst/BENCHMARK.md`.

## analyst scheduler and notes

The scheduler (`analyst/src/scheduler.rs`) decides, per upcoming report, when to start preparing
a kernel (`PREP_LEAD` before it, 12 h by default), and records `analyst_targets{status}` (gauge, every
status every pass, 0 when empty), `analyst_prep_started_total`, `analyst_prep_failed_total{reason}`
(`launch`, `failed`, `timed_out`, `rejected`, `rate_limited`), `analyst_prep_runs_total{outcome}` (every live
preparation run that ended: `succeeded`, `failed`, `timed_out`, `rejected`, `rate_limited`, `launch`,
`already_released`; each outcome exported as 0 from startup) and `analyst_next_report_seconds` (gauge: seconds
until the soonest report that has no ready kernel, -1 when there is none). The notes consumer records
`analyst_notes_total{outcome}` (`stored`, `duplicate`, `rejected_unregistered`, `rejected_too_large`,
`rejected_invalid`). Settings and behaviour: `analyst/README.md`.

`analyst_test_runs_total{outcome}` (`done`, `rejected`, `failed`, `rate_limited`) counts the test runs that ended and
`analyst_test_run_seconds{outcome}` (histogram, 30 s to 90 min) their time from queued to ended; a test run's
uploads are not counted in the `analyst_kernel_*` metrics, which stay live (`analyst/README.md`, "Test runs").

`rate_limited` (NEX-330) is a run whose Job reported, from Claude Code's own error fields, that it ended on a usage
or rate limit of the analyst's Claude subscription (`failure_reason` in `prep_runs` and `profile_runs`); it is a
failure apart from the others and is retried like one. `analyst_profile_runs_total` has the same outcome.

## analyst Claude credential

With `PREP_IMAGE` set the analyst reads the expiry date of its Jobs' Claude subscription token
(`CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT` in the Secret `analyst-credential-meta`, through the Kubernetes API) at
startup and every 10 minutes (`analyst/src/credential.rs`):

| Metric | Labels | Meaning |
|---|---|---|
| `analyst_claude_credential_expiry_timestamp_seconds` | none | Unix seconds at which the token expires (an RFC 3339 date-time, or a date alone as 00:00 UTC). **Never set** while no date was ever readable. A gauge cannot be removed, so once set it keeps its last value if the date later becomes unreadable; `analyst_claude_credential_expiry_known` shows that. |
| `analyst_claude_credential_expiry_known` | none | 1 when the date was read on the last refresh, 0 when not (Secret or key missing, not a date, no RBAC; logged at warn). |

Alerts `AnalystClaudeCredentialExpiring` (under 7 days, for 1 h), `AnalystClaudeCredentialExpired` and
`AnalystClaudeCredentialExpiryUnknown` (known 0 for 1 h); stat panel "Claude token: days left" on the "Analyst"
dashboard (No data while the date is unknown), next to "Jobs stopped by the Claude usage limit (24h)". Without `PREP_IMAGE` neither gauge exists and
no alert fires.

## analyst preparation Jobs

With `PREP_IMAGE` set, the launcher (`analyst/src/launcher.rs`) counts every Job it created in
`analyst_prep_jobs_started_total`, and the Job watcher (`analyst/src/prep_watch.rs`) counts each
Job's end once in `analyst_prep_jobs_finished_total{outcome}`: `succeeded` (completed after its
upload closed the run), `no_upload` (completed while its run was still running), `failed`,
`timed_out` (`activeDeadlineSeconds`), `job_missing` (a running run with no Job). After a restart,
Jobs that ended before it are counted only when the startup reconciliation closes their run. A
launch that fails before the Job exists is in `analyst_prep_failed_total{reason="launch"}`.

The "Analyst prep" dashboard and its alerts (`AnalystPrepCoverageLow` on `analyst_next_report_seconds`, `AnalystPrepFailing` on `analyst_prep_failed_total`, `AnalystPrepJobStuck` on kube-state-metrics' `kube_job_status_active` and `kube_job_status_start_time` for Jobs `analyst-prep-*` in namespace `analyst`, `AnalystKernelRetentionStale` on `analyst_retention_last_success_timestamp`) are described in `docs/guides/analyst.md`. Its Prometheus panels also read the pods' `container_cpu_usage_seconds_total` and `container_memory_working_set_bytes` (`pod=~"analyst-prep-.*"`) and, per image, the histograms `analyst_prep_cpu_seconds`, `analyst_prep_wall_seconds` and `analyst_prep_memory_peak_bytes` that NEX-308 adds.

## analyst kernel uploads

The API (`analyst/src/api.rs`) counts every `POST /kernels` in
`analyst_kernel_uploads_total{outcome}` (`accepted`, `rejected`, `aborted`, `unauthorized`,
`conflict`; a 400 or 413 is not counted), every failed check of a rejected kernel once in
`analyst_kernel_rejections_total{check}` (`load`, `declared`, `roles`, `mechanism`,
`expectation`, `lookahead`, `find`, `undeclared_key`, `foreign`, `decide`, `drivers`,
`consistency`), and records `analyst_kernel_accept_seconds` (histogram,
buckets 10 ms to 10 s, registered with `telemetry::serve_with_buckets`): from an upload's
arrival to its accepted kernel being in the `KernelRegistry`, loaded and warmed. The target is
under 1 s. `find` and `decide` calls of the validator are not in `analyst_kernel_run_seconds`,
which stays the release path's `verdict_run`.

Every `POST /profiles` (`analyst/src/profile/upload.rs`) is counted in
`analyst_profile_uploads_total{outcome}` (`stored`, `rejected`, `aborted`, `unauthorized`,
`conflict`; a 400 or 413 is not counted).

The shared pause of the analyst's Claude Jobs after a usage limit (NEX-335, `analyst/README.md`, "Usage limits"): gauge `analyst_claude_paused` (1 while paused), gauge `analyst_claude_pause_until_timestamp_seconds` (when the last pause ends, 0 before the first), counter `analyst_claude_pauses_total`, counter `analyst_rate_limited_runs_total{kind}` (`preparation`, `test`, `profile`) and counter `analyst_prep_missed_rate_limited_total` (preparations that ran out of time because of a pause). Alerts `AnalystClaudeRateLimited` (paused for over 2 h, warning; the subscription is shared with the conductor agents) and `AnalystPrepMissedRateLimited` (critical).

The profile runs (`analyst/README.md`, "Static profile runs") are counted when they end in
`analyst_profile_runs_total{kind,trigger,outcome}` (`kind`: `static`, `dynamic`, `section`; `trigger`:
`registered`, `backfill`, `schedule`, `event`, `manual`, `annual_report`; `outcome`: `succeeded`,
`failed`, `timed_out`, `cancelled`, `launch_failed`, `no_upload`, `job_missing`). The histogram
`analyst_profile_run_seconds{kind}` (buckets 30 s to 1 h, registered with
`telemetry::serve_with_buckets`) is the time from a run's launch to its end, for the outcomes that ran
a Job. The gauge `analyst_profile_queue_depth` is the runs waiting for a slot, set at every scheduler
pass, and `analyst_profile_jobs_started_total` counts the Jobs created.

Data requests from profile Jobs (`analyst/README.md`, "Data requests") are counted in
`analyst_profile_data_requests_total{outcome}`: `received` and `dropped` when an upload is stored, then
`filed` (a Linear issue created), `commented`, `skipped_recent` (the company asked in the last 30 days),
`suppressed` (the domain was declined in the last 90), `deferred_daily_cap` (counted at every pass a request
still waits) and `error` (a Linear call failed; the request is retried).
The dynamic refresh (`analyst/README.md`, "Dynamic profile refreshes") adds, per registered company,
`analyst_profile_next_run_timestamp{ticker,exchange_mic}` (Unix time of the next scheduled run) and
`analyst_profile_last_success_timestamp{ticker,exchange_mic,kind}` (`static`, `dynamic`, `section`), both
set by the planner every minute and set to 0 for a company no longer registered, the gauge
`analyst_profile_dynamic_interval_seconds` (`PROFILE_DYNAMIC_INTERVAL`), and the counter
`analyst_profile_event_triggers_total{result}` (`queued`, `capped`, `already_active`, `not_registered`, `too_old`) for
announcements that read like a board or management change. The alert `AnalystProfileStale` fires when a
company's last successful dynamic refresh, or its static profile if none succeeded, is older than twice the
interval; `rules/nexus.rules.1h.test.yml` tests it.

## analyst preparation stats and code retention

When a run ends through the API (an upload, a rejection or an abort) the analyst records, from what the Job
measured in its own cgroup, `analyst_prep_cpu_seconds` (`cpu.stat` `usage_usec`),
`analyst_prep_wall_seconds` and `analyst_prep_memory_peak_bytes` (`memory.peak`), histograms labelled `image`
(the prep image the launcher used, `unknown` when none was recorded) and `outcome` (`succeeded`, `rejected`
or `failed`; an abort is `failed`). A value the Job did not send, such as `memory.peak` on a kernel without
it, is not recorded; a Job that died without uploading records nothing, and the dashboard reads the pod
metrics for it. Buckets, registered with `telemetry::serve_with_buckets`: 10 s to 1 h for CPU and wall time,
256 MiB to 16 GiB for memory.

The hourly retention sweep (`analyst/src/retention.rs`) counts the kernels whose code it cleared in
`analyst_kernel_code_cleared_total` and sets `analyst_retention_last_success_timestamp` (Unix seconds) after
every sweep that completed, also when it cleared nothing; the alert `AnalystKernelRetentionStale` fires when
that is older than 3 h. A sweep that fails is logged and does not move the gauge.

## Tracing

`telemetry::trace` (`docs/guides/tracing.md`) counts spans it could not queue for export in
`telemetry_spans_dropped_total` (counter, no labels): the export queue (4096 spans by default)
was full, usually because the collector is down or slow. It is exposed by the service's
`/metrics` like any other counter.

## analyst release path

For each report release the analyst decides with the prepared kernel and records `analyst_release_events_total{outcome}`
(`decided`, `duplicate`, `ignored_<reason>`, with `ignored_too_old` for a release older than `REPLAY_MAX_AGE`, 7 d, that writes no decision), `analyst_decisions_total{decision}` (`buy`, `no_buy`, `abstain`,
`skipped_no_kernel`, `kernel_error`, `stale`, `twin_ignored`), `analyst_decision_retries_total{step}` (`decision_read`,
`target_match`, `twin_lookup`, `decision_write`, `decision_emit`) and two histograms.
`analyst_release_to_decision_seconds` runs from consuming the event to the decision being handed to the trade scheduler;
its bounds go from 100 µs to 5 s and the target is a p99 under 50 ms (measured at under 1 ms in the tests).
`analyst_publish_to_decision_seconds` runs from MFN's publish time and so includes MFN's and `nordic-live`'s delay: use it on
dashboards, not in alerts. Both are rendered with explicit buckets (`telemetry::serve_with_buckets`). See `analyst/README.md`.

## analyst simulated trades

`analyst_entry_delay_seconds` (histogram, 1 ms to 5 min) is the time from a decision taken during trading to its accepted
entry quote; the task's target is a request sent within 5 ms. `analyst_quote_lateness_seconds` (histogram, 1 ms to 30 s)
is how late a scheduled quote was fetched after its target (over 2 s is flagged `late`). `analyst_sim_trades_total{status,shadow}`
counts trades by final status (`closed`, `no_entry_quote`, ...) and `analyst_quotes_total{source,purpose,outcome}` the quotes taken: `source` is `stream` (read from the in-memory quote book)
or `request` (the `GET /quote` fallback), `purpose` is `entry`, `exit` or `observation`. Request outcomes are `ok`, `accepted`,
`rejected`, `unavailable`, `not_found`, `error`, `transport`, `malformed` and `too_old` (older than `QUOTE_MAX_AGE`); stream outcomes
are `ok`, `not_tradable` and `no_quote`. Both histograms use explicit buckets.

`analyst_quote_stream_connected` (gauge, 1 while the WebSocket to `saxo-stream` is connected), `analyst_quote_stream_reconnects_total`,
`analyst_quote_age_seconds{source}` (histogram of now minus Saxo's timestamp at the moment a quote is taken) and
`analyst_watched_instruments` (gauge, the size of the watch list) describe the quote stream. `analyst_quote_clock_skew_total{source}`
counts quotes Saxo stamped ahead of the analyst's clock (their age is stored as 0). Alerts: `AnalystQuoteErrors` counts
only `source="request"` quotes (stream reads must not dilute it) and only outcomes other than `ok`, `accepted` and `rejected`
(a retry while a quote is not tradable is not an error), and `AnalystQuoteFallbackUsed` (severity info) fires when any
request-source quote was taken in the last 15 minutes, Mon-Fri 07:00-16:00 UTC; the fallback should be rare. Panels: the Analyst
dashboard and its "Quote stream" panels.

## analyst order limits

`analyst_order_companies{state}` (gauge, refreshed every minute) counts the companies ever enabled for order trading by
state: `disabled`, `no_limits`, `insufficient_history`, `rejected`, `active`, `override` and `declined` (the order-limit
agent answered "no limits").
`analyst_order_limit_checks_total{outcome}` counts the check runs of order limit versions: `passed`, `failed`,
`insufficient_history` and `override` (an owner's override that passed the value ranges; one that fails them is counted
`failed` and not stored). The active limits are read into memory every `ORDER_LIMITS_REFRESH` (1 s) and after every change:
`analyst_order_limits_last_reload_timestamp_seconds` is the last successful read, `analyst_order_limits_active` the
companies with active limits in memory, and `analyst_order_limits_reload_failures_total` counts failed reads (the last known
limits are kept). See `analyst/README.md`, "Order limits".

The order-limit Jobs (NEX-350): `analyst_order_limit_runs_total{trigger,outcome}` counts the runs that ended, by trigger
(`enabled`, `manual`, `retry`; `report` only for runs a report queued before NEX-360) and outcome (`succeeded`, `no_limits`, `rejected`, `failed`, `timed_out`,
`rate_limited`, `launch_failed`, `no_upload`, `job_missing`); `analyst_order_limit_run_seconds{outcome}` (histogram, 30 s to
1 h) their duration from start to end. `analyst_order_limit_queue_depth` is the runs due and waiting for a slot,
`analyst_order_limit_jobs_started_total` the Jobs created, `analyst_order_limit_runs_cancelled_total` the runs cancelled by a
disabled or unregistered company. `analyst_order_limit_uploads_total{outcome}` counts the uploads to `POST /order-limits`
(`accepted`, `no_limits`, `failed_checks`, `rejected`, `aborted`, `bad_request`, `conflict`, `unauthorized`).
A report starts no order-limit run (NEX-360). Per company: `analyst_order_limit_last_success_timestamp_seconds{ticker,exchange_mic}` is the later of the end
of its last successful run (`succeeded` or `no_limits`) and when it was last enabled, and `analyst_order_limit_watched` is 1
while the company is enabled without an owner's override and 0 once it is not (a gauge cannot be removed). Alert
`AnalystOrderLimitsStale` (warning): a watched company whose last success is more than 200 days old. See
`analyst/README.md`, "Order-limit runs".

## analyst order trades

The order path (NEX-351, `analyst/README.md`, "Order trades"), kept apart from the report metrics.
`analyst_order_decisions_total{decision,reason}` counts the stored order decisions (`buy`, `no_buy`,
`undetermined`, `no_limits`, `stale`, `language_version`) by reason: a `buy` is `at_or_above_limit`
(one order) or `day_total` (the day's orders together, NEX-373), a `no_buy` `below_limit`,
`already_bought_today`, `kind_not_bought` or `framework_not_bought`. `analyst_order_events_total{outcome}`
counts the `special.events` messages the order consumer saw: `decided`, `upgraded`, `duplicate`,
`not_an_order` and `ignored_<reason>` (`ignored_too_old`: published more than `REPLAY_MAX_AGE` ago, nothing written). `analyst_order_publish_to_decision_seconds` (histogram, 0.5 s to
30 min) is the time from MFN publishing an announcement to its decision;
`analyst_order_receipt_to_entry_seconds` (histogram, 0.1 ms to 1 s; budget 50 ms at p99) the time
from consuming the message to the entry quote being read from the quote book. It is recorded only
when that read happens at once (inside trading hours, healthy stream, instrument watched); an
announcement entered later, at the open or through the `GET /quote` fallback, records nothing, so
it cannot dilute the p99.
`analyst_order_trades_total{status,shadow}` counts order trades by final status; they are never in
`analyst_sim_trades_total` or `analyst_entry_delay_seconds`. Quote metrics (`analyst_quotes_total`,
quote age and lateness) describe the quote feed and include order trades.
`analyst_order_values_total{read}` counts each order announcement once when it is decided (language
versions not counted): `read="yes"` when the parser read a value (a number and its unit, a currency
or MW), `read="no"` when it could not, and
`read="upgraded"` once for each unread one that a later language version with a value upgraded (so
`no - upgraded` stays unread, as the dashboard's "Value not read" shows).

Alerts (NEX-353): `AnalystOrderConsumerBehind` (the consumer group `analyst-orders` has had a lag
above 0, or no member while the analyst should run, for 5 minutes; from the Kafka exporter's
`kafka_consumergroup_lag` and `kafka_consumergroup_members`), `AnalystOrderValuesUnread` (over half
of at least 10 order announcements in 7 days had no readable value) and `AnalystOrderEntrySlow`
(over 1 % of the entries read at once took more than 1 s in the last hour, Mon-Fri 07:00-16:00 UTC:
p99 over 1 s. The histogram's top bucket is 1 s, so `histogram_quantile` cannot show more and the
rule reads the share above that bucket). Dashboard "Order announcements" (`docs/guides/analyst.md`).

## conductor Claude credential

| Metric | Labels | Meaning |
|---|---|---|
| `conductor_set_closes_total` | `kind` = `linear`, `pr`; `outcome` | Automatic closes by the close sweep. `kind`: `linear` for a set whose Linear issues are all Done or Canceled, `pr` for a per-pull-request set (`gh-*`) whose pull request is merged or closed (NEX-325). `outcome`: `closed`, `blocked_dirty` (worktree not removable, shown as `close blocked`), `skipped_linear_error`, `skipped_github_error` (not closed, retried on the next sweep). |
| `conductor_claude_credential_expiry_timestamp_seconds` | `source` = `oauth_token`, `credentials_file` | Unix seconds at which the credential in use expires. `oauth_token` (a set `CLAUDE_CODE_OAUTH_TOKEN`, which wins) reads `CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT` from the environment; `credentials_file` reads `claudeAiOauth.refreshTokenExpiresAt` from `$HOME/.claude/.credentials.json`, again every 5 minutes. **Never set** when no date was ever usable and in `api_key` mode: no date is invented. A gauge cannot be removed, so once set it keeps its last value if the date later becomes unreadable; `conductor_claude_credential_expiry_known` is what shows that. |
| `conductor_claude_credential_expiry_known` | none | 1 when the date was read on the last refresh (and in `api_key` mode, where none applies), 0 when it could not be. `ConductorClaudeCredentialExpiryUnknown` fires on 0, and on the expiry gauge being absent. |
| `conductor_claude_auth_mode` | `mode` = `subscription`, `api_key` | 1 for the mode in use, 0 for the other. Lets `ConductorClaudeCredentialExpiryUnknown` stay quiet in `api_key` mode. |

Alerts `ConductorClaudeCredentialExpiring` (under 7 days, 1 h), `ConductorClaudeCredentialExpired` and `ConductorClaudeCredentialExpiryUnknown`; rotation steps in the conductor chart README. Dashboard "Conductor": stat "Claude credential: days left".

## conductor webhook relay

The relay (`conductor-relay`, its own process and `/metrics` on `CONDUCTOR_RELAY_METRICS_PORT`, 9464) writes webhooks to the topic `conductor.webhooks`; conductor reads them when `KAFKA_BROKERS` is set (NEX-405).

| Metric | Labels | Meaning |
|---|---|---|
| `conductor_relay_received_total` | `source` = `linear`, `github` | Requests the relay received. |
| `conductor_relay_produce_failures_total` | none | Webhooks the broker did not acknowledge within 30 s, answered 503: only Hookdeck's retry brings them back. |
| `conductor_relay_rejected_total` | `reason` = `too_large` | Bodies over 2 MiB, answered 413. |
| `conductor_webhook_consumed_total` | `source` = `linear`, `github`, `unknown`; `outcome` | What conductor did with the messages it read. Per message: `done` (all its events handled), `dropped` (an event was given up: its handler panicked, or the database refuses its data; the log has the reason, and the webhook is lost), `ignored` (nothing in it concerns conductor), `bad_signature` / `bad_payload` (skipped). Per event: `retry` (the database failed, tried again with backoff; every attempt counts), `deferred` (left uncommitted at a shutdown for the next process). |
| `conductor_webhooks_total` | `source`, `outcome` | As before, counted where a webhook is verified and parsed, whether it came over HTTP or from Kafka. |

How far conductor is behind is `kafka_consumergroup_lag{consumergroup="conductor"}`. It also counts messages that were read but not committed: a running review event holds back its own offset and every later one.

Alerts `ConductorWebhookLag` (lag above 0 for 10 minutes while conductor is up), `ConductorRelayProduceFailing` (any failure in 5 minutes) and `ConductorRelayDown` (no available relay pod for 2 minutes). Dashboard "Conductor", row "Webhook relay".

## conductor pull request CI results

| Metric | Labels | Meaning |
|---|---|---|
| `conductor_pr_checks_total` | `outcome` | What conductor did when every check run on the head of an open pull request had completed (NEX-295). `promoted`: a ready PR was green and its issue moved to In Review. `woken_failed` / `woken_passed`: the owning set was queued `pr_checks_failed` / `pr_checks_passed`. `not_promotable`: green, but the head was sent back by a review, or its checks completed before the issue entered its current state, or the issue is not in Todo / In Progress. `gate_watching`: the issue is in the CI gate's watch, the gate acts. `duplicate`: the head already has a recorded action. `stale`: the event's head is no longer the PR's head. `no_owner`: no set owns the branch, or no issue owns the PR. `github_error`: GitHub could not be read. `ignored`: closed or merged PR, a fork, another repository, an issue in Done or Canceled, or one in In Review whose head is green and ready or finished before the issue entered review. `linear_error`: Linear could not be read or written (the poll retries). Unfinished checks are not counted. |
| `conductor_pr_checks_in_review_total` | `outcome` | The wake-ups above whose issue was in In Review (NEX-397), also counted in `conductor_pr_checks_total`. `woken_failed`: a new head went red, the issue was moved to In Progress. `woken_passed`: a new draft head went green, nothing was moved. |

| `conductor_main_ci_total` | `outcome` | What conductor did about a red `CI` run on `main` (NEX-398). `flaky`: the one re-run of its failed jobs passed, nothing forwarded. `woken`: the re-run failed too and `main_checks_failed` was queued for the set of the one merged pull request with a live set. `issue_created`: a Linear issue `CI red on main` was created instead. `issue_commented`: another red commit was reported on the open issue. `github_error` / `linear_error`: a pass stopped on an API error, or GitHub refused the re-run; retried with a wait that doubles up to 15 minutes. Three `github_error` per red run usually mean the author app lacks *Actions: write*. |

Dashboard "Conductor": panels "Pull request CI results (per hour)", "CI wake-ups while In Review (per hour)" and "CI on main (per hour)".

## conductor review feedback and review labels

| Metric | Labels | Meaning |
|---|---|---|
| `conductor_review_catchup_total` | `outcome` | The catch-up for reviews whose webhook was lost (NEX-399), on every CI poll pass. `queued`: an issue in review without a review since it entered got one. `linear_error` / `github_error`: the issues in review, or a pull request or its checks, could not be read; the next pass tries again. |
| `conductor_review_feedback_total` | `reason` | What conductor did with a review Annette posted that does not send the issue back (NEX-296). `approved_with_comments`: an approval with non-blocking findings was queued as `review_feedback` for the owning set. `discarded`: a discarded verdict whose GitHub review was already posted was queued the same way. `no_owner`: no set owns the branch, nothing queued (and no `gh-<repo>-pr-<n>` set created). `closed`: the PR is closed or merged, nothing queued. `duplicate`: this review was already sent (once per `review_id`). `error`: GitHub or the database failed, so nothing was queued and the review is unanswered (not retried; investigate). |
| `conductor_lost_turns_total` | `path` | Turns whose Claude session died before `Stop` (NEX-323). `startup`: found when conductor came back up, so the container was restarted or OOMKilled with the turn running. `tmux`: the set's tmux session vanished while conductor kept running (typically the kernel OOM killer). Counted for every set, review sets included; only author sets are resumed. |
| `conductor_lost_resume_total` | `outcome` | What happened to a queued resume of a lost turn (NEX-323). `resumed`: Linear said the issue is In Progress or Todo and the resume was cleared for delivery. `dropped_issue_moved`: the issue is Done, Canceled, In Review or in another state (or gone), the resume was dropped. `linear_error`: Linear could not be read; the resume stays queued and is checked again after 30 s, doubling to 5 min (counted per failed check, not per resume). `limit`: the issue was lost more than `CONDUCTOR_LOST_RESUME_MAX` times in a row, one Linear comment, nothing queued. |
| `conductor_review_label_identity_fallback_total` | none | Label calls (removing `review`, adding and removing `needs-human`) made as the author app because the reviewer identity was not ready. Should stay at zero. |

Dashboard "Conductor": panels "Review feedback to the author (per hour)" and "Review label calls on the author app (per hour)".

## conductor dependency reviews

| Metric | Labels | Meaning |
|---|---|---|
| `conductor_dependency_reviews_total` | `outcome` | Reviews of Dependabot's major updates (NEX-395; conductor chart README, "Dependency reviews"). `approve` / `changes_requested`: the verdict. `failed`: no valid verdict, or the review never started; not run again, the pull request gets `needs-human` unless a newer head replaced it. `dropped`: a `review` label that starts none; the log line has the `reason`. Registered at 0 at start. |

Dashboard "Conductor", row "Dependency reviews".

## conductor architect jobs

Jobs that write a Linear ticket for a Dependabot pull request (NEX-386) or a
failed image release (NEX-387, conductor chart README, "Architect tickets").

| Metric | Labels | Meaning |
|---|---|---|
| `conductor_architect_jobs_total` | `kind` = `dependabot-ci-failed`, `dependabot-major`, `release-failed`; `outcome` | `created`: a new ticket. `commented`: a comment on the open one. `failed`: the last attempt failed, or what was written is not as it should be. `rate_limited`: Claude's usage limit, the job waits. Registered at 0 at start. |
| `conductor_architect_queue_depth` | none | Jobs queued or running. |
| `conductor_architect_job_seconds` | none | Summary: one attempt, context, session and check. |
| `conductor_release_runs_seen_total` | `conclusion` | Completed release runs handled, by GitHub's conclusion of the run (`success`, `failure`, `skipped`, ...). Once per attempt. |

Alert `ConductorArchitectFailing`: a job ended `failed` in the last hour.
Dashboard "Conductor", row "Architect".

## Cluster pieces

| Piece | Where |
|---|---|
| Pushgateway (in-cluster only, persistent) | `infra/charts/nexus/pushgateway`, `pushgateway.nexus.svc.cluster.local:9091` |
| Kafka consumer lag (`kafka_consumergroup_lag{consumergroup,topic,partition}`) | Strimzi `kafkaExporter` on the Kafka CR, PodMonitor `kafka-exporter` |
| saxo-stream | PodMonitor in `infra/charts/chronicle/chronicle/templates/`, dashboard `Saxo` (uid `saxo-token-health`), see below |
| nordic-live | PodMonitor in `infra/charts/chronicle/chronicle/templates/`, dashboard `Nordic Live`, alerts `nexus.nordic-live` (`nordic_live_*`, `nordic_slack_posts_total`) |
| signal | PodMonitor in `infra/charts/signal/signal/templates/`, dashboard `Signal`, alerts `nexus.signal` |
| insight | PodMonitor in `infra/charts/insight/insight/templates/` (port 9464, not on the Service), dashboard `Insight`, alerts `nexus.insight` (`insight_tool_calls_total{tool,outcome}`, `insight_tool_duration_seconds`, `insight_db_query_duration_seconds`, `insight_tool_result_rows`, `insight_sse_sessions` and `insight_sse_connections_total`, the open and the initialized Streamable HTTP sessions, named after the SSE transport they replaced); every tool body runs through `observe` in `insight/src/metrics.rs` |
| conductor, conductor-relay | One PodMonitor each in `infra/charts/conductor/conductor/templates/`, dashboard `Conductor`, alerts `nexus.conductor` |
