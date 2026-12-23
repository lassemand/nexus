# analyst

The analyst prepares and runs per-report WASM kernels. Before each scheduled quarterly or annual
report of a registered Nordic company it starts a Kubernetes Job in which Claude Code writes a kernel
for that one report. When the release arrives on `special.events`, it runs the kernel
(`buy` / `no_buy` / `abstain` with the metrics found) and simulates a trade. Nothing is traded for real.
Crate: `analyst/README.md`. Chart: `infra/charts/analyst/analyst/README.md`.

## Architecture

```
signal special_events (scheduled) ─► scheduler ─► preparation Job (Claude Code, analyst-prep image)
                                         ▲                         │ uploads kernel (POST :8081/kernels)
nexus expect ─► analyst.notes ───────────┘                         ▼
                                                            accepted kernel (analyst DB)
special.events (release) ─► run kernel ─► decision ─► streamed quotes from saxo-stream ─► simulated trade
                                              │                                      │
                                       analyst.decisions                       analyst.trades ─► signal ─► backtest DB
```

1. **Schedule.** Every `SCHEDULER_TICK` the scheduler reads signal's winning scheduled reports
   (read-only) and keeps a `report_targets` row each. `PREP_LEAD` (12 h) before a report it starts a
   preparation, at most `PREP_MAX_CONCURRENT` at a time, never inside `PREP_MIN_LEAD`.
2. **Prepare.** The Job (`analyst-prep` image, network-isolated) writes, tests and builds a kernel and
   uploads it; the analyst validates, loads and warms it.
3. **Decide.** The release path runs entirely inside the analyst pod and never waits on a database
   write or an external call it does not need.
4. **Simulate.** Entry at the ask of the first tradable quote, exit at the bid after `HOLD`, plus
   observations at `OBS_HORIZONS`. Prices are read from memory: the analyst keeps the latest quote of every watched
   instrument from `saxo-stream`'s `/quotes/stream` WebSocket. `GET /quote` is only the fallback while the stream is not
   healthy, and a fallback quote older than `QUOTE_MAX_AGE` is refused (`quote_too_old`). Each trade and observation
   records its `quote_source` (`stream` or `request`), Saxo's timestamp on the quote and its age. Decisions and trades go to `analyst.decisions` / `analyst.trades`;
   signal stores them for the backtest.

## Settings

Environment variables of the Deployment (chart `values.yaml`, `analyst.*`). Durations use `humantime`.

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL`, `SIGNAL_DATABASE_URL` | secret | Own database; signal's, opened read-only. |
| `KAFKA_BROKERS` | `nexus-kafka-bootstrap.nexus.svc.cluster.local:9092` | |
| `PREP_LEAD` | `12h` | Preparation starts this long before a report. |
| `PREP_MIN_LEAD` | `1h` | Latest start before a report. |
| `PREP_MAX_CONCURRENT` | `2` | Concurrent preparations. |
| `PREP_MAX_ATTEMPTS` | `3` | Preparations per report per cycle. |
| `PREP_TIMEOUT` | `1800` | Seconds a preparation Job may run. |
| `SCHEDULER_TICK` | `60s` | |
| `HOLD` | `2h` | Holding period of a simulated trade. |
| `OBS_HORIZONS` | `1m,5m,15m,30m,60m,close` | Observation points after entry. |
| `CLOSE_BUFFER` | `5m` | Margin before the close. |
| `ENTRY_MAX_WAIT` | `5m` | Longest wait for a tradable quote. |
| `QUOTE_MAX_AGE` | `1h` | Oldest Saxo timestamp a fallback quote may have; applies to `GET /quote` only. |
| `WATCH_LEAD` | `12h` | Targets are watched on the stream from this long before their expected time; trades in progress stay watched. |
| `QUOTE_STREAM_URL` | `ws://saxo-quotes.chronicle.svc.cluster.local:8080/quotes/stream` | `saxo-stream`'s quote WebSocket (same Service and port as `GET /quote`). |
| `QUOTE_STREAM_HEARTBEAT_TIMEOUT` | `3s` | The stream is unhealthy without a heartbeat for this long, or when the heartbeat says Saxo is not connected. |
| `MAX_RELEASE_AGE` | `15m` | Older releases are not traded. |
| `HOLD`, `OBS_HORIZONS`, `CLOSE_BUFFER`, `QUOTE_CONCURRENCY`, `SAXO_QUOTES_URL`, `TRADES_TOPIC` | see `analyst/README.md` | Simulated trades. |
| `KERNEL_DEADLINE` | `50ms` | Kernel run limit. |
| `ANALYST_TICKERS` | empty | `TICKER:MIC,...` allowlist; empty is every registered company. |
| `NOTES_TOPIC` / `ANALYST_DECISIONS_TOPIC` / `ANALYST_TRADES_TOPIC` | `analyst.notes` / `analyst.decisions` / `analyst.trades` | |
| `SPECIAL_EVENTS_TOPIC` | `special.events` | Releases. |
| `SAXO_QUOTES_URL` | `http://saxo-quotes.chronicle.svc.cluster.local:8080` | Only namespace `analyst` may reach it; the fallback `GET /quote`. |
| `PREP_UPLOAD_URL`, `PREP_IMAGE`, `PREP_NAMESPACE` | see values | Where Jobs upload; their image; their namespace. |
| `ORDER_LIMITS_MAX_CONCURRENT` | `1` | Order-limit Jobs at once, apart from the other Jobs. |
| `ORDER_LIMITS_MODEL` | `PROFILE_STATIC_MODEL` | Model of an order-limit Job. |
| `ORDER_LIMITS_BUDGET_USD` / `ORDER_LIMITS_MAX_TURNS` / `ORDER_LIMITS_TIMEOUT` | `5` / `60` / `40m` | Claude Code budget and turns, and the Job's deadline. |
| `ORDER_LIMITS_UPLOAD_URL` | `PREP_UPLOAD_URL` with `/order-limits` | Where an order-limit Job uploads. |
| `ORDER_LIMITS_TICK` | `10s` | How often the order-limit scheduler looks for a free slot. |
| `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_SERVICE_NAME` | Alloy `:4318`, `analyst` | Empty endpoint disables export. |

Settings the crate reads but the chart leaves at their defaults: `METRICS_PORT` (`9464`).

## Notes

`nexus expect` publishes a `ReportNote` on `analyst.notes`; the analyst stores it and, for a `ready`
target, prepares again (a `failed` target gets one more attempt). The next preparation receives the notes.

## Pausing

Set `analyst.tickers` to a ticker that does not exist (for example `NONE:XSTO`) to schedule nothing, or
`replicaCount: 0` to stop the service. Replicas 0 does not alert.

## Where things are kept

Kernels (never deleted; `spent` once their report is decided), preparation runs and notes: the `analyst`
database. Each run's numbers (image, CPU, memory, phases, turns, tokens, output sizes, the validator's
`checks`) are in `prep_runs`, and Claude Code's transcript (gzip) in `prep_transcripts`; the Job's own logs
stay while the Job exists (`kubectl -n analyst logs job/<name>`). **Code is cleared 30 days after a kernel is
finished** (`KERNEL_CODE_RETENTION`): `kernels.source`, `kernels.wasm`, the tests in `metadata` and the
transcript. An accepted kernel is never cleared; `kernel.json`, the checks, every number, the decisions and
the trades are kept for ever (`analyst/README.md`, "Code retention"). Decisions and simulated trades: Kafka (`analyst.decisions`, 30 days;
`analyst.trades`, 90 days) and signal's `backtest` database. Company profiles: `profile_facts`
(append-only, never deleted; a newer version supersedes, so a read at an old instant sees only what was known
then) and `profile_runs` in the `analyst` database, the profile run transcripts in `profile_transcripts`
for 30 days after the run (`analyst/README.md`, "Company profiles"). The runs that build the static
profiles queue in `profile_runs` and run as Jobs `analyst-profile-*`, always when `PREP_IMAGE` is set,
one at a time by default (`PROFILE_MAX_CONCURRENT`, 1; `analyst/README.md`, "Static profile runs"); so do the dynamic refreshes, which each company runs at its stored phase in
`profile_phases` every `PROFILE_DYNAMIC_INTERVAL` (`analyst/README.md`, "Dynamic profile refreshes").
Order limits (NEX-350): the runs that propose them queue in `order_limit_runs` and run as Jobs
`analyst-order-limits-*` when a company is enabled and on the owner's request (`nexus orders refresh`, or
`POST /orders/companies/<ticker>/<mic>/runs` on the admin port), one at a time; a report starts none
(NEX-360), so the active limits stay until the owner asks for new ones; a run's
numbers and outcome are kept for ever, its transcript in `order_limit_transcripts` for 30 days after the run,
and the limits it proposed in `order_limit_versions` (never deleted). A failed run is retried at most twice; a
run that fails its checks three times, or fails, leaves the active limits as they were; "no limits" switches
the agent's limits off but never the owner's override (`analyst/README.md`, "Order-limit runs"). Its check
numbers are in-sample, and the agent can see later price moves on the web, so they are no evidence of profit.

## The backtest

`signal` consumes `analyst.decisions` and `analyst.trades` (env `ANALYST_DECISIONS_TOPIC`, `ANALYST_TRADES_TOPIC`)
into `analyst_decisions` (by `news_id`), `simulated_trades` (by `trade_id`) and `simulated_trade_observations`. A
trade is written only when its `version` is higher than the stored one, and its observations are replaced in the
same transaction, so reordered or redelivered messages never overwrite newer state. A trade and its decision come from
different topics and may arrive in either order, so they are joined on `news_id` (indexed, no foreign key) when read.
`AnalystTrade.news_id` (field 32) carries the key. The quote-source columns (`entry_quote_source`, `*_quote_saxo_time`,
`*_quote_age_ms`, observation `quote_source`/`quote_age_ms`) are stored from NEX-271's fields; a source other than
`stream` or `request` rejects the message. Prices are `NUMERIC(20,6)`, `pnl_pct` `NUMERIC(12,4)`. A decimal that does not parse rejects the whole message.

`insight` reads them with `fetch_analyst_trades(ticker?, decision?, since?, include_shadow = true, limit = 200)` and
`summarise_analyst_trades(since?, ticker?)`. The results are forward-only and simulated (no look-ahead, no backfill),
per share, without fees or position sizing; a release before the open measures the move after the open; shadow trades
(`no_buy`, `abstain`, `skipped_no_kernel`) show what would have happened and are not actions taken. The summary takes
P&L only from `closed` trades and observations with status `ok` that were not late (`(bid(horizon) - entry_ask) / entry_ask * 100`, in SQL `NUMERIC`; late observations are counted separately) and reports how many
trades were excluded and why. The release session (pre-open or intraday) is found by the same company and an `occurred_at` within 120 s of the trade's publish time, because signal replaces a stored release's `source_id` with the English copy's id when it merges language twins. `trade_results` belongs to the old US earnings strategy and is untouched.

## Test runs

To try the analyst end to end on a registered company now, start a **test run**: it replays the company's
latest released report as if it were about to come out, with the kernel prepared from information that
predates "release minus `PREP_LEAD`", and simulates the trade from historical minute bars (`analyst/README.md`,
"Test runs"). The admin API listens on `127.0.0.1:8082` inside the analyst pod only (no Service, no
NetworkPolicy opening, so a prep pod cannot start runs):

```bash
kubectl -n analyst exec deploy/analyst -- curl -s -XPOST localhost:8082/tests \
  -d '{"ticker":"<TICKER>","exchange_mic":"<MIC>"}'     # 201 {"test_id": 7}; 409 when one is running
kubectl -n analyst exec deploy/analyst -- curl -s localhost:8082/tests/7
```

(`curl` has to exist in the image; otherwise port-forward the pod's loopback with
`kubectl -n analyst port-forward pod/<pod> 8082`.) The `nexus` CLI does this for you, below. A run takes 10 to 30 minutes, almost all of it Claude's
work, and never delays a live preparation: it has its own limit, `TEST_MAX_CONCURRENT` (1). **Its results
are not live insight.** They are in `test_runs`, `test_decisions`, `test_trades` and `test_observations`, in
no live table, dashboard or Kafka topic. The prep agent keeps web access in a test run, so every run says
`web_allowed` (its expectations may contain look-ahead that dates cannot reveal), lists every URL it
fetched and flags the pages visibly dated after the cutoff. The kernel needs minute bars from saxo-stream
(`GET /bars`), which may not reach back to an old report (`no_history`).

### The `nexus analyst test` command

```bash
nexus analyst test <TICKER> [--mic <MIC>]     # start a run, follow it, print the report
nexus analyst test status <id> [--no-follow]  # follow an active run, or show a finished one
nexus analyst test list [--limit 20] [--model-version <v>]  # recent runs: company, report, model version, decision, pnl_pct, status
```

All three take `--json` (one JSON document on stdout, progress on stderr, for scripts) and `--context`
(kube context, default `orbstack`); `test` and `test status` take `--no-follow`. The command opens a
`kubectl port-forward deploy/analyst :8082` to a random local port for as long as it runs (no `curl` in the
image needed, nothing exposed), so it needs `kubectl` and access to the cluster. The ticker is resolved like
`nexus expect` does (Yahoo, or `--mic` as given); the analyst answers a company that is not registered or has
no released report with one line, and a run already in progress with its id.

It prints the target report and the cutoff, then reads the run every 5 s and prints each step with its time in
the exchange's zone: preparing, accepted or rejected (every failed check listed), deciding, simulating, done.
**Ctrl-C stops following, not the run**; it prints `nexus analyst test status <id>` to resume. The exit code is
1 for a rejected or failed run.

The report, at the end and from `status` for a finished run:

1. the banner `TEST RUN: emulated past report, not live results`, the company, its model version, the report
   and the cutoff, and `web allowed: may contain look-ahead` with the number of flagged URLs;
2. the **decision rule**, in the agent's words (`decision_rule` of `kernel.json`);
3. **what mattered and why**: one row per metric, primary first, with role, expected (source and date), found,
   surprise and effect, and the metric's `why` under it; a missing value reads `missing`;
4. the decision and its reason;
5. **what the share did**: entry and exit time and price, marked as 1-minute bar high/low and not real quotes,
   `pnl_pct`, and the observation horizons; a `no_buy`, `abstain` or `skipped_no_kernel` decision is labelled
   a shadow decision, and `no_history` and the other statuses say why there is no trade;
6. the **look-ahead audit**: the URLs the run flagged, if any.

The report title comes from `special_events` and is shown as `(title not recorded)` when it is missing, as for
a run queued before the analyst stored it. The kernel's declared metrics, rule and failed checks come from the
admin API's `kernel` block.

## Model versions

Every kernel, test run and live decision records the **model version** that produced it (NEX-365):
`<agent_version>/i<input_version>`, e.g. `2026-12-20.a1b2c3d/i1`. It lets you tell whether hit rate or
gain moved because the analyst changed.

- **`agent_version`**: the agent definition the kernel was written from, i.e. the date and short hash
  of the newest commit that touched `infra/agents/analyst.md`, `verdict/prep/PROMPT.md`,
  `verdict/template` or `verdict/sdk`. It is computed when the prep image is built and baked into it, so a
  prep image released only for the profile or order-limit scripts keeps the same value. A kernel from an
  older prep image is `unknown/i<n>`.
- **`input_version`**: what the analyst hands the kernel on a release (the bytes behind
  `verdict_input`: today the release text and its language code). It is the constant
  `KERNEL_INPUT_VERSION` in `analyst/src/kernel_input.rs`.

**When to bump `KERNEL_INPUT_VERSION`**: whenever a kernel gets something different on a release: a new
field, a changed text layout (title, blank line, text), another language code, precomputed flags (as
planned in NEX-356). Not for a change to the agent definition (that is `agent_version`), the Claude model
(`prep_runs.model`) or anything a kernel does not receive. The golden test `analyst/tests/kernel_input.rs`
fails when the input changes without a bump; bump the constant, then run
`REFRESH_KERNEL_INPUT_SNAPSHOT=1 cargo test -p analyst --test kernel_input` and commit the snapshot.

Where it shows: `nexus analyst test list` (a `MODEL` column, `--model-version <v>` filters) and
`nexus analyst test status <id>`; the `model_version` variable of "Analyst tests" (test runs only) and
"Analyst results" (live decisions and trades only, from signal's `analyst_decisions`). The dashboards show
only the `agent_version` part for now: the kernel input version rarely changes, so it would only split the
same agent into several rows (add it back to their `CASE` expressions once it does). On "Analyst tests" a
run whose Job uploaded no kernel (still preparing, failed, aborted or rate limited) reads `no upload`. A
decision without a kernel reads `no kernel`, and a row from before NEX-365 reads `unknown` (never backfilled; included under
"All"). Order trading has no kernel and no model version.

## Dashboards

Five Grafana dashboards (folder Nexus) read the analyst; they link to each other.

- **Analyst** (`nexus-analyst`): operations. Preparation runs, kernels, latency p50/p99, quote stream health, recent decisions. It answers "is the analyst running and fast?".
- **Analyst results** (`nexus-analyst-results`, signal's `backtest` database, default range 90 days, refresh 1 min): it answers "does it make money?", "do the kernel's choices beat buying blindly?" and "how fast is each report processed?". Rows: *Results* (time filter on `exit_at`: tiles, gain per report, closed-trade table, compounded curve, gain by holding time), *Speed per report* (on `decided_at`: stage timings per decision, with a Tempo link, and publish to decision on a log scale) and *Coverage* (on `decided_at`: decisions per ISO week by outcome, excluded trades by status). Variables `ticker` and `exchange_mic` (multi, All) come from `simulated_trades`; `model_version` (multi, All, newest first, from `analyst_decisions`; "Model versions") filters every panel, shadow decisions, speed and coverage included, a trade through its decision (`news_id`; a trade whose decision is not stored yet is `unknown`); `include_shadow` (default false) adds shadow trades to the gain-per-report bars. *Results by model version* compares versions side by side: bought trades, hit rate, mean and median `pnl_pct`, and the not-bought shadow trades with their mean.
- **Analyst prep** (`nexus-analyst-prep`, the analyst database through the datasource `Analyst Postgres` plus Prometheus, default range 30 days, refresh 1 min): how well kernel preparation performs and whether a new prep image, prompt or Claude Code version is better or worse. Variables `image` (multi, from `prep_runs.image`, plus `(none)` for runs without one) and `company` (`ticker:MIC`, multi, from `report_targets`); every Postgres panel respects both and the time range, except "upcoming in 24 h", which looks forward from now. A decision-based panel (coverage, live, P&L) is attributed to the image of its accepted kernel's run, else of the target's last run, so reports an image failed to cover count against it. Prometheus panels: the pod CPU and memory panels and the per-image histograms filter by `image` only (pod metrics and histograms have no company label; pods are matched by container image), and "Kernel errors and traps by kind" is unfiltered (`analyst_kernel_errors_total` has neither label). Each says so in its description. Rows: *Coverage* (share of released reports with a kernel accepted at least 1 h before release, target 95 %; reports without one with the last run's outcome and reason; upcoming reports in 24 h without a kernel), *Outcomes* (runs by outcome, rejections by failed check, attempts per report, time left before release at acceptance), *Resources* (CPU, memory, wall phases, turns and tokens per image; pod CPU and memory from Prometheus cover runs that never uploaded), *Output* (WASM bytes, source lines, declared metrics, fixtures, decision cases; kernel run time on live releases), *Live* (declared metrics found on the real release, share of releases with some missing, kernel errors, decisions by type), *P&L* (simulated `pnl_pct` per kernel, mean and median by decision type and image, shadow decisions included) and *Runs* (latest 50 runs with a Loki link per Job). Every query on `prep_runs` and `kernels` carries `test_run_id IS NULL`, so emulated test runs never appear here (`analyst/tests/dashboards.rs` fails otherwise); the *Latest 50 runs* and *Metrics found per kernel* tables show each live kernel's metric roles and `why`, and the latter and the *Which values mattered: drivers per live decision* table show the decision's drivers (`decisions.drivers`: expected, found, surprise, verdict, effect). No code is shown anywhere. The per-run columns (`image`, `cpu_seconds`, `checks`, ...) come from NEX-308 and NEX-305; until those migrations are applied, their panels fail with a missing-column error.
- **Analyst tests** (`nexus-analyst-tests`, the analyst database, default range 90 days, refresh 1 min; NEX-316): the emulated test runs, kept apart from every live view. A banner says they emulate past reports and that web access may leak look-ahead. *Runs*: one row per run (company, report, cutoff, status, decision and whether it is a shadow, `pnl_pct`, flagged URL count, duration), `test_id` links to the detail. *Run detail* (variable `test_id`): the decision rule, **what mattered and why** (one row per metric, primary first: role, why, expected with source and date, found, surprise, effect), decision and reason, the trade (marked 1-minute bar high/low, not real quotes) and observation horizons, the flagged URLs and the acceptance failures. *Across runs*: decisions by type, mean and median `pnl_pct` by decision (shadow included), the metrics most often primary drivers with their mean `pnl_pct` when they said `supports_buy`, and acceptance rejections by check. Variables `company`, `model_version` (multi, All, newest first; every *Runs* and *Across runs* panel filters on it, and `test_id` lists only the runs of the selected versions) and `test_id`, plus the time range (on the run's start). *Results by model version* splits runs, rejections, decisions and the bought test trades' hit rate, mean and median `pnl_pct` by version. `nexus analyst test` prints the same content in the terminal; the `insight` tools `list_analyst_tests` and `get_analyst_test` return it to an LLM.

- **Order announcements** (`nexus-analyst-orders`, the analyst database plus Prometheus, default range 30 days, refresh 30 s; NEX-353): simulated trading on order announcements, apart from the report trades. A banner says the trades are simulated, per share, without fees, and that nothing is bought for real. Variables `company` (multi, from `order_companies`), `decision` (multi) and `limits_company` (one company, for the versions table), plus the time range (on the announcement's publication). Rows: *Overview* (enabled companies, those with active limits, orders and buys in the period, the mean and median live result of closed buys with their count, the share of orders whose value could not be read), *Companies* (one row per company: state, limits, currency, hold, set by the agent with its run or by the owner, age, and, labelled in-sample, the past orders the limits were chosen on, the mean move of the orders they would have bought with that count (`in_sample_moves`) and a note below 10 that this is too few to conclude from; `why_not_trading` says in words why a company is not trading: disabled, no limits proposed with the agent's reason, waiting for a setup run, too few past orders, which checks failed, or no limits yet), *Decisions* (one row per announcement: time, company, title linking to the MFN release, kind, value or "not read", the limit, decision, reason, the evidence sentence, the result or the trade's status, seconds from publication to entry), *Do the limits work?* (live only, closed trades: mean, median, hit rate and count for `buy`, `no_buy`, `undetermined` and `no_limits`; the same by how many times the limit the order was; the mean move at each observation time, bought against not bought; and the trades without a result, by status), *Limits over time* (every version of `limits_company` with its reason, sources and latest check, labelled in-sample, its mean and median with the count they are over and the same too-few note) and *Operations* (publication to decision and receipt to entry p50/p99 from Prometheus, setup runs by outcome, trades by status). Every result shows its number of trades (or, in-sample, of orders), and below 10 the note says the number is too small to conclude from; only closed trades count in results. In-sample figures (from choosing the limits) and live results are never in the same panel. Every empty panel says why in words. `analyst/tests/dashboards.rs` runs every query on a migrated database, empty and seeded, and checks these rules. Alerts: `AnalystOrderConsumerBehind`, `AnalystOrderValuesUnread`, `AnalystOrderEntrySlow` (`docs/guides/metrics.md`, "analyst order trades"). The role needs the grants in `infra/charts/nexus/grafana/README.md` before this dashboard is deployed.

**Datasource role (owner, once).** The datasource connects to database `analyst` as the read-only role `grafana_analyst` with the password in Vault `nexus/grafana` key `GF_ANALYST_DATABASE_PASSWORD` (ExternalSecret `grafana-secret`, env var of the same name). Create the role and set the key before deploying: see `infra/charts/nexus/grafana/README.md`.

Only `closed` trades with `-100 < pnl_pct` count toward any gain; every other trade is counted as excluded, never as 0 %. A gain is per share, spread included, no fees; a release before the open is bought at the open.

**Reading the compounded curve.** Each line is `exp(sum(ln(1 + pnl_pct/100))) - 1` over the closed trades in exit order, starting at the first trade inside the chosen time range (+10 % then -10 % gives -1 %, not 0 %). It assumes all money is reinvested in every trade, so trades that overlap on the same morning make it optimistic. *Strategy* is the closed `buy` trades, *Buy every report* all closed trades (shadow included) and *Not bought* the closed `no_buy` shadow trades: the strategy beats buying blindly only when its line ends above *Buy every report*.

**Alerts** (`infra/charts/nexus/prometheus/rules/nexus.rules.yml`, within 5 minutes of the condition): `AnalystPrepCoverageLow` (a report within 2 h has no accepted kernel; `analyst_next_report_seconds` below 7200), `AnalystPrepFailing` (3 or more preparation failures in 6 h), `AnalystPrepJobStuck` (a Job in namespace `analyst` active longer than `PREP_TIMEOUT` + 5 min, 2100 s at the chart's 1800 s: change both together) and `AnalystKernelRetentionStale` (`analyst_retention_last_success_timestamp` older than 3 h; the metric arrives with NEX-308, until then the alert is silent).

## Kernel tools in `insight`

With `ANALYST_DATABASE_URL` set, the `insight` MCP server opens a lazy, read-only connection (`default_transaction_read_only = on`) to the `analyst` database and offers nine more tools; without it they are not registered and `insight` works as before. `list_analyst_kernels` (`ticker`, `mic`, `since`, `status`, `limit` up to 100) lists kernels with target, version, status, prep image, run outcome, CPU and wall seconds, turns, WASM size, declared metric keys with each metric's `role` and `why`, and `code_available`. `get_analyst_kernel` (`kernel_id`, `include_source`, `include_transcript`, `include_tests`) returns `kernel.json`, the acceptance `checks` with the failed checks, the run stats and the `sha256`; the Rust source, tests and the gunzipped transcript only on request, each cut at 200 KiB with a note, and "code cleared on <date>" once the retention sweep has cleared them. `get_analyst_kernel_results` (`kernel_id`, `include_tests`) returns the decisions the kernel made with the metrics it read, the `drivers` behind each decision (which metric beat or missed its expectation and what that did), `kernel_micros`, the trace id and each simulated trade. The three kernel tools leave out the kernels of emulated test runs unless `include_tests` is true. `list_analyst_tests` (`ticker`, `since`, `limit` up to 100) lists test runs (company, report, cutoff, status, decision, shadow, `pnl_pct`, flagged URLs, duration) and `get_analyst_test` (`test_id`) returns the same content as the CLI's report: the banner, report and cutoff, web access and flagged URLs, the decision rule, one row per metric (role, why, expected with source and date, found, surprise, effect), decision, trade, observations and failed checks. Their descriptions say that test results emulate the past, may contain look-ahead through web access and are not live insight. **Company profile tools** (`insight/src/profiles.rs`, NEX-321; the facts come from automated research, each with its source and `as_of`): `get_company_profile` (`ticker`, `mic`, `as_of`, `sections`) returns the profile grouped by section, each fact with value, source name and URL, `as_of`, `observed_at`, plus `last_static` and `last_dynamic` (the newest successful dynamic or section run: a section refresh also refreshes dynamic sections); with `as_of` each fact is the newest version known at that instant (the point-in-time rule of `analyst::profile`, a day-dated fact known from the end of its day) and the derived sections (`upcoming_events`, `insider_transactions`, read from signal) are as signal knew them then. `list_company_profiles` (`stale_only`) lists the registered companies with their profile ages, whether they are stale (no static run, or the last older than 365 days) and `next_refresh` (the run queued or running, the next annual report; refreshes are triggered, not timetabled). `profile_changes` (`ticker`, `mic`, `since`) lists facts stored since then with the old and new value side by side. `find_companies` (`gics_sector`, `gics_industry`, `competitor_of`) filters on the current `classification/gics` and `competitors/competitors` facts. `insight` cannot depend on the analyst crate (it carries the WASM runtime), so the read SQL is duplicated in `insight/src/profiles.rs` and its `sqlx::test`s pin the same behaviour as `analyst/tests/profiles.rs`.

The CLI: `nexus analyst profile show <TICKER> [--mic] [--as-of <date>] [--json]` prints the sections with sources as footnotes; `refresh <TICKER> [--mic] --static|--dynamic` queues a manual run through the admin API and prints its id; `status <id> [--no-follow]` follows it every 5 s. They reach the loopback admin API like `nexus analyst test`, with a port-forward to `deploy/analyst` (`--context`, default `orbstack`).

WASM bytes are never returned. The existing `insight_tool_*` metrics cover the new tools by name.

**Owner, once, before the chart wires it in:** create a read-only role and put its URL in Vault. A role created before NEX-316 needs `GRANT SELECT ON test_runs, test_decisions, test_trades, test_observations TO insight_ro;` too (the kernel tools join `test_runs`), and one created before NEX-321 `GRANT SELECT ON profile_runs, profile_facts TO insight_ro;` (the profile tools; the grant is also in `infra/charts/insight/insight/README.md`). The derived profile sections and the company lookup use `insight`'s own signal connection.

```sql
-- as a superuser, connected to database analyst
CREATE ROLE insight_ro LOGIN PASSWORD '<password>';
GRANT CONNECT ON DATABASE analyst TO insight_ro;
GRANT USAGE ON SCHEMA public TO insight_ro;
GRANT SELECT ON kernels, prep_runs, prep_transcripts, report_targets, decisions, sim_trades,
    test_runs, test_decisions, test_trades, test_observations, profile_runs, profile_facts TO insight_ro;
```

```bash
vault kv patch secret/nexus/insight \
  ANALYST_DATABASE_URL='postgres://insight_ro:<password>@nexus-postgres.nexus.svc.cluster.local:5432/analyst?sslmode=require'
```

The chart passes the key through its ExternalSecret in a second pull request, after the `insight` image that reads it is released (the chart only runs against the image it pins).

## Tracing

Each release is one trace of the `analyst` service, root span `process special.events`, continuing the
trace nordic-live started at MFN's publish instant. Find it by ticker (Grafana → Explore → Tempo,
`{resource.service.name="analyst" && name="process special.events"}`), from the "Release traces" table on
the Analyst dashboard, or by the `trace_id` of a row in "Recent decisions". The holding period is its own
trace, linked to the release trace. Span details: `docs/guides/tracing.md`.

## Order trades

Apart from reports, the analyst simulates buying a share when a company enabled for order
trading announces an order at or above its limit (NEX-351; limits in `analyst/README.md`,
"Order limits"). Plain code decides, with no agent and no kernel: the parser
(`orders::parse_order`) reads the announcement and `orders::decide::decide` compares it with
the company's active limits in memory. Nothing is traded for real.

An order's size is one number with one unit: a currency, or `MW` for a company whose orders
state a capacity rather than a value (a wind turbine maker's "1,089 MW order"; NEX-364). A
company's limits are in one unit too, and an order is compared only in that unit (or converted
between currencies with the limits' fixed rates). The code treats every unit alike; the setup
agent chooses the unit and says why in its rationale, and the owner sets it with `nexus orders
set --unit`. What counts as an order's capacity (never a turbine's rating, MWh, a running total
or a service agreement): `analyst/README.md`, "Capacity".

```
special.events (company_announcement, own group analyst-orders)
   ─► enabled? parse ─► decide with the limits in memory ─► hand off: entry quote read from the quote book
                                                          └► order_decisions (written after the hand-off)
                                                          └► sim_trades (order_decision_id), never on analyst.trades
```

| Situation | Decision | Trade |
|---|---|---|
| Value at or above the limit (in the limits' unit) | `buy` | yes |
| Below the limit alone, but the day's firm orders together reach `min_day_value` with it (NEX-373) | `buy`, reason `day_total` | yes |
| Limits with a `min_day_value`, and the company was bought already that trading day | `no_buy`, reason `already_bought_today` | shadow |
| Below the limit, or a kind never bought (`option`, `intent`, `negative`, a framework without its limit) | `no_buy` | shadow |
| No readable value, or none in the limits' unit or convertible to it (`no_fx_rate`) | `undetermined` | shadow |
| An enabled company without active limits | `no_limits` | shadow, held for `HOLD` |
| Published more than `MAX_RELEASE_AGE` before it was consumed | `stale` | none |
| Another language version of an announcement already decided | `language_version` | none |
| Not an order | none, counted in `analyst_order_events_total{outcome="not_an_order"}` | none |

**Several orders a day.** Some companies announce several orders a day, none at the limit alone.
Limits with a `min_day_value` (the agent may propose one, the owner sets it with
`--min-day-value`) buy at the announcement that brings the day's firm orders to that total, at
most once per company and trading day. An order after the close counts toward the next trading
day. The sums are kept in memory, so nothing is added to the time from an announcement to its
entry price, and they are rebuilt from `order_decisions` after a restart. Rules:
`analyst/README.md`, "The day total".

A shadow trade shows what buying would have given; it is the only honest test of the limits,
because the history they were chosen on cannot be. The position is held for the limits'
`hold_minutes` (stored on the trade, so a trade keeps its hold when the limits change or the
analyst restarts), never past the close; an announcement outside trading hours is entered at
the next open. Every enabled company is on the quote stream's watch list the whole time, so the
analyst keeps `saxo-stream`'s Saxo connection open all day. Order trades are never sent on
`analyst.trades`, never counted in `analyst_sim_trades_total`, and never read by the report
dashboards or `insight`. How the language versions of one announcement give one trade:
`analyst/README.md`, "Order trades".

### The `nexus orders` command

The owner chooses the companies and sees or sets their limits with `nexus orders` (NEX-352,
`cli/src/orders.rs`). Every subcommand opens a `kubectl port-forward` to deploy/analyst's
loopback-only admin port for its duration (`--context`, default `orbstack`), and takes `--json` (one
JSON document on stdout, progress on stderr). Everything is simulated: no command places an order.

| Command | Effect |
|---|---|
| `nexus orders enable <TICKER>... [--mic <MIC>]` | Enables the companies and queues each one's setup run. Every ticker is tried, one line each; exit 1 if any failed. |
| `nexus orders disable <TICKER>... [--mic <MIC>]` | No new simulated trades; open ones finish. Same output and exit code. |
| `nexus orders list [--all]` | The enabled companies (`--all`: also the disabled ones) with state, firm and framework limit (an amount with its unit: a currency, or MW), hold, age of the limits and who set them (`owner`, or `agent` with its run). |
| `nexus orders show <TICKER> [--mic <MIC>]` | In plain words why it is (not) trading, then the active limits (with their unit) with the agent's reasons and sources, the newest version's checks (labelled in-sample), the past orders with their value and unit, and moves (20 newest; `--json` has all), the latest setup run and the latest decisions. |
| `nexus orders refresh <TICKER> [--mic <MIC>] [--no-follow]` | Queues a setup run (or follows the one already queued or running), prints its id and follows it every 5 s until it ends. Ctrl-C stops following, not the run; `--no-follow` returns at once. Exit 1 for a rejected, failed, timed-out or cancelled run. |
| `nexus orders set <TICKER> --min-value 50m --unit <CUR> [--min-framework-value <AMOUNT>] [--min-day-value <AMOUNT>] [--hold 90m] [--reason <TEXT>]` (`--currency` is the same as `--unit`) | The owner's limits, which win over the agent's. `--min-day-value` also buys when the day's firm orders together reach it (at least `--min-value`). The amounts are shown back in full first, then what the limits would have bought on the company's past orders (in-sample: the same history, no forecast), then they are set. |
| `nexus orders set <TICKER> --unit MW --min-value 300 [--min-framework-value 1000] [--hold 2h] [--reason <TEXT>]` | The same in MW (NEX-364), for a company whose orders state a capacity rather than a value. Every unit is handled alike: an order is compared in the limits' unit only, so an order stated in another unit is not bought (`undetermined`, `no_fx_rate`). |
| `nexus orders unset <TICKER> [--mic <MIC>]` | Removes the owner's limits. The newest agent version that passed its checks while they were set applies again, else the one active before them, never one from before the agent's last "no limits". |

A ticker listed on two exchanges needs `--mic`; the error names both. Amounts are whole units
of the currency and accept `50m`, `500k`, `1.2bn`, `50 000 000` and `50000000`, read as exact
decimals; a plain number under 1000 (`50`) is taken as it is, with a warning that it means 50
`<CUR>`, not 50 million. `--hold` accepts `90m`, `90`, `2h` and `1h30m` (trading minutes,
default 2 h). `show` gives one of: trading on the agent's or the owner's limits; disabled; too few
past orders (how many, how many needed); the newest limits failed their checks (which, with what
was found and required); the agent proposed no limits (its reason); waiting for setup run `<ID>`
(and until when Claude is paused, if it is); or no limits with the last run's outcome. An
unreachable analyst, or a port-forward that cannot be opened, is one error line and exit 1.

How order trading was verified end to end (recorded announcements on a real database, no
look-ahead, hand-checked results, load) and the guide for the live pilot:
`docs/validation/analyst-orders.md`.

## Limitations

Forward-only (no history is replayed); simulated, with no fees, spread beyond the quotes or market impact;
a release before the open is entered at the first tradable quote of the session, so the entry includes the
opening move; every preparation costs LLM tokens (see the cost panel).
