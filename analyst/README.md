# analyst

Prepares and runs per-report WASM kernels. Before each upcoming quarterly or annual
report of a registered Nordic company, a Claude agent writes a small kernel for that
one report; when the release arrives, the analyst runs it on the release text and
simulates a trade (nothing is traded for real).

This crate holds:

* the **kernel runtime** (`KernelRuntime`, `LoadedKernel`): loads a WASM kernel
  with no imports, a 64 MiB memory cap and a 50 ms deadline, and runs it (`run`, the
  release path's one call, and `find` / `decide`, the kernel's two halves, for the
  validator). Results and how it was measured: `BENCHMARK.md`;
* the **database** (`migrations/`, `Store`): report targets, kernels, preparation
  runs and notes, applied by the service at startup;
* the **scheduler** (`Scheduler`): decides, per upcoming report, when to start
  preparing a kernel;
* the **notes consumer** (`NoteHandler`): stores the notes users add through
  `nexus expect` and wakes the scheduler;
* the **launcher** (`KubeLauncher`) and the **Job watcher** (`PrepWatcher`): start each
  preparation as a Kubernetes Job and tell the scheduler how it ended (below);
* the **order parser** (`orders::parse_order`): reads an order announcement's kind and value,
  deterministically (below, "Order announcements");
* the **order trades** (`orders::live::OrderProcessor`, consumer `analyst-orders`): live order
  announcements decided with the limits in memory and simulated by the trade runner, apart from
  the report trades (below, "Order trades");
* the **order limits** (`orders::limits::OrderLimits`): which companies take part, their
  versioned limits, the order history and the checks that activate limits (below, "Order
  limits");
* the **API** (`api`, on `API_PORT`): `/healthz`, `/readyz` and `POST /kernels`, where a
  Job uploads its kernel, and the **validator** (`acceptance`) that accepts or rejects it
  (below).

## Configuration

All settings are environment variables. Durations use the syntax of the `humantime`
crate: `12h`, `1h30m`, `50ms`.

| Variable | Default | Meaning |
|---|---|---|
| `DATABASE_URL` | required | The analyst's own database (`analyst`). Migrations run at startup. |
| `SIGNAL_DATABASE_URL` | required | Signal's database. Opened read-only (`default_transaction_read_only = on`) and lazily. |
| `KAFKA_BROKERS` | required | Bootstrap servers for the notes consumer. |
| `PREP_LEAD` | `12h` | How long before a report its preparation starts. |
| `PREP_MIN_LEAD` | `1h` | A preparation that cannot finish this long before the report is not started, and a retry that would land inside it is not scheduled. |
| `PREP_MAX_CONCURRENT` | `2` | Most preparations running at once. |
| `PREP_MAX_ATTEMPTS` | `3` | Most preparations started for one report in one cycle. A failed run is retried after 5 minutes. |
| `RATE_LIMIT_PAUSE` | `30m` | The first pause of all Claude Jobs after a usage limit with no reported reset time, doubled per consecutive limit. |
| `RATE_LIMIT_PAUSE_MAX` | `5h` | The longest backoff pause (a reported reset time is not capped by it). |
| `SCHEDULER_TICK` | `60s` | How often the schedule is read (also right after a note arrives). |
| `ANALYST_TICKERS` | empty | Optional `TICKER:MIC,TICKER:MIC` allowlist for rollout; empty means every registered company. |
| `KERNEL_DEADLINE` | `50ms` | How long a kernel may run on a release. |
| `NOTES_TOPIC` | `analyst.notes` | Kafka topic of `ReportNote` events (consumer group `analyst`). |
| `SPECIAL_EVENTS_TOPIC` | `special.events` | Kafka topic report releases arrive on (consumer group `analyst-releases`, starting from the latest offset). |
| `DECISIONS_TOPIC` | `analyst.decisions` | Kafka topic the decisions (`AnalystDecision`) are produced on, keyed `ticker:mic`. |
| `MAX_RELEASE_AGE` | `15m` | A release published longer ago than this when it is consumed is recorded as `stale` and never traded. |
| `REPLAY_MAX_AGE` | `7d` | A release published longer ago than this when it is consumed is **too old**: it queues no static or section profile run, and writes no `decisions` or `order_decisions` row (counted as `ignored_too_old`). Exactly at the limit is not too old, nor is a publish time in the future. Must not be below `MAX_RELEASE_AGE`, else the analyst refuses to start. See "Static profile runs", "The release path" and "Order trades". |
| `HOLD` | `2h` | How long a simulated trade is held, in trading minutes (above zero, at most 24h). |
| `ORDER_MIN_PAST_ORDERS`, `ORDER_MIN_BOUGHT`, `ORDER_MIN_MEAN_MOVE_PCT`, `ORDER_MIN_MEDIAN_MOVE_PCT`, `ORDER_HOLD_MIN_MINUTES`, `ORDER_HOLD_MAX_MINUTES`, `ORDER_MIN_BAR_ORDERS`, `ORDER_FX_MAX_AGE`, `ORDER_MIN_POST_ENTRY_MOVES` | `5`, `3`, `0`, `0`, `5`, `480`, `5`, `7d`, `5` | The thresholds of the order limit checks; see "Order limits". |
| `ORDER_LIMITS_REFRESH` | `1s` | How often the active order limits are read into memory (also right after every change). |
| `ORDER_BARS_MAX_AGE` | `36months` | How far back Saxo serves minute bars ("Minute based data is only available for the last 36 months"): the order history asks no bars for an older announcement and caches it as `no_history`, judged on its daily reaction (NEX-368). Must be above 0. |
| `OBS_HORIZONS` | `1m,5m,15m,30m,60m,close` | When after entry the bid is observed; ascending durations, `close` (the session cutoff) only last. |
| `CLOSE_BUFFER` | `5m` | Continuous trading ends this long before the close (the closing auction). |
| `ENTRY_MAX_WAIT` | `5m` | How long the entry waits for a tradable quote (on the stream: for the next update; on the fallback: retried). |
| `QUOTE_MAX_AGE` | `1h` | Oldest Saxo timestamp a fallback (`GET /quote`) quote may have; above zero. Does not apply to the stream. |
| `WATCH_LEAD` | `12h` | An active report target is watched on the stream from this long before its expected time. |
| `QUOTE_STREAM_URL` | `ws://saxo-quotes.chronicle.svc.cluster.local:8080/quotes/stream` | `saxo-stream`'s quote WebSocket. |
| `QUOTE_STREAM_HEARTBEAT_TIMEOUT` | `3s` | The stream is unhealthy when no `saxo-stream` heartbeat arrived within this long. |
| `QUOTE_CONCURRENCY` | `8` | The most quote requests in flight at once. |
| `SAXO_QUOTES_URL` | `http://saxo-quotes.chronicle.svc.cluster.local:8080` | `saxo-stream`'s internal quote endpoint; only `GET /quote` is ever called, as the fallback when the stream is not healthy. |
| `TRADES_TOPIC` | `analyst.trades` | Where simulated trades are produced. |
| `PREP_IMAGE` | unset | The preparation Job image (`infra/Dockerfile.analyst-prep`). Set: preparations are Kubernetes Jobs (`KubeLauncher`); unset: `NoopLauncher`, nothing starts. |
| `PREP_NAMESPACE` | `analyst` | The namespace the Jobs run in. |
| `PREP_TIMEOUT` | `30m` | The Job's `activeDeadlineSeconds`: seconds (`1800`) or a duration. |
| `PREP_UPLOAD_URL` | required with `PREP_IMAGE` | Where the Job uploads its kernel. |
| `PREP_CPU_REQUEST` | `1` | A Job's CPU request (no CPU limit). |
| `PREP_MEMORY_REQUEST` | `2Gi` | A Job's memory request. |
| `PREP_MEMORY_LIMIT` | `4Gi` | A Job's memory limit. |
| `API_PORT` | `8081` | The HTTP API: `/healthz`, `/readyz`, `POST /kernels`, `POST /profiles`. |
| `PROFILE_MAX_CONCURRENT` | `1` | Most profile Jobs at once, apart from the preparation slots. |
| `PROFILE_STATIC_MAX_AGE` | `365d` | A static profile older than this is rebuilt when its company is registered again. |
| `PROFILE_STATIC_MODEL` | `opus` | The model of a static profile Job. |
| `PROFILE_STATIC_BUDGET_USD` | `10` | The Claude Code budget of a static profile Job (per Claude Code run; a corrected upload runs it a second time). A cap on the size of one run in Claude Code's cost estimate; nothing is billed on the subscription ("Claude subscription and usage limits"). |
| `PROFILE_STATIC_MAX_TURNS` | `80` | The turn limit of a static profile Job. |
| `PROFILE_STATIC_TIMEOUT` | `45m` | The Job's `activeDeadlineSeconds` for a static profile. |
| `PROFILE_UPLOAD_URL` | `PREP_UPLOAD_URL` with `/kernels` replaced by `/profiles` | Where a profile Job uploads its facts. |
| `PROFILE_TICK` | `10s` | How often the profile scheduler looks for a free slot, besides when a run is queued. |
| `TICKERS_TOPIC` | `company.tickers` | Kafka topic of company registrations (consumer group `analyst-profiles`, starting from the latest offset). |
| `ADMIN_PORT` | `8082` | The admin API, bound to `127.0.0.1` only and in no Service, must differ from `API_PORT`: the test runs (always, "Test runs") and the profile triggers (with `PREP_IMAGE`). |
| `LINEAR_API_KEY` | unset | The Linear key the service files data requests with ("Data requests"). Unset: requests are stored and not filed. Held by the analyst process only, never passed to a Job. A personal API key is sent as it is, an OAuth token (`lin_oauth_...`) as a bearer token. |
| `LINEAR_API_URL` | `https://api.linear.app/graphql` | Linear's GraphQL endpoint (a test points it at a fake). |
| `PROFILE_REQUEST_TEAM` | `NexusBoard` | The Linear team data request issues are filed in. |
| `PROFILE_REQUEST_ASSIGNEE` | `Lasse Alm` | Who the issues are assigned to: a display name or a user id. Never the backend agent. |
| `PROFILE_REQUEST_MAX_NEW_PER_DAY` | `3` | The most new issues in any 24 hours; further requests wait. |
| `PROFILE_DYNAMIC_ENABLED` | `false` | Refresh the dynamic profile ("Dynamic profile refreshes"): the schedule and the event-driven refresh. Needs `PREP_IMAGE` (like every profile run); stays off until the preparation image holds `PROFILE_MODE=dynamic`. |
| `PROFILE_DYNAMIC_INTERVAL` | `21d` | How often each company's dynamic profile is refreshed: a whole number of days. |
| `PROFILE_DAILY_WINDOW` | `00:00-24:00` | The hours of the Europe/Stockholm day scheduled refreshes are placed in (`HH:MM-HH:MM`, `24:00` allowed as the end; it must end after it starts). |
| `PROFILE_EVENT_REFRESH` | `true` | An announcement that reads like a board or management change queues a refresh of that section (with `PROFILE_DYNAMIC_ENABLED`). |
| `PROFILE_DYNAMIC_MODEL` | `sonnet` | The model of a dynamic or section Job. |
| `PROFILE_DYNAMIC_BUDGET_USD` | `3` | The Claude Code budget of a dynamic or section Job (per Claude Code run; a corrected upload runs it twice). A cap on the size of one run, like `PROFILE_STATIC_BUDGET_USD`. |
| `PROFILE_DYNAMIC_MAX_TURNS` | `60` | The turn limit of a dynamic or section Job. |
| `PROFILE_DYNAMIC_TIMEOUT` | `30m` | The `activeDeadlineSeconds` of a dynamic or section Job. |
| `PROFILE_CATCHUP_SPREAD` | `4h` | Over how long the refreshes missed while the analyst was down are spread. |
| `TEST_MAX_CONCURRENT` | `1` | The most test runs active at once, apart from `PREP_MAX_CONCURRENT`. |
| `MFN_BASE_URL` | `https://mfn.se` | Where a test run fetches its target report's text. |
| `KERNEL_CODE_RETENTION` | `30d` | How long the code of a finished kernel (rejected, superseded, spent) is kept; above zero. See "Code retention". |
| `METRICS_PORT` | `9464` | `/metrics` port. |

## How the scheduler works

Every tick, and right after a note is stored, one pass:

1. **Reads the schedule.** The winning scheduled reports of signal's `special_events`:
   `status = 'scheduled' AND superseded_by IS NULL AND source IN ('mfn','mfn_release')
   AND event_type IN ('quarterly_report','annual_report')`, looking ahead
   `PREP_LEAD + 7 days`. This is how signal marks the winner of the two calendar sources
   (`signal/src/calendar_sources.rs`, `docs/guides/nordic-companies.md`).
2. **Places each report in time.** With a time of day, `expected_at` is signal's
   `occurred_at` (the Stockholm-local time as an instant). Without one it is the start of
   `expected_date` in the exchange's own time zone (`exchanges.timezone`), the earliest the
   report can come. All instants are `timestamptz`/UTC; one `Clock` provides "now".
3. **Follows changes.** A target is matched to its report by the `special_events` row id,
   or, when the other calendar source starts to win and the row id changes, by ticker,
   exchange, kind and fiscal period (the period must be known). Any other report is a new
   target. A changed date or time updates the target and its `prep_due_at`
   (`expected_at − PREP_LEAD`). A report that left the schedule cancels a `waiting` or
   `preparing` target.
4. **Prepares again when it matters.** A `ready` target is prepared again (its old kernel
   is superseded only when the new one is accepted) when a note for its company and period
   (or with no period) arrived after the accepted kernel was created, or when its date moved
   later by more than `PREP_LEAD` past the date the kernel was prepared for. A date that
   moves earlier keeps the kernel. A `failed` target gets one more attempt when a new note
   arrives.
5. **Starts what is due.** A `waiting` target is due when `now ≥ prep_due_at` and
   `expected_at − now ≥ PREP_MIN_LEAD`; at most `PREP_MAX_CONCURRENT` run at once, the
   soonest report first. A `PrepLauncher` starts each, with the notes that apply to the report:
   `KubeLauncher` when `PREP_IMAGE` is set, else `NoopLauncher`, which starts nothing.

## Claude subscription and usage limits

Every Job the analyst starts (preparation, test run, static, dynamic and section profile) runs
Claude Code on the analyst's own Claude subscription token (`CLAUDE_CODE_OAUTH_TOKEN`, from
`claude setup-token`), never on an API key, and there is no fallback credential (NEX-330; how to
store and rotate it, and the rollout: the chart README, "Claude subscription token").

**Expiry.** The token is valid for about a year and cannot renew itself. `src/credential.rs`
reads its date (`CLAUDE_CODE_OAUTH_TOKEN_EXPIRES_AT`, RFC 3339 date or date-time, a date alone
meaning 00:00 UTC, as conductor reads its own) from the Secret `analyst-credential-meta` through
the Kubernetes API, at startup and every 10 minutes, so a rotation needs no restart. It runs only
with `PREP_IMAGE` set (no Jobs, no token) and exports
`analyst_claude_credential_expiry_timestamp_seconds` and `analyst_claude_credential_expiry_known`
(0, and a warning in the log, when the Secret, the key or a valid date is missing; the expiry
gauge then keeps its last value, as a gauge cannot be removed).

**Usage limits.** A Job whose Claude Code run fails on a usage or rate limit says so in a
machine-readable way: the entrypoint reads Claude Code's own error fields (the result's
`api_error_status` 429, an assistant message with `error: "rate_limit"` or `api_error_status`
429, or a `rate_limit_event` with status `rejected`; never the model's text) and posts an abort
with `failure_reason: "rate_limited"`, its stats and transcript (`verdict/prep/README.md`). The
analyst stores the attempt with `failure_reason = 'rate_limited'` (`prep_runs`, `profile_runs`; NULL
for every other run; an unknown value is logged and ignored) and counts it under outcome
`rate_limited` in `analyst_prep_runs_total`, `analyst_profile_runs_total` and
`analyst_test_runs_total`, and under reason `rate_limited` in `analyst_prep_failed_total` (NEX-330).

**The shared pause** (NEX-335, `src/pause.rs`, table `claude_pause`, one row). The conductor agents
use the same subscription, so a limit is not a failure of the run but of the subscription. When any
Job ends rate-limited the analyst starts **no new Claude Job of any kind** (preparation, test run,
order-limit run, profile) until the pause ends; Jobs already running are left alone. The pause is persisted: a
restart during it starts no burst.

* *When it ends.* The reset time Claude Code reports (the last `rate_limit_event`'s
  `rate_limit_info.resetsAt`, sent in the abort as `rate_limit_resets_at`) is used as it is, even
  beyond `RATE_LIMIT_PAUSE_MAX` (a weekly limit resets days later; capped at 7 days). Without one:
  `RATE_LIMIT_PAUSE` (30 min), doubling per consecutive limit (1 h, 2 h, 4 h), at most
  `RATE_LIMIT_PAUSE_MAX` (5 h).
* *The probe.* After the pause exactly one Job starts, claimed atomically across the four
  schedulers (within one scheduler tick of the pause end). A Job that gets a result (a kernel
  accepted or rejected, profile facts stored) resumes normal running and resets the backoff; a
  rate-limited probe pauses again with the next step; any other end gives the probe slot back.
* *Only the probe escalates.* A run that started before the current pause began and ends
  rate-limited (several Jobs hit the limit together) is put back but takes no step.
* *Not a failure.* A rate-limited **order-limit** run goes back to `queued` the same way as a
  profile run (`order_limit_runs.rate_limited_count`, no attempt used). A rate-limited **profile** run goes back to `queued` with `run_after` at the
  pause end, keeping its queue time, and `profile_runs.rate_limited_count` counts how often (the
  Job and token are forgotten, `failure_reason` stays `rate_limited`). A rate-limited
  **preparation** goes back to `waiting` with `retry_after` at the pause end and gives its attempt
  back, so `PREP_MAX_ATTEMPTS` is untouched; the attempt's own `prep_runs` row keeps
  `failure_reason = 'rate_limited'`. If the pause ends after `expected_at - PREP_MIN_LEAD` the target
  ends as when out of time (an accepted kernel stays `ready`, else `failed`) and
  `analyst_prep_missed_rate_limited_total` counts it (alert `AnalystPrepMissedRateLimited`).
* *Preparations first.* A profile never starts while a preparation is waiting to start (`waiting`,
  start time reached, still able to finish before `PREP_MIN_LEAD`), paused or not; so the static
  backfill cannot take a slot of the probe from a due preparation. The same holds for an
  order-limit run, which also waits while a test run is queued; a profile waits while an
  order-limit run is queued. While recovering a test run also waits for a preparation, and the
  probe order is preparation, test run, order-limit run, profile. This holds a profile only as
  long as a preparation waits for a free slot or the next tick.
* *Test runs.* A test run runs once: started while paused it fails at once with `Claude paused
  until <time>` and starts no Job, as does one whose Job ends rate-limited (outcome `rate_limited`).
  `nexus analyst test` shows that message.
* *Manual profile requests* (`POST /profiles/<ticker>/<mic>/static|dynamic`, `nexus analyst
  profile refresh`) during a pause are queued as usual; the answer has `paused_until` and the CLI
  prints it.

Metrics: `analyst_claude_paused`, `analyst_claude_pause_until_timestamp_seconds`,
`analyst_claude_pauses_total`, `analyst_rate_limited_runs_total{kind}` and
`analyst_prep_missed_rate_limited_total`; alerts `AnalystClaudeRateLimited` (paused over 2 h) and
`AnalystPrepMissedRateLimited` (critical).

**Budgets** (`--max-budget-usd`: `PREP_MAX_BUDGET_USD` in the image, `PROFILE_STATIC_BUDGET_USD`,
`PROFILE_DYNAMIC_BUDGET_USD`) keep their settings and defaults. Nothing is billed on a
subscription; they cap the size of one run in Claude Code's cost estimate. Claude Code 2.1.355,
which the image pins, checks the budget against that estimate whatever the credential; this was
read from the 2.1.285 client (the changelog up to 2.1.355 changes only the prices) and is still
to be confirmed by a live run on the token. Should it not hold,
the turn limit and the Job's deadline are the cap.

## The launcher and the Job watcher

`KubeLauncher` (`src/launcher.rs`) creates one Job per run in `PREP_NAMESPACE`, named
`analyst-prep-<run id>-<random>`:

* labels `app.kubernetes.io/name: analyst-prep` (on the Job and its pod; the NetworkPolicy
  `analyst-prep` selects it) and `analyst-prep/run-id: <run id>`;
* `backoffLimit: 0` (a failure is retried by the scheduler, never by Kubernetes),
  `activeDeadlineSeconds = PREP_TIMEOUT`, `ttlSecondsAfterFinished` one day so the logs can be read;
* env `PREP_UPLOAD_URL`, `PREP_UPLOAD_TOKEN`, `PREP_INPUT` (and `PREP_TEST_CUTOFF` for a test
  run), and `CLAUDE_CODE_OAUTH_TOKEN`, the analyst's Claude subscription token, from the secret
  `analyst-prep-secret` (`secretKeyRef`, Vault key `nexus/analyst-prep`); **never**
  `ANTHROPIC_API_KEY`, which Claude Code would prefer and bill on the API (tests check the exact
  environment of every kind of Job); no service account token, no other secret, non-root (uid 1000), no capabilities, a read-only root filesystem with `emptyDir`
  volumes at `/work` and `/tmp` (the only writable paths, as the image expects);
* requests `PREP_CPU_REQUEST` / `PREP_MEMORY_REQUEST`, a `PREP_MEMORY_LIMIT` memory limit.

`PREP_INPUT` follows `verdict/prep/README.md`: the company (ticker, MIC, name, `mfn_slug`,
currency) from signal's `companies`, the report from the target, the company's 8 latest
quarterly and annual report releases before the preparation started (signal's `special_events`,
`status = 'occurred'`, no corrections), the notes the scheduler found (`Store::notes_for`) and
the languages of the company's country (`model::nordic`). A company without an `mfn_slug` is a
launch error and no Job is created. Each run gets a fresh token of 32 random bytes (hex); only
its SHA-256 (hex, of the token as sent) is stored, in `prep_runs.upload_token_hash`, with the
Job's name. The token is never logged: the Job is logged with it replaced, and a failed create's
error is scrubbed of it.

`PrepWatcher` (`src/prep_watch.rs`) watches the Jobs with the label and re-lists them every
60 s as the fallback. For a finished Job whose run is still `running`:

* failed: the run fails with Kubernetes' reason and message;
* past its deadline (`DeadlineExceeded`): the run times out;
* succeeded: no upload was accepted (an accepted upload closes the run first), so the run fails
  with `no_upload`.

A run already closed is left alone. The scheduler then retries or gives up as for any failed
run. At startup, before the scheduler's first pass, every `running` run is reconciled: no Job
→ `failed` (`job_missing`), a finished Job → as above, a running Job → watched. The re-list also
closes a running run with no Job as `job_missing` once it is 2 minutes old.

## The API and kernel acceptance

`src/api.rs` serves on `API_PORT`, apart from `/metrics`:

* `GET /healthz`: 200 while the process runs. The server starts before the accepted
  kernels are preloaded.
* `GET /readyz`: 503 until `preload` has loaded the accepted kernels, then 200.
* `POST /kernels`: a preparation Job's upload (`verdict/prep/README.md`, "The upload").
  The SHA-256 (hex) of the bearer token must equal a run's `upload_token_hash`
  (compared in constant time), else 401 with no detail. A run that is no longer
  `running` gives 409, so a run gets one accepted or rejected upload. The body limit is
  32 MiB (413); a body that is not JSON, not an upload, or whose `wasm` is not base64
  gives 400 and leaves the run running.
  * `{"abort": "<reason>"}`: the run fails with the reason and the scheduler retries;
    `already_released` closes the run and cancels the target instead. 200.
  * A kernel: loaded and validated on the blocking pool, then, while holding the lock
    every run change takes (`Scheduler::finish_upload`, so the Job watcher cannot
    interleave), stored in `kernels` with the target's next version and `metadata` =
    `{kernel: kernel.json, tests, fixtures: [{news_id, lang, foreign}]}`, in the same
    transaction that closes the run (nothing is stored when the run is no longer
    running, 409).
    * The upload's `agent_version` (NEX-365) is stored in `kernels.agent_version`, `unknown` when it is
      missing or not a version (an older prep image); it never rejects an upload. A test run's kernel
      also sets `test_runs.agent_version`. See "Model versions".
    * **Accepted**: status `accepted`, the target's previous accepted kernel becomes
      `superseded` in the same transaction, the run succeeds (target `ready`), and after
      the commit the kernel goes into the `KernelRegistry` (loaded and warmed) under its
      `kernels.id`, which the release path records as `decisions.kernel_id`. 201.
    * **Rejected**: status `rejected` with `rejection_reason` (one line per failed
      check); the run is `rejected` with the same summary, and the scheduler's retry
      gives the agent another attempt. 422 with the failed checks as JSON.

The validator (`src/acceptance.rs`, `acceptance::validate`) is a pure function of the
kernel's calls, `kernel.json`, the uploaded fixtures and a cutoff: the run's
`prep_runs.started_at` for an upload, the run's own cutoff for a test run (passed in
by the caller). It checks the agent's own claims and never knows a metric name:

| Check | Fails when |
|---|---|
| `load` | The module does not load (`KernelRuntime` validation, including `verdict_find` and `verdict_decide`), or any call traps, times out (`KERNEL_DEADLINE`) or returns bad output. |
| `declared` | `kernel.json` has no metric, no own-company fixture with an expected value, fewer than 3 `decision_cases`, or none expecting `buy`, `no_buy` or `abstain`; or it declares a fixture that was not uploaded. |
| `roles` | A metric has no `role` of `primary`, `secondary` or `context`, or no metric is `primary`. |
| `mechanism` | A `primary` or `secondary` metric's `why` is empty or one word (it must say how a deviation from the expectation moves the share price). |
| `expectation` | A `primary` or `secondary` metric has no `expected`, or an `expected` (on any metric) lacks a decimal-string `value`, a `unit`, a `source` or a `source_date` (`YYYY-MM-DD`), or has a `source_url` that is not a string. |
| `lookahead` | An `expected.source_date` is after the cutoff's date (UTC). |
| `find` | On an own-company fixture, `verdict_find` misses an expected key, or its `current` / `prior` differ as decimals (`rust_decimal`, never `f64`; `1234.50` equals `1234.5`); an expected `null` must be absent. Expected values must be decimal strings: a JSON number is a `declared` failure, since it has already gone through `f64`. |
| `undeclared_key` | `find` reports a key not in `kernel.json`'s `metrics`. |
| `foreign` | On another company's fixture, `find` reports a `current` value for a declared key. |
| `decide` | `verdict_decide(metrics)` of a decision case gives another decision than `expected_decision`. |
| `drivers` | That result has no `drivers`, a driver whose key is not a declared metric with a role, a `context` driver whose effect is not `none`, or a `reason` that names no driver's key. |
| `consistency` | `verdict_run` on an own-company fixture returns other metrics than `verdict_find`. |

It judges no strategy and uses no historical outcome: decision cases are invented
metrics, and the dated expectations must predate the cutoff, so there is no look-ahead. An accepted kernel is in the registry within a
second of the upload (`analyst_kernel_accept_seconds`).

## Run stats and transcripts

Every run that ends through the API stores what is known about it in `prep_runs`, in the same transaction
that closes the run (an upload, a rejection and an abort alike; a `409` stores nothing):

* **Identity**: `image`, set by the launcher at launch; `claude_code_version` and `model`, reported by the Job.
* **Resources**, measured by the Job from its own cgroup: `cpu_seconds`, `memory_peak_bytes` (empty when
  `memory.peak` is absent), `wall_seconds` and the phases `fetch_seconds`, `claude_seconds`, `build_seconds`.
  A Job that dies without uploading has them empty; the "Analyst prep" dashboard then uses the pod metrics.
* **Agent**: `turns`, `input_tokens`, `output_tokens` from Claude Code's final result. No dollar cost.
* **Output**, measured by the analyst from the upload: `wasm_bytes`, `source_lines`, `source_bytes`,
  `declared_metrics`, `fixtures`, `decision_cases`, `kernel_id` (accepted or rejected) and `checks` (the
  validator's result: `failures` and how many comparisons each check ran). An abort has none of these.

`stats` and `transcript` in the upload are read leniently: a field that is missing, negative or of the
wrong type is left empty, and a transcript that is not base64, not gzip or over 8 MiB is not stored. Neither
ever makes an upload fail. The transcript (`prep_transcripts`, gzip, `truncated` when the Job cut it) is
stored with the run.

The histograms `analyst_prep_cpu_seconds`, `analyst_prep_wall_seconds` and
`analyst_prep_memory_peak_bytes`, labelled `image` and `outcome` (`succeeded`, `rejected`, `failed`), are
recorded when a run's stats are stored (`docs/guides/metrics.md`).

## Code retention

A kernel is *finished* when it becomes `rejected`, `superseded` or `spent` (`kernels.closed_at`: the close
of its run for a rejected one, the next acceptance for a superseded one, the decision for a spent one). An
hourly sweep (`retention.rs`, the first one at startup) clears, for every kernel finished longer than
`KERNEL_CODE_RETENTION` ago:

* `kernels.source` and `kernels.wasm` (set to `NULL`) and the `tests` in `metadata`; `code_cleared_at` is set;
* the transcript of the run that made the kernel; the transcript of a run that ended without a kernel (an
  abort) is deleted once the run is that old;
* the transcript of every profile run that finished that long ago (`profile_transcripts`; the run's
  numbers and its facts are kept).

An `accepted` kernel is **never** cleared, however old: its report may still come. The database enforces it
(`code_cleared_at` is allowed only on a finished kernel, and `source` and `wasm` may be `NULL` only once
cleared). Kept for ever: `sha256`, `kernel.json` and the fixture ids in `metadata`, `checks`, every
`prep_runs` number, the decisions and the simulated trades. Kernels are still never deleted. Metrics:
`analyst_kernel_code_cleared_total` and `analyst_retention_last_success_timestamp` (alert
`AnalystKernelRetentionStale`).

## Company profiles

Each registered company has a **profile** (`src/profile/`): versioned facts that the profile Jobs upload
(the Jobs, the MCP tools and the feed into preparation are separate tasks). Profiles are **point-in-time**:
a test run that emulates an old report may only see what was known then.

* **The schema** is `profile/schema.json`, compiled into the binary (`ProfileSchema::bundled`): sections,
  their keys, each key's value shape and whether it is `timeless`. `static` sections (`identity`,
  `classification`, `business`, `competitors`, `dependencies`, `watched_kpis`) are timeless unless an
  `as_of` is given; `dynamic` ones (`board`, `management`, `shareholders`, `guidance`,
  `announcements_summary`, `short_positions`) always need an `as_of`; `derived` ones (`upcoming_events`,
  `insider_transactions`) are read live from signal and never uploaded. The shape language is described at
  the top of `src/profile/schema.rs`.
* **`profile_runs`**: one row per Job: company, `kind` (`static`, `dynamic`, or `section` with its
  `section`), `trigger` (`registered`, `backfill`, `schedule`, `event`, `manual`, `annual_report`),
  `status` (`running`, `succeeded`, `failed`, `timed_out`), the image, the Job's numbers (model, CPU,
  memory, wall, turns, tokens, as for `prep_runs`), the facts stored and unchanged. Its transcript is in
  `profile_transcripts` and deleted 30 days after the run finished (`retention.rs`).
* **`profile_facts`** is append-only (a trigger refuses a delete and every update but setting
  `superseded_at` once): `section`, `key`, `value` (JSONB), `source_name`, `source_url`, `as_of`,
  `observed_at`, `run_id`, `superseded_at`. `as_of` is an RFC 3339 instant or a `YYYY-MM-DD` day
  (`as_of_precision`); `known_from` is the instant a read may see the fact: the instant, or **the end of
  the day** (next UTC midnight) for a day, so a fact dated with the report's own day never leaks into a
  read earlier that day.
* **Versions.** Per `section/key` the version ranking highest is current (exactly one has
  `superseded_at IS NULL`): ranked by `known_from` (a timeless fact without `as_of`: when it was stored),
  then by when it was stored. A new fact that outranks the current one supersedes it, unless the value is
  the same, when nothing is stored (`facts_unchanged`); an older one (a backfill) is stored as history,
  already superseded.
* **The upload.** `POST /profiles` with the run's bearer token (SHA-256 in
  `profile_runs.upload_token_hash`, constant-time compare): `{"facts": [{"section", "key", "value",
  "source_name", "source_url"?, "as_of"?}], "stats"?, "transcript"?}` (`stats` and `transcript` as for
  `POST /kernels`). Unknown sections or keys, a derived section, a section outside the run's kind, a wrong
  shape, a missing `as_of` on a dated key, an unreadable or future `as_of` (over 5 minutes ahead) reject the
  whole upload: **422** `{"status": "rejected", "problems": [{"path", "problem"}]}` listing every
  problem, nothing stored, the run stays `running` (its `detail` holds the problems) so the Job can correct
  and send again. A valid upload is stored in one transaction and ends the run `succeeded` (201
  `{"status": "stored", "stored", "unchanged"}`); `{"abort": "<reason>"}` ends it `failed`; 401 for a
  bad token, 409 for a run no longer running, 413 over 32 MiB.
* **Reads** (`Profiles`): `profile(ticker, mic, as_of)` returns, per `section/key`, the current version,
  or at `as_of` the highest-ranking version that is timeless or has `known_from <= as_of`; dated facts
  after it are never returned. `changes(ticker, mic, since)` lists facts added or superseded after
  `since`. The derived sections use the same instant: `upcoming_events` are signal's calendar rows
  (`scheduled`, or `occurred` with an expected day and released after the instant, since signal turns a
  scheduled row into an occurred one in place) with an expected day from that day on whose `calendar_fetched_at` (else `created_at`) is at or
  before it, a row superseded by the other calendar source counting until the winner was known;
  `insider_transactions` are signal's `insider_filings` of the ticker filed in the year before it (a
  filing day, like a fact's day, is known from its end). One company at one instant reads within 50 ms
  (test `a_point_in_time_read_stays_within_fifty_milliseconds`, 12 keys x 40 versions x 20 companies).
* **Limitations.** Signal deletes calendar rows a newer snapshot drops and replaces a Danish insider
  notification by its amendment, so a derived read at an old instant cannot see those rows as they were.
  `insider_filings` has no exchange, so the same ticker on two exchanges shares its transactions.

### Static profile runs

A released annual report older than `REPLAY_MAX_AGE` when consumed queues no run (nightly `nordic-reports`
and backfills send old releases again); it does not use up the fiscal year's once-only trigger, so the
year's next annual report still queues its run. A release up to `REPLAY_MAX_AGE` old still queues one.
The skip is logged (`annual report too old for a profile refresh`). Same limit for the section refreshes
after a board or management announcement (`analyst_profile_event_triggers_total{result="too_old"}`).

A company's **static profile** (`identity`, `classification`, `business`, `competitors`,
`dependencies`, `watched_kpis`) is built before its first kernel is prepared, by a Kubernetes Job
running Claude Code in the preparation image with `PROFILE_MODE=static`. Everything below always runs
when `PREP_IMAGE` is set (and with it the profile upload URL); without it nothing here starts a Job and
the analyst logs once at startup that profiles are off. The retired `PROFILE_ENABLED` is ignored, with
one warning at startup.

* **The queue** is `profile_runs`: a trigger inserts a run as `queued`, the scheduler claims the oldest
  (`running`), the Job ends it. Statuses: `queued`, `running`, `succeeded`, `failed`, `timed_out`,
  `cancelled` (never launched, or stopped because its company was unregistered). The database allows one queued or running **static** run per company,
  and an `annual_report` run once per `(company, fiscal year)` (`trigger_key`).
* **Triggers** (`profile/triggers.rs`), all of which only queue:
  * a registration on `company.tickers` (group `analyst-profiles`; uppercase ticker, `XNAS` without a
    MIC) of a company with no successful static run, or one older than `PROFILE_STATIC_MAX_AGE`:
    trigger `registered`. A fresh profile queues nothing. An **unregistration** stops the company's
    profile runs (NEX-343): one statement cancels its `queued` and `running` runs of every kind
    (`static`, `dynamic`, `section`) with detail `company_unregistered`, **then** the analyst deletes
    each running run's Job with background propagation, so its pod goes too (a Job already gone counts
    as deleted). Cancelling first means an upload racing with the unregistration finds the run no
    longer running and gets 409 with nothing stored. A run still being claimed (no Job yet) is only
    cancelled: the scheduler re-reads the run before it creates the Job, and if the cancel lands while
    the Job is being created, it cannot record the Job on the run and deletes the Job at once. One INFO
    line per stopped run (`run_id`, `ticker`, `exchange_mic`, `job_name`,
    `reason=company_unregistered`). The Job stops within seconds of the message on `company.tickers`;
    if its delete fails, or the analyst was down, the watcher's next pass or startup deletes it (below).
    A run whose company signal no longer has is also cancelled when its turn comes. History is kept;
  * the **backfill** at startup: every registered company without a successful static run, trigger
    `backfill`, so the first deploy profiles everyone, `PROFILE_MAX_CONCURRENT` at a time. A second
    start queues nothing new;
  * a released **annual report** (the release consumer, after the decision was made, so it never
    delays it): trigger `annual_report`, once per fiscal year (the year of the report's fiscal period,
    else the year before its publication, so language copies that disagree on carrying the period
    still agree), however many language copies arrive. A report that arrives while a static run is
    queued or running is not queued separately (one active static run per company): a run launched
    before signal stored the report does not have it in `PROFILE_INPUT.reports`, and it reaches the
    profile with the next refresh, a manual request or a re-registration;
  * the **admin API** on `127.0.0.1:ADMIN_PORT` (reached with `kubectl exec` or a port-forward, never
    over the network): `POST /profiles/<ticker>/<mic>/static` queues a `manual` run whatever the age
    of the profile: 202 `{"status": "queued", "run_id"}`, 200 `already_active`, 404 for a company
    that is not registered, 403 outside `ANALYST_TICKERS`. `POST /profiles/<ticker>/<mic>/dynamic`
    queues a `dynamic` run the same way (the Job gets `PROFILE_MODE=dynamic`, which needs a prep image that
    supports it), **only while `PROFILE_DYNAMIC_ENABLED` is on**: otherwise it answers 409 `dynamic profiles
    are disabled (PROFILE_DYNAMIC_ENABLED)` (before the company is looked up) and the CLI shows that line, so
    one setting turns the scheduled, the event-driven and the manual refreshes on together. Two requests at
    once give one run: the database allows one queued or running dynamic run per company, and the loser of
    the race answers 200 `already_active` with the winner's run id. `GET /profiles/<ticker>/<mic>?as_of=` returns the profile as known now or then
    (`Profiles::profile`) and `GET /profile-runs/<id>` a run's status; the `nexus analyst profile` commands
    use all four (NEX-321).
  `ANALYST_TICKERS` restricts every trigger like it restricts the preparations.
* **The scheduler** (`profile/scheduler.rs`) starts a pass when a run is queued (so a Job starts
  within seconds of the registration event; the only latency is the Job's own start) and every
  `PROFILE_TICK`. A pass claims the oldest queued run while fewer than `PROFILE_MAX_CONCURRENT` are
  running, reads the company and its newest annual and interim releases from signal and the current
  profile from the store, builds `PROFILE_INPUT` and creates the Job. The profile slots are separate
  from the preparation slots: a profile never delays a kernel preparation (test
  `profile_runs_never_take_a_preparation_slot`). A company signal has not stored yet (the
  registration is consumed by both) is waited for up to 5 minutes, then the run is cancelled. A Job
  that cannot be created fails the run; nothing retries it (a new registration, the next start's
  backfill or a manual request does).
* **The Job** (`profile/job.rs`) is the preparation Job's spec (one shared builder, the same
  sandbox, secret and `analyst-prep` NetworkPolicy) with the labels `analyst-prep/kind=profile` and
  `analyst-prep/profile-run-id`, and without the preparation's run id label, so the preparation
  watcher never sees it. Its name is `analyst-profile-<run id>-<random>`. Its environment:
  `PROFILE_MODE`, `PROFILE_INPUT`, `PROFILE_MODEL`, `PROFILE_MAX_BUDGET_USD`, `PROFILE_MAX_TURNS`,
  and `PREP_UPLOAD_URL` (the `/profiles` URL) and `PREP_UPLOAD_TOKEN` as for a preparation.
  `PROFILE_INPUT`: `mode`, `company` (`ticker`, `exchange_mic`, `name`, `isin`, `mfn_slug`,
  `currency`, `news_url`), `languages`, `reports` (the newest annual and the newest interim release,
  every language copy of its day, `kind`, `news_id`, `lang`, `title`, `published_at`, `url`),
  `current_profile` (`{section: {key: {value, source_name, source_url, as_of}}}` or `null`) and
  `started_at`. The entrypoint downloads the report texts from MFN (a company without a slug is
  profiled from the web alone), runs Claude Code with the agent `infra/agents/profiler.md` and the
  prompt `verdict/prep/PROFILE.md`, and uploads `facts.json`; a 422 gets one more run of the agent
  with the problems fed back, a second 422 fails the Job (`verdict/prep/README.md`).
* **The watcher** (`profile/watch.rs`) shares the preparation watcher's watch-and-re-list loop and
  closes a running run whose Job failed (`failed`), ran past its deadline (`timed_out`), completed
  without an accepted upload (`failed`, `no_upload`) or is gone (`job_missing`, `launch_lost` when it
  never got a Job). A run whose upload was accepted is already `succeeded`. A `cancelled` run is never
  turned into `failed` when its Job ends; instead every pass (the re-list and the startup
  reconciliation) deletes any Job still there for a `cancelled` run, matched by its
  `analyst-prep/profile-run-id` label, with a warning per Job.
* **Metrics**: `analyst_profile_runs_total{kind,trigger,outcome}` (`succeeded`, `failed`,
  `rate_limited` (an abort with `failure_reason: "rate_limited"`), `timed_out`, `cancelled` (queued and running runs alike), `launch_failed`, `no_upload`, `job_missing`),
  `analyst_profile_run_seconds{kind}` (launch to end), `analyst_profile_queue_depth`,
  `analyst_profile_jobs_started_total`, and the upload counter above. Logs carry `ticker`,
  `exchange_mic` and `run_id`.

### Data requests

A profile Job researches a company on the web, and some useful information sits behind sources it cannot
reach: a forum that needs an account, a login-only data provider, a register without a public API. The Job
may **ask for access**, saying why the information matters. It never talks to Linear (it reads arbitrary web
pages, and a page could otherwise make it file issues, so it holds no Linear key and `assemble_job` passes
it none; tests check the Job spec of a preparation and of a profile Job). It lists the requests in its upload,
and the analyst service, which alone holds `LINEAR_API_KEY`, files them.

* **Format** (`data_requests` in a `POST /profiles` upload, next to `facts`, also in an abort):
  `[{source, url?, access_needed, fields, why, example, without_it}]`: `source` a name and its domain
  (`Reddit r/aktier (reddit.com)`), `access_needed` an account, an API key, a subscription or other, `fields`
  the profile keys it would fill (`section/key`), `why` **why the information helps predict the share's
  reaction to reports**, `example` a concrete case of what it would have found, `without_it` what the profile
  does now. A request without a `why` or `fields` (or a source domain, or not an object) is **dropped and
  logged**; the upload is never rejected for it. At most 10 are read from an upload, the texts are clipped and
  angle brackets in them neutralised (the text ends up in a Linear issue). The answer to the upload carries
  `data_requests: {recorded, dropped}`. A rejected (422) upload stores none, since the Job sends it again.
* **Storage** (`profile_data_requests`): every request with its run, company, source domain, Linear issue id and
  status: `pending` (not yet filed: waiting for the daily cap, or a retry), `filed` (it created the issue),
  `commented` (it was added to the open issue), `skipped_recent` (the company already asked for this issue in
  the last 30 days) or `suppressed` (the domain was declined in the last 90 days). `profile_data_request_issues`
  keeps the issues filed (state `open`, `completed`, `canceled`, `gone`).
* **Filing** (`profile/requests/filing.rs`): a worker, woken when a request is stored and every 30 s, files each
  pending request:
  * **one open issue per source domain** (the host without `www.`, cut to its last two labels, three under
    `co.xx`): a request for a domain with an open issue adds a comment (the company, its fields, why, the
    example, the run); otherwise a new issue is created in `PROFILE_REQUEST_TEAM`: title `Data request:
    <source>`, assigned to `PROFILE_REQUEST_ASSIGNEE`, label `data-request` (created if missing; if Linear
    refuses, the issue is filed without it, a warning is logged and the next issue looks again, so a label created
    later is picked up without a restart), state **Backlog**, and **no `session:`
    label**, so conductor never dispatches it. Its body: the source, the access needed, the company and
    fields asking, the why, the example, what is done without it and the profile runs that asked;
  * at most `PROFILE_REQUEST_MAX_NEW_PER_DAY` new issues in any 24 hours; the others stay pending, with their
    next attempt set to when a slot frees (the oldest issue of the window leaves it), so a waiting request is
    not due, is not looked at again and does not crowd the 50-request batch of a pass until then. A comment is
    not a new issue, so the cap does not stop one, and a request for an open issue is handled at once whatever
    waits behind the cap;
  * at most one comment per issue and company in 30 days (a repeat is stored as `skipped_recent`);
  * the issue's state is read from Linear when a new request for its domain arrives. Canceled (declined)
    suppresses the domain for 90 days from Linear's `canceledAt` (the request is still stored, as
    `suppressed`); done or deleted lets the next request file a new issue;
  * a Linear error (HTTP, GraphQL, a missing team or assignee) leaves the request pending and tries again after
    60 s, doubling to an hour, and stops the pass so an outage is not hammered. It never touches the profile
    run, which ended with its upload. An issue is filed within a minute of the upload.
* **Secret**: `LINEAR_API_KEY` is read from Vault `nexus/analyst` into the analyst's environment; see the chart
  README for the `vault kv patch`. It goes in the analyst's `LINEAR_API_KEY`, never in a Job's
  environment, and its `Debug` form is redacted. The Linear calls are written from Linear's schema and tested
  against a fake; the first real filing needs a look (the chart README lists what to check).
* **Metrics**: `analyst_profile_data_requests_total{outcome}` (`received`, `dropped`, `filed`, `commented`,
  `skipped_recent`, `suppressed`, `deferred_daily_cap`, `error`).
### Dynamic profile refreshes

The dynamic part of a profile (`board`, `management`, `shareholders`, `guidance`,
`announcements_summary`, `short_positions`) is refreshed by a Job every `PROFILE_DYNAMIC_INTERVAL`, and
`board` and `management` also when an announcement says they changed. Upcoming events and insider
transactions are not stored; they are read live from signal. Everything here needs `PREP_IMAGE` and
`PROFILE_DYNAMIC_ENABLED`.

* **Phases** (`profile/phase.rs`, table `profile_phases`). A company's runs are at `phase + k * interval`:
  a day in the interval and a minute of the local day inside `PROFILE_DAILY_WINDOW`. The phase is chosen
  **once** and stored, so adding a company never moves another. It starts at the day of a hash of
  `ticker:mic` and takes the first day from there that has the fewest companies, so with `N` companies and
  `D` days no day has more than `ceil(N / D)` runs (a hash alone would not keep 40 companies within 3 per
  day over 21). The minute is the middle of the widest gap between the day's other companies and the
  window's edges, so a day's runs are spread over the window. A stored phase that no longer fits the
  interval or window (they were changed) is chosen again; the others stay. Slots are counted from a fixed
  Monday (2026-01-05) in Europe/Stockholm time, so a slot is at the same local time all year.
* **The planner** (`profile/dynamic.rs`) looks at the schedule every minute and only queues, as `dynamic`
  runs with trigger `schedule`; the profile scheduler starts them, so a slot that finds the
  `PROFILE_MAX_CONCURRENT` slots busy waits for a free one and never starts above the limit (a static run, a
  new company, goes first). For each company with a successful static profile:
  * **first run**: at the company's next slot if that is within 3 days of the static profile, otherwise 30
    minutes after it (the window does not apply to the first run). A first run that is already overdue by
    more than an hour (the feature was just turned on for companies with old static profiles, or the analyst
    was down) is a missed slot, below, so turning it on queues no company at once;
  * **a due slot**: the newest slot after the company's last scheduled run (and its static profile). Within
    an hour of it, the run is queued at once, so a scheduled refresh starts within the hour of its slot
    (when a slot is free);
  * **a missed slot** (the analyst was down, so the slot is older than an hour): run once, however many
    slots were missed. The missed companies are queued in schedule order with `run_after` times spread over
    `PROFILE_CATCHUP_SPREAD` **of window time**: hours outside `PROFILE_DAILY_WINDOW` do not count, so a
    pod that comes back at 19:30 with a 08:00-18:00 window spreads its runs over the next morning, and what
    does not fit in a day's window carries over to the next. The times are stored with the runs
    (`profile_runs.run_after`; a queued run is claimed only once it is due), so a restart neither forgets nor
    repeats the catch-up;
  * **a failed scheduled run** (Job failed, timed out, upload rejected twice) is tried once more an hour
    after it ended (the retry has `trigger_key` `retry`); after that the company waits for its next slot.
    `AnalystProfileStale` fires when twice the interval has passed without a success.
  The profile scheduler claims a static run first, then a `section` run, then a dynamic one (within a kind the
  one due longest ago), so an announcement's refresh is not held up by a backlog of scheduled ones. It still
  waits for a free slot: with every `PROFILE_MAX_CONCURRENT` slot busy with a running Job, an event refresh
  starts when one ends (a Job runs up to `PROFILE_DYNAMIC_TIMEOUT`).
* **Manual runs** (`nexus analyst profile refresh --dynamic`, `POST .../dynamic`) are their own runs. They
  start **before** a backlog: the profile scheduler claims a static run first, then a run someone asked for
  (`manual`) or an announcement caused (`event`), oldest first, then the other section runs, then the
  scheduled dynamic ones, so a person who asks for a refresh gets it within minutes of a free slot, also
  right after a restart with a catch-up queued. A manual run does not move the company's phase and does not
  count as a scheduled run: while one is queued or running the planner leaves the company alone, a slot that
  fell due meanwhile is queued after the run ends, and a successful manual run never cancels the next
  scheduled one. **`last_dynamic`** (the profile route, `nexus analyst profile show`, the insight tools) is
  when the last successful `dynamic` **or `section`** run finished, because a section run also refreshes
  dynamic sections; the gauge `analyst_profile_last_success_timestamp` keeps the kinds apart, and
  `AnalystProfileStale` counts only full (`dynamic`) refreshes.
* **Event-driven refresh** (`profile/events.rs`, group `analyst-profile-events` on `special.events`, from
  the latest offset; the release path's group is untouched): a `company_announcement` whose title or text
  reads like a change of the **board** or the **management** queues a `section` run (trigger `event`) for
  that section, when the company is registered (and inside `ANALYST_TICKERS`). It starts within seconds of
  the event. At most one run per company, section and (UTC) day; the language twins of an announcement
  queue one. The patterns are in code, per language (sv, da, fi, en): a **role** (CEO, CFO, verkställande
  direktör, VD, ekonomichef, bestyrelsesmedlem, toimitusjohtaja, hallituksen jäsen, chair, "to the board",
  ...) and a **change** (appoints, resigns, steps down, utser, avgår, udnævner, fratræder, nimittää, eroaa,
  a *new* role holder ...) within 8 words of each other, with no auditor in between. The board's roles are
  the ways a person is on it, because "the board appoints" says nothing about the board changing. The
  matching is deliberately simple: a false match costs one capped run, a miss is caught by the next
  scheduled refresh.
* **The Job** is the static Job's (same image, agent `profiler`, sandbox and upload) with
  `PROFILE_MODE=dynamic`, or `section` with `PROFILE_SECTION`, the model, budget, turns and deadline of the
  `PROFILE_DYNAMIC_*` settings, and the prompt `verdict/prep/PROFILE_DYNAMIC.md`. `PROFILE_INPUT` has the
  company, the `current_profile` (every fact with its source and date) and the company's `announcements`
  since the profile was last refreshed (`since`: the start of the last successful dynamic run, or of a
  section run of the same section; without one, 90 days; never more than 120 days or 150 announcements). The
  entrypoint downloads their texts from MFN (cut at 40000 characters). The Job uploads facts for the
  dynamic sections only (a section run: its section only), each with `as_of`, `source_name` and
  `source_url`: **unchanged facts are sent again with their original `as_of`, so no new version is stored**
  (the store skips a fact whose value equals the current one); a changed fact supersedes the old.
* **Metrics**: `analyst_profile_next_run_timestamp{ticker,exchange_mic}` (the time of the company's queued
  dynamic run, else its next slot; a company without a static profile has none), `analyst_profile_last_success_timestamp{ticker,exchange_mic,kind}`
  (`static`, `dynamic`, `section`), `analyst_profile_dynamic_interval_seconds`,
  `analyst_profile_event_triggers_total{result}` (`queued`, `capped`, `already_active`,
  `not_registered`), and the run metrics above. A company no longer registered gets its gauges set to 0.
  Alert `AnalystProfileStale`: a company's last successful dynamic refresh (or, with none, its static
  profile) is older than twice the interval.

### Enabling profiles

Static profile runs have no switch: they are on wherever the analyst can start Jobs, that is with
`PREP_IMAGE` set. The preparation image must support `PROFILE_MODE=static` (`verdict/prep/profile.sh`,
`analyst-prep-v0.2.0` and later); the chart pins such a release. Without `PREP_IMAGE` the launcher is a
`NoopLauncher`: no consumer, no backfill, no profile routes on the admin listener, no Job. The upload
route `POST /profiles` is always served.

Dynamic refreshes keep their own switch, `PROFILE_DYNAMIC_ENABLED`: the preparation image must know
`PROFILE_MODE=dynamic` and `section` (`analyst-prep-v0.3.0` and later) before the analyst starts such a
Job. Set it in the chart (and, if wanted, the `PROFILE_DYNAMIC_*` settings, the interval and the
window). Until then no planner runs and no announcement is read.

On the first start with `PREP_IMAGE` set the backfill queues every registered company without a
successful static run, once; `ANALYST_TICKERS` limits it for a trial, and `PROFILE_MAX_CONCURRENT` (1)
paces it, one Job at a time. The cost of a run is bounded by `PROFILE_STATIC_BUDGET_USD` per Claude Code
run (two runs at most).

### The profile in `PREP_INPUT`

Every preparation starts from the company's profile (`profile/input.rs`, NEX-322). The launcher
(`KubeLauncher::input_for`) reads `Profiles::profile(ticker, mic, Some(request.started_at))` and puts it in
`PREP_INPUT.profile`: per section and key the version known at that instant with its `value`, `source_name`,
`source_url` and `as_of`, and the `derived` sections as signal knew them then. `started_at` is the start of a
live preparation and the **cutoff** of a test run, so a test run never sees a fact that became known after the
report it replays (test `a_test_run_gets_the_profile_as_of_its_cutoff_not_as_of_now`). The field is absent for
a company with no stored fact yet (logged at info, the preparation goes ahead) and when the read fails or
takes over `PROFILE_READ_TIMEOUT` (5 s; logged at warn). Because the input is one environment variable and
`execve` caps a string at 128 KiB, `fit` keeps the JSON under `MAX_PREP_INPUT_BYTES` (120,000): when it is
larger it drops `announcements_summary` first, then `derived.insider_transactions`, then the whole profile,
and logs what it dropped (warn); reports and notes are never touched. Reading it adds a few milliseconds (a
test holds the median under 200 ms). The prompt tells the agent to start from `watched_kpis` and the guidance
context, to verify rather than trust, to cite the fact's own source for an expectation that comes from it,
and to list what it used in `kernel.json` as `profile_facts_used: [{section, key}]` (stored with the rest of
`kernel.json`, not checked: the acceptance rules are unchanged).

## Test runs

A **test run** emulates a registered company's **latest released** quarterly or annual report as if it
were about to be released, without waiting for the next one: the kernel is prepared at "release minus
`PREP_LEAD`" from information that predates that instant, then run on the report's real text, and the
trade is simulated from historical minute bars. The results emulate the past, so they are **never live
data**: they live in their own tables, appear in no live query, dashboard or Kafka topic, and are never
produced to `analyst.decisions` or `analyst.trades` (`src/testrun/`).

**Starting and reading a run** (admin API, `127.0.0.1:ADMIN_PORT`; prep pods reach the API port but never
this one, and the chart exposes it nowhere; reach it with `kubectl exec` or a port-forward):

| Request | Answer |
|---|---|
| `POST /tests {"ticker", "exchange_mic"}` | `201 {"test_id"}`; `422` (`reason`) for an unregistered company, one with no MFN slug or no released report; `409 {"test_id"}` of an active run when `TEST_MAX_CONCURRENT` are active. |
| `GET /tests/<id>` | The status, its `model_version` (with `agent_version` and `input_version`; "Model versions"), the report (`news_id`, `lang`, `kind`, `fiscal_period`, `published_at`), the `cutoff`, `web_allowed`, `web_urls`, `lookahead_flags`, the `times` of every step, and the `decision` (metrics, drivers, reason, kernel time) and `trade` (prices, result, observations) once there are any, the report's `title` (NULL for a run queued before it was stored) and a `kernel` block (`decision_rule`, the declared `metrics` with role, why and expected, `rejection_reason` and the acceptance `failures`) for the CLI. |
| `GET /tests?limit=&model_version=` | The latest runs (20, at most 100), each with its `model_version`, its `decision` and `pnl_pct` once there are any, without the rest of the result; only the runs of one model version (as `model_version` reads, e.g. `unknown`) when given. |

**The report** is the company's latest `occurred` quarterly or annual report in signal's `special_events`
(MFN, not a correction, not superseded); its `news_id`, publish instant, kind and fiscal period are stored.
The **cutoff** is `published_at - PREP_LEAD`.

**Only information before the cutoff.** `PREP_INPUT` is built as of the cutoff: `previous_reports` are the 8
latest report releases published before it (so never the target), `notes` only those received before it
(for the period, or without one since the previous report), `prep_started_at` is the cutoff. The Job runs
in **test mode** (`PREP_TEST_CUTOFF`): the prompt's test section tells the agent the cutoff is today and the
report is due at its publish time, and forbids anything later and the `already_released` abort (an abort in
a test run just fails it); the previous reports are paged back far enough in the company's feed; the
foreign fixture is a report published before the cutoff. The kernel goes through the normal acceptance with
the **cutoff as the look-ahead limit**. The agent keeps web access (the owner's decision), so the run is
marked `web_allowed`: every `WebSearch` and `WebFetch` call is read from the transcript into `web_urls` (the
URL or query and the result URLs), and a call whose URL, query or result mentions a date after the cutoff
(`YYYY-MM-DD` or `YYYY/MM/DD`) is also in `lookahead_flags`. The flag says where to look; it cannot see an
undated page. Claude is never given the target's text: the analyst fetches it from MFN only after the
kernel is accepted, by paging the company's feed (`<MFN_BASE_URL>/all/a/<slug>.json?limit=100`, following
`next_url` on the same origin, at most 40 pages) until the release with the stored `news_id` is found or a
page's oldest item is more than an hour older than the report; the text is the title, a blank line and
`content.text`, as the release path sees it. The kernel is loaded before MFN is asked, so a kernel that cannot
load (or whose load panics) fails the run without a request.

**Running the kernel.** The accepted test kernel is loaded from its stored bytes into the same
`KernelRuntime` and run on the text with `run_blocking`, like a live release: metrics, drivers, decision,
reason and kernel time go to `test_decisions`. A test kernel is stored `spent` (never `accepted`), is never in
the `KernelRegistry`, and is never matched by the release path.

**The trade** (`testrun/sim.rs`) uses the live session rules (`plan_entry`, `exit_target`,
`observation_slots`, the exchange calendar, `HOLD`, `OBS_HORIZONS`, `CLOSE_BUFFER`) with the decision taken at
the release instant, and one `GET /bars` request (saxo-stream) for the range: entry is the **high** (ask
high for `bid_ask` bars) of the entry minute, the exit and every observation the **low** (bid low) of their
minute, `pnl_pct` in `NUMERIC(14,4)` per share without fees, for every decision including `no_buy` and
`abstain`. A minute without a bar takes the next bar at most 5 minutes later, else `no_bar`; no minute bars
that far back is `no_history`; an unreadable answer (3 tries) is `bars_error`, its detail naming the cause (`no bars: Saxo chart API 404 Not Found`, from saxo-stream's `cause`, NEX-336); an unknown calendar is
`calendar_unknown`. A `kernel_error` decision has no trade.

**Storage.** `test_runs` (status `queued`, `preparing`, `rejected`, `failed`, `deciding`, `simulating`,
`done`, with `created_at`, `preparing_at`, `deciding_at`, `simulating_at`, `finished_at`), `test_decisions`,
`test_trades`, `test_observations`. The run's preparation run and kernel are rows of `prep_runs` and
`kernels` with `test_run_id` set and no `target_id` (exactly one of the two). Live code never sees them: the
scheduler, the registry preload, `Store::run` and the upload lookup by token go through `report_targets` or
filter `test_run_id IS NULL`, and `insight` and the "Analyst prep" dashboard join `report_targets`. Test
kernels follow the 30-day code retention. The tick (`TestRuns::run`) starts queued runs, runs deciding ones
and simulates the rest, so a restart resumes where a run was; a run's Job ending without an upload is
reported by the Job watcher like any other and fails the run.

Metrics: `analyst_test_runs_total{outcome}` (`done`, `rejected`, `failed`, `rate_limited` for a
preparation that hit the Claude usage limit) and `analyst_test_run_seconds`.
Every step runs in its own root span with `nexus.test_run_id`, never linked to a live release's trace; a
test upload is not counted in the live `analyst_kernel_*` metrics.

## Order announcements

`analyst::orders::parse_order` reads a company announcement (title, text, language tag and
the listing country's currency) and says whether it is an order, of what kind, and its size:
one number with one unit, a currency or `MW` (NEX-364, "Capacity" below). It is plain code, no AI: the same function reads past announcements when a company's
limits are prepared and live ones when deciding, so the two cannot differ. It is pure (no
I/O, no clock, no database) and amounts are `rust_decimal::Decimal`, never floats. Of a
`company_announcement` on `special.events`, the title is `description` and the body `text`;
both are read, because the value is often only in the title. At most 2 KiB of the title and
64 KiB of the text are read.

A wrong value is worse than no value (a value read a thousand times too large causes a false
buy), so anything unclear gives `value: None` with a `reason`.

```rust
use analyst::orders::{parse_order, Currency, OrderInput, Parsed};

let parsed = parse_order(&OrderInput { title, text, lang: Some("sv"), home_currency: Currency::SEK });
// Parsed::NotAnOrder, or Parsed::Order(Order { kind, value: Option<Quantity>, evidence, reason })
// Quantity { amount: Decimal, unit: Unit::Currency(SEK) | Unit::Mw }
```

| Kind | Meaning |
|---|---|
| `firm` | A signed or received order or contract with committed value; also an exercised option or option year. |
| `framework` | A framework agreement or a maximum ("up to", "potential value", a standing offer). Customers need not buy the full amount. |
| `option` | Only options or extensions that are not yet exercised ("expected contract extension"). |
| `intent` | Letter of intent, selected or preferred supplier, negotiations, an award still in its standstill or appeal period, an authorisation to start a procurement. |
| `negative` | A cancelled, reduced or postponed order (the value is the cancelled amount). |

`reason` is one of `no_amount`, `ambiguous_value`, `unclear_number`, `unknown_currency`,
`option_included`, `invalid_amount`, `languages_disagree`. `evidence` is the sentence the value
came from. `Parsed` serialises to JSON with `"result": "not_an_order" | "order"` and the amount
as a decimal string.

### Rules

Code: `src/orders/` (`money.rs` numbers and currencies, `text.rs` sentences and words,
`parse.rs` the rules, `sv.rs`, `da.rs`, `fi.rs`, `en.rs` the word lists, in the stem style of
`profile/events.rs`, plus `~stem` for a part of a compound such as `ordervärdet`). Nothing in
it names a company.

* **Numbers.** `1,8` and `1.8` are decimals; `1 800 000` (also with non-breaking or thin
  spaces), `1.800.000` and `1,800,000` are thousands; `1.800,5` and `1 351,4` mix the two. A
  separator followed by exactly three digits is a thousands separator only if the rest of the
  number agrees: a lone `1,800` or `1.950` is unclear, and gives `unclear_number` unless the
  same amount is also written clearly (`1,95 mia. kr.` in the title and `1.950 mio. kr.` in the
  text). Scales: `MSEK`, `SEKm`, `mkr`, `mdkr`, `miljoner kronor`, `mio. kr.`, `mia.`,
  `milliarder`, `milj. euroa`, `miljoonaa`, `Me`, `MEUR`, `MUSD`, `TSEK`, `million`, `billion`,
  `bn`, `miljard`, and "one/en/yksi ... billion". Zero, negative (`-3,2 MSEK`) and overflowing
  amounts are `invalid_amount`; nothing panics (a property test feeds arbitrary strings).
* **Currencies.** ISO codes, `€`, `£`, `euro`/`euroa`/`euron`. `kr`, `kronor`, `kroner` mean the
  caller's `home_currency` if it is a krona (SEK, DKK, NOK, ISK), else `unknown_currency`;
  `svenska kronor`/`danske kroner` name theirs. `$` and `dollars`/`dollaria` are USD only when
  the text also writes `USD` (or `US dollar`); otherwise `unknown_currency`.
* **Ranges and qualifiers.** `20 till 40 MSEK`, `EUR 50-80 million`, `between 50 and 80`: the
  lower end. `more than`/`över`/`over`/`yli`/`drygt` X: X. `up to`/`upp till`/`op til`/`enintään`
  X: X, and the order is a `framework`.
* **Which amount.** Every amount gets a role from the nearest telling word before it (within
  the sentence): the order (`order`, `kontrakt`, `ordre`, `tilaus`, `sopimus`, `uppdrag`, ...),
  the company's own share of a joint contract (`andel`, `osuus`), a framework, an option,
  revenue, backlog or order intake, earlier or original orders, profit/prices/costs/budgets, or a
  yearly rate (`årsvolym`, `per year`). Words right after it count too (`10,4 M€ sisältäen ...
  option`, `4,4 M€:n suuruisen option`). Equal amounts, the same amount in two currencies
  (`8 MEUR (89.1 MSEK)`, `USD 10 million, approximately SEK 105 million`) and a title amount
  within 5% of a text amount (`10 MSEK` / `10,4 MSEK`) are one candidate; a candidate any of whose
  mentions is an option, includes options, is revenue, backlog, a financial figure or a yearly
  rate is dropped. The candidates left are the order's (and, in the title, amounts with no
  telling word); amounts in sentences about value or in the lead count only if there are no
  others. An own share beats the project total; a committed amount beats an "up to" one in a
  firm order. One candidate is the value, in the caller's currency when it is given in two;
  two or more are `ambiguous_value`. So a firm part plus an option part returns the firm part,
  and a total that only includes options gives `option_included`.
* **Not orders.** Titles about reports (interim, quarterly, annual, Q1-Q4, business reviews),
  order intake or backlog figures, buybacks, share issues, loans and financing, acquisitions
  and divestments, court cases, judgements and arbitration, incentive programmes and
  meetings; releases where the company is the buyer (it exercises a charter option itself,
  "security of supply"); partnerships and licences without an order word; and anything with
  no order word in the title or the first three sentences of at least 8 words.
* **Added to the order intake** (NEX-396), the one exception to the intake rule. "Adds 860 MW to
  Q4 order intake" is how some companies announce new firm orders for undisclosed projects. It is
  a `firm` order when both halves are there: the title has an "add" verb, an amount, "to", a
  period and an order intake phrase (`adds`/`added ... to Q4 order intake`, `tilføjer`/`føjer ...
  til ordreindgangen i 4. kvartal`, `lägger till ... till orderingången i fjärde kvartalet`,
  `lisää ... Q4:n tilauskertymään`; lexicon field `intake_add`), and one of the first three body
  sentences of at least 8 words says that an order or orders for the **same** amount and unit
  were received. The value is that amount, `MW` or money, and the evidence is the body sentence.
  With another amount, no such sentence, an amount that is a ceiling, an option, an earlier order
  or service, no period, or a backlog instead of an intake, it stays not an order; so does a title
  that is also about a report or a backlog outside that phrase. A reported total (`Q4 order
  intake was 5.2 GW`, `order intake rose 12%`) never matches. Cancellations are checked first,
  and an intent word or a standstill still makes the order `intent`.
* **Kind**, in this order: cancelled/reduced/postponed next to an order word in the title or
  first sentence is `negative`; an intent word in the title or lead, or a standstill or appeal
  period anywhere, is `intent`, unless the title or lead names the final contract; an expected
  extension or option not yet exercised is `option`; a received order (`order`, `ordre`,
  `tilaus`, `beställning`, `avrop`, `call-off`) in the title is `firm`; a framework word in the
  title is `framework`; a received order in the first sentence is `firm`; a framework word in the
  lead is `framework`; anything else is `firm`. An exercised option (`exercised`, `utnyttjat`,
  `lösts ut`, `udnyttet`, `lunastettu`, "continues") makes its option amounts the order's.
* **Conditional agreements.** `conditional`, `betinget`, `villkorad`, `ehdollinen` (and their
  forms) in the **title** make the order `intent`; in the lead they do not, because a firm
  order's lead often says that a conditional order "has now become firm and unconditional".
* **Language.** The tag is only a hint: the language is detected from stop words, because
  tags are sometimes wrong (an English release tagged `fi`). Its word lists are read together
  with the English ones. With no stop words at all, the tagged language is used, or, with no
  tag, each language alone; if they disagree, the order has no value (`languages_disagree`).

### Capacity

Some companies never state an order's value but always its capacity: a wind turbine maker
announces "a 1,089 MW order". An order has **one** size: the value when the release states an
amount of money (read, or unclear), else the capacity it states, as a number in `MW`
(`src/orders/capacity.rs` finds the figures, `parse.rs` chooses one). Never both: a release
with "300 MW" and "EUR 200 million" has the value EUR 200 million. Nothing downstream treats
`MW` differently from a currency; only the setup agent gives the unit a meaning when it chooses
a company's limits ("Order limits"). As for values, a wrong capacity is worse than none, so
anything unclear gives no value, with reason `no_amount`, `ambiguous_value` or `service`.

* **Units.** `MW`, `GW` (x 1000), `megawatt(s)`, `gigawatt(s)` and their Nordic forms
  (`megawattia`), also joined to a word by a hyphen (`1 GW-ordre`). Numbers follow the
  language: `1,089 MW` and `1.38 GW` in English, `1.089 MW` and `1,38 GW` in Danish, Swedish and
  Finnish; anything else is unclear. Never read: `MWh`, `GWh`, `MWp`, `MWac`, `MWe`, or more
  than 100 GW.
* **Not the order's capacity.** A turbine model or rating (`V163-4.5 MW`, `4.5 MW turbines`,
  `15 MW platform`, `2 MW and 4 MW platform turbines`, `216 stk. 2,0 MW-møller`); a running
  total (`passes 1 GW of orders`); a bound (`above 1 GW`); order intake, backlog, an installed
  base, a fleet, unannounced orders or a disclosure threshold near the figure; and figures in
  the same roles that exclude a value (revenue, option, earlier orders).
* **Service.** A service agreement or its extension covers turbines already sold: a capacity
  next to `service`/`huolto` words, or any service figure in the title, gives no capacity with
  reason `service`. An order "with a service agreement" keeps its capacity.
* **Which figure.** The distinct capacities in the title (`1 GW` and `1,000 MW` are one); one
  is the capacity, more is `ambiguous_value`. With none in the title, the same rule on the
  lead. A cancellation's capacity is read from its title only. When the languages read
  differently, there is no value (`languages_disagree`), as for money.

**Latency.** Under 5 ms on a 20 KB release in a release build
(`cargo test --release -p analyst --test orders a_20_kb -- --nocapture`): 0.4 ms (worst of 20 runs;
1.5 ms while other builds ran on the machine); 2.5 ms in a debug build, where the test allows 250 ms.
Reading capacities did not make it measurably slower: 0.33 to 0.39 ms before NEX-364 and 0.33 to
0.40 ms after, three runs each on the same machine.

### Accuracy

`tests/orders/` holds 116 real announcements from 44 companies, taken from MFN's public feed
(`mfn.se/all/a/<slug>.json`), each trimmed of its attachment list (one is from an Inderes
newsroom, with the text exactly as `nordic-live` publishes it), with the hand-checked result
beside it (`<company>-<id>.release.json`, `<company>-<id>.expected.json`: kind, the accepted
values, each a number and a unit, a currency or `MW`, whether the release states the order's
value, holdout). By the
language of the text: 26 Swedish, 26 Danish, 21 Finnish and 43 English (three are tagged with
the wrong language on MFN); 24 are not orders; kinds: 60 firm, 9 framework, 13 intent, 9
negative, 1 option. A
"stated value" is one order value in a certain currency (31 firm orders); two separate orders in
one release, or an amount in "dollars" without `USD`, are not.

`tests/orders.rs` asserts that **no value is wrong** (every value read is one of the accepted
ones, in the same unit; `a_wrong_value_in_mw_fails` proves the assertion bites) and that **at
least 80% of the firm orders with a stated value are read**; it prints the
report (`cargo test -p analyst --test orders -- --nocapture`).

The fixtures were chosen and labelled before the rules were written (commit "order announcement
fixtures ..."), and a third of them, by SHA-256 of the news id, was set aside:

| Set | Releases | Kind right | Not-orders right | Wrong values | Firm with a stated value read |
|---|---|---|---|---|---|
| Tuned on | 58 | 58 | 15/15 | 0 | 16/17 (94%) |
| Holdout, first run | 33 | 31 | 9/9 | 0 | 11/14 (79%) |
| Holdout, after two general fixes | 33 | 33 | 9/9 | 0 | 13/14 (93%) |
| All | 91 | 91 | 24/24 | 0 | 29/31 (94%) |

The first holdout run is the honest figure. Its misses were releases that name the order only
with a weak word (`sopimus`, `projekt`) and the amount in the title or lead, and an MFN header
(`date | Company | Investor news`) that took the place of the lead; both fixes are general, but
the holdout was seen. During tuning one label was corrected (a Danish contract sum written
`3,7 milliarder` that the labelling search missed), and two firm orders were marked as having
no stated value when that definition was written down (two separate orders in one release;
"dollaria" without `USD`); both are still asserted to give no wrong value. The two firm orders not read are both left
undetermined, never wrong: six orders of a week with a combined total, and a value given with a
second figure "at standard metal prices".

**Capacity** (NEX-364, NEX-396): 25 Vestas releases (20 English, 5 Danish), chosen to
cover every rule above: orders in MW and GW in both languages, turbine models, platforms, a
running total, a disclosure threshold, service agreements and extensions, conditional
agreements and orders added to a quarter's intake. Their accepted values are in `MW`. Unlike
the value fixtures they were chosen and labelled while the capacity rules were written, so they are no independent
test. With them, 65 values are read (18 in MW) and none is wrong, and 45 of the 48 firm orders
with a stated value are read; the MW one missed is the 184 MW order of a release titled with a
running total, left without a value. Every kind and value of the 91 earlier fixtures is
unchanged.

Known limits: real announcements of an option that is not yet exercised are rare (one in
about 75,000 MFN releases searched), so the `option` kind rests on one real release and the unit
tests. Norwegian releases are read with the Danish and English lists. PDFs and attachments are
not read.

## Order limits

Which companies take part in simulated order trading, the limits that say how big an order
must be before it is bought, the history the limits are judged on, and the fixed checks that
decide whether proposed limits become active (`src/orders/`: `decide.rs`, `history.rs`,
`checks.rs`, `limits.rs`, `admin.rs`). An agent proposes limits (a later task); the owner chose
automatic activation after these checks, so the checks are the only guard against bad limits.
Nothing here is on the live path: the live path reads the active limits from memory
(`OrderLimits::book`) and calls `decide`.

**Companies.** Only companies enabled through the admin API take part (`order_companies`).
Enabling a company that is not registered in signal is refused (422); enabling twice changes
nothing. Disabling keeps the versions; the limits leave the in-memory book. Unregistering a
company disables it (`disabled_reason = 'unregistered'`): at once through the
`company.tickers` consumer (`ProfileTriggers::unregister`, when profile runs are on) and, in any
case, through a sweep every minute that disables enabled companies signal no longer has.

**Limits.** One version (`order_limit_versions`) holds `unit` (an ISO currency code, normally the
company's reporting currency, or `MW`, NEX-364), `min_firm_value` (buy a `firm` order at least
this big, in `unit`), `min_framework_value` (the same for `framework`, or null: never), `min_day_value` (NEX-373: buy
when the day's `firm` orders together reach this, in `unit`; null, as in every version before it:
orders are never summed; at least `min_firm_value`, see "The day total"),
`hold_minutes` (trading minutes, capped at the session close, so 480 in practice means "until
the close"), `fx_rates` (fixed rates from other order currencies to `unit`, each `{from, rate,
as_of, source}`: nexus has no exchange-rate source; none for `MW`, a check constraint keeps it
so), `rationale` and `sources`. Limits in `MW` are for a company whose orders state a capacity
rather than a value (a wind turbine maker): they are compared with the capacity the parser read.
The unit was the `currency` column before NEX-364; existing versions keep their currency as their
unit, and an upload or override that still names it `currency` is read the same. `option`, `intent` and `negative` orders are never bought.

**The decision** is one pure function, `orders::decide::decide(limits, parsed) -> Buy {value} |
NoBuy {reason} | Undetermined {reason}`, used by the checks and the live path. A value exactly
at the limit is a buy. `NoBuy` reasons: `not_an_order`, `kind_not_bought`,
`framework_not_bought`, `below_limit`. `Undetermined`: `no_value` (the parser's reason) and
`no_fx_rate` (the order's unit is not the version's and no fixed rate converts it: a currency
without a rate, or `MW` against a currency, or the other way round). Sizes are compared only in
the version's unit; every unit is handled alike. `Buy {value}` is the order's size in that unit.

**The day total** (NEX-373, `src/orders/day.rs`). A company may announce several orders a day, none
of them at the limit alone. With `min_day_value` the pure `orders::day::decide_in_day(limits, parsed,
news_id, day)` decides on top of `decide`, for the live path and the checks alike:

* Every `firm` order with a value in the version's unit (or converted to it) adds to its company's
  sum for its trading day, a news id once. Nothing else adds: no value, another unit, frameworks,
  options, intents, negative orders.
* The day is the reaction day as signal defines it (`model::session::plan`): a release before the
  open or during the session counts toward that day, one after the close or on a non-trading day
  toward the next trading day. When the calendar does not know the day, nothing is summed.
* An order that is a buy alone is that buy. Else the order that brings the sum to `min_day_value`
  is a buy with reason `day_total` (`Decision::DayTotal {total}`), a sum exactly at it included.
* A company is bought at most once a day, whether by one order or by the sum: a later order that
  would count or would be bought is `no_buy` with reason `already_bought_today`. It still adds to
  the sum. This cap applies only to limits with a `min_day_value`; without one every order is
  decided alone, as before.

**History.** One row per past order announcement of the company (signal's `special_events`,
`company_announcement`, language twins merged, English preferred), read through the
read-only signal pool and the order parser: publish time, title, kind, value, capacity, the stored daily
reaction (`move_pct`), release session, reaction day, and the moves after 5, 15, 30, 60 and 120
minutes and at the close, where minute bars exist. The minute moves use the test runs'
convention (`testrun/sim.rs`, saxo-stream's `GET /bars`): entry at the high of the release
minute, or of the next open; each horizon at the low of its minute. They are computed once
per announcement and cached in `order_announcement_moves`; a horizon without a bar is absent,
never 0, and a transient bars error is not cached, so it is tried again. Saxo serves minute bars
for the last 36 months only (`ORDER_BARS_MAX_AGE`, measured back from the analyst's clock, not
from "as of"): an older announcement is never requested and is cached as `no_history` with no
moves, like a range saxo-stream answers with 422 `before_available_history` (which it also
answers for Saxo's own refusal of an older range, so an announcement at the edge is cached too).
Such announcements are judged on their daily reaction, as the checks already do when too few
minute moves exist (NEX-368). Excluded, and counted
by reason: announcements on the reaction day of a quarterly or annual report (`report_day`),
days with several announcements of the company (`several_announcements`), reactions that are
not `ok` (`reaction_not_ok`) or need review (`needs_review`), and reactions whose day had not
closed at the "as of" instant (`after_as_of`). The history takes an "as of" instant and uses
nothing published, and no price, after it. Old foreign-currency orders are converted with the
version's fixed rates, which is an approximation: the rate of today, not of the order's day.

**Checks** replay a proposed version over the history as of now with `decide_in_day`. For a
version with a `min_day_value` the days excluded as `several_announcements` are used too (if
their reaction is otherwise usable): each day's orders are replayed in the order they were
published, and a day bought on its total counts as one buy with the moves of the crossing
announcement. Its minute-bar moves are requested then, and only its, so a company with hundreds
of such days costs a few requests. These orders also count as past orders, since the check uses
them. Without a `min_day_value` those days stay out and the results are what they were.
Thresholds are settings:

| Check (`checks[].name`) | Passes when | Setting (default) |
|---|---|---|
| `past_orders` | included past orders with a readable value are at least ... | `ORDER_MIN_PAST_ORDERS` (5) |
| `orders_bought` | of those, the ones the version would have bought are at least ... | `ORDER_MIN_BOUGHT` (3) |
| `mean_move` | their mean move is above ... (percent) | `ORDER_MIN_MEAN_MOVE_PCT` (0) |
| `median_move` | their median move is above ... | `ORDER_MIN_MEDIAN_MOVE_PCT` (0) |
| `min_firm_value_positive`, `min_framework_value_positive` | above 0 | |
| `min_firm_value_at_most_largest_order` | no more than the largest past order (in the limits' unit) | |
| `min_day_value_at_least_firm` | only with a `min_day_value`: at least `min_firm_value` | |
| `hold_minutes_range` | from ... to ... | `ORDER_HOLD_MIN_MINUTES` (5), `ORDER_HOLD_MAX_MINUTES` (480) |
| `hold_minutes_with_bars` | only for a hold other than `HOLD`: past orders with minute bars at least ... | `ORDER_MIN_BAR_ORDERS` (5) |
| `fx_rates` | positive, one per currency, dated at most ... before today; none for `MW` | `ORDER_FX_MAX_AGE` (`7d`) |

The moves are the minute-bar moves at the hold's horizon (the close for a hold of
`ORDER_HOLD_MAX_MINUTES` or more, else the longest of 5, 15, 30, 60, 120 minutes not longer
than the hold) when at least `ORDER_MIN_POST_ENTRY_MOVES` (5) bought orders have one, else the
daily `move_pct`, which runs from the previous close to the reaction day's close and so
includes whatever happened before an intraday release; `move_basis` and `move_horizon` say
which was used. Each check run is stored in `order_limit_checks` (counts, mean, median, worst
move, largest order in the limits' unit, exclusions, every check with what was found and
required; `unconverted` counts past orders in another unit with no fixed rate to it) and labelled
**in-sample** (`in_sample = true`): the limits were chosen on the same history, so the numbers
describe it and are no forecast.

**Activation.** A version that passes every check becomes `active` and the previous active one
`superseded`, in one transaction that locks the company's row; a partial unique index allows
at most one active version per company, so two activations at the same time leave exactly
one. A version that fails is `rejected` with its failed checks, and the previous one stays
active. Too few past orders gives the outcome and company state `insufficient_history`:
nothing is bought, and it is shown by the API. Versions are never deleted or edited (a trigger
allows only the status to change); checks are append-only.

**Owner's override.** Limits set through the admin API activate at once after only the value
ranges (`min_*_positive`, `hold_minutes_range`, `fx_rates`; outcome `override`), with or
without history. Agent proposals that pass while an override is active are stored as `held` and
replace nothing. Removing the override marks it `removed` and restores an agent version
(NEX-352, `restore_candidate`): the newest one that passed its checks while the owner's limits
were in place (`held`, created since the first of a chain of overrides), else the agent version
the first override of the chain superseded, if its latest check passed. The chain is followed
back through each override's `created_at`, the instant it superseded the version before it, so
an agent version that another agent version had replaced is never restored, nor one that failed
its value ranges at an earlier removal, nor one created before the agent's last "no limits". A proposal rejected under the override neither
restores nor blocks anything, as a rejection without an override leaves the active version. The
restored version must still pass the value ranges on the day of the removal (`check_ranges`, so
fixed rates older than `ORDER_FX_MAX_AGE` stop it; that failed range check is stored); otherwise
nothing is active (state `rejected`).

**States** (`GET /orders/companies`, metric `analyst_order_companies{state}`): `disabled`,
`no_limits`, `insufficient_history`, `rejected`, `active`, `override`, and `declined` (the
order-limit agent answered "no limits" and no agent version is newer; `declined_reason` on the
company view).

**In memory.** `OrderLimits::book()` holds the active limits of every enabled company. It is
read at startup, every `ORDER_LIMITS_REFRESH` (`1s`) and right after every change this service
makes, so a change reaches memory within a second of its commit. A failed read keeps the last
known limits and counts `analyst_order_limits_reload_failures_total`.

**Admin API** (loopback-only `ADMIN_PORT`, never the API port):

* `GET /orders/companies`: every company ever enabled, with state and active version.
* `GET /orders/companies/<ticker>/<mic>`: state, active and newest version, the newest version's
  latest check, and the history as of now (cached minute moves only); 404 if never enabled.
* `POST /orders/companies/<ticker>/<mic>/enable` and `.../disable`: 200 `{"enabled", "changed"}`;
  enable gives 422 for a company that is not registered.
* `PUT /orders/companies/<ticker>/<mic>/override` with `{"unit", "min_firm_value",
  "min_framework_value", "min_day_value", "hold_minutes", "fx_rates", "rationale", "sources"}`
  (`min_framework_value` and `min_day_value` may be null or left out; `unit` a currency or `MW`, also read as `currency`; amounts as decimal strings): 201 with the version and its checks; 422 with the failed range checks; 409
  when the company is not enabled.
* `DELETE /orders/companies/<ticker>/<mic>/override`: 200 with the restored agent version, if
  any; 404 without an active override.
* `POST /orders/companies/<ticker>/<mic>/runs`: queues an order-limit run (below): 202
  `{"run_id"}`, 200 `{"status": "already_active"}`, 409 when the company is not enabled, 503 when
  order-limit runs are off. `GET` on the same path lists the company's 20 newest runs. While a
  run is queued or running, the 200 also carries its `run_id`.
* `GET /orders/runs/<id>`: one order-limit run; 404 for an unknown id.
* `GET /orders/companies/<ticker>/<mic>/decisions?limit=`: its newest live order decisions
  (default 10, at most 100).
* `POST /orders/companies/<ticker>/<mic>/check` with limits (`{unit, min_firm_value,
  min_framework_value?, hold_minutes, fx_rates?}`): the checks against the history as of now,
  stored nowhere: what the limits would have bought, in-sample (`nexus orders set` shows it);
  422 for a company that is not registered.
* `GET /orders/listings/<ticker>`: the registered listings of a ticker, case-insensitive
  (`{"listings": [{ticker, exchange_mic}]}`), to resolve a ticker without `--mic`.
* `GET /orders/status`: `{"paused_until"}`, the end of the shared Claude pause while one runs.

How order trading was verified end to end, with the no look-ahead, hand-checked and load tests,
and the guide for the live pilot: `docs/validation/analyst-orders.md` (NEX-354).

The CLI on top of these routes is `nexus orders` (`docs/guides/analyst.md`, "The `nexus orders`
command").

**Tables** (keep the names stable: the dashboard grants `SELECT` on them to
`grafana_analyst`): `order_companies`, `order_limit_versions`, `order_limit_checks`,
`order_announcement_moves`. Money is `NUMERIC`. Metrics: `docs/guides/metrics.md`, "analyst
order limits".

### Order-limit runs

A Kubernetes Job of the prep image proposes a company's limits (NEX-350, `src/orders/`:
`runs.rs`, `setup.rs`, `job.rs`, `upload.rs`, `watch.rs`, `triggers.rs`). It works only in
advance: no agent runs when an announcement arrives. On with `PREP_IMAGE` and an upload URL
(`ORDER_LIMITS_UPLOAD_URL`, by default `PREP_UPLOAD_URL` with `/kernels` replaced by
`/order-limits`); off, enabling a company queues nothing and the admin route answers 503.

**Storage.** A sibling of `profile_runs`, `order_limit_runs`, rather than a new kind in it: the
profile queue's indexes, planner and `last_profile_success` all assume profile kinds, and an
order-limit run must never count as a profile success. The run's numbers (Claude Code version,
model, CPU, peak memory, wall and Claude seconds, turns, tokens), outcome, uploads, the version it
stored and `failure_reason` are kept forever; its gzip transcript in `order_limit_transcripts` is
deleted 30 days after the run ended by the hourly retention sweep (`KERNEL_CODE_RETENTION`).

**Triggers.** Each queues a run (`trigger`), at most one queued or running per company (a
unique index; a second request answers `already_active`). A quarterly or annual report queues
none (NEX-360): the active limits stay in force until the owner asks for new ones, and the alert
`AnalystOrderLimitsStale` reminds the owner after 200 days. Runs a report queued before NEX-360
keep their trigger `report` (and `trigger_key`) and are read and listed as they are; one still
queued or running at the deploy finishes normally, is retried like any other if it fails, and
starts no follow-up run (the column `follow_up_key` is no longer read or set).

* `enabled`: enabling a company (`POST /orders/companies/<ticker>/<mic>/enable`).
* `manual`: the owner (`POST /orders/companies/<ticker>/<mic>/runs`); claimed before the others.
* `retry`: a run that failed or timed out (abort, a Job that ended or vanished without an
  upload, a launch error) is retried `RETRY_AFTER` (10 min) later, as a new row naming the run it
  retries (`retry_of`, `attempt`), at most twice (`MAX_ATTEMPTS` 3). A rejected run is not retried.

**Scheduling.** `OrderLimitScheduler` starts at most `ORDER_LIMITS_MAX_CONCURRENT` (1) Jobs at a
time, apart from the preparation, test and profile slots, every `ORDER_LIMITS_TICK` (10 s) and
when a run is queued. Under the shared pause (above) it is the third in line: a waiting
preparation and a queued test run go first, a profile after it. The input is built when the run
starts: the company, its order history as of now (at most 100 rows, newest first, with the
minute-bar moves), the active limits with the newest version's latest check, the check
thresholds (fixed; the agent cannot change them), the company profile as of now, and its newest
annual and interim reports (`ORDER_LIMITS_INPUT`, `verdict/prep/README.md`). One environment variable cannot hold more than 128 KiB, so the history is capped at 100 rows (NEX-366, about 430 bytes each), and an input over `MAX_ORDER_LIMITS_INPUT_BYTES` (120,000) fails the run with its size. The input is built
while the run is still `queued` (the history may fetch minute bars from saxo-stream for each
uncached order, which can take minutes), and the run is claimed (`running`, `started_at`) only
right before its Job is created, so the watcher never closes a run whose input is still being
built. A company that is no longer enabled or registered cancels its run instead.

**The Job** is the prep image with `ORDER_LIMITS_INPUT` set, agent `order-limits`
(`infra/agents/order-limits.md`, prompt `verdict/prep/ORDER_LIMITS.md`), the preparation Jobs'
sandbox and NetworkPolicy, and labels `analyst-prep/kind=order-limits` and
`analyst-prep/order-limits-run-id`, which neither the preparation nor the profile watcher
matches. Its environment is exactly `PREP_UPLOAD_URL`, `PREP_UPLOAD_TOKEN`,
`ORDER_LIMITS_INPUT`, `ORDER_LIMITS_MODEL`, `ORDER_LIMITS_MAX_BUDGET_USD`,
`ORDER_LIMITS_MAX_TURNS` and `CLAUDE_CODE_OAUTH_TOKEN`. Settings: `ORDER_LIMITS_MODEL` (default
`PROFILE_STATIC_MODEL`, else `opus`), `ORDER_LIMITS_BUDGET_USD` (5), `ORDER_LIMITS_MAX_TURNS` (60),
`ORDER_LIMITS_TIMEOUT` (`40m`, the Job's deadline). The budget and the turns bound the whole Job:
a correction run after failed checks gets only what the earlier runs left. `OrderLimitWatcher` closes a run whose Job
ended without a final upload (`failed`, `timed_out`, `no_upload`, `job_missing`) and deletes the
Jobs of cancelled runs it still finds.

**Upload** (`POST /order-limits` on `API_PORT`, bearer token per run, SHA-256 stored, compared in
constant time; 401 for any other token, 409 for a run that is not running, 413 over 32 MiB).
Exactly one of:

| Body | Answer |
|---|---|
| `{"limits": {unit, min_firm_value, min_framework_value?, min_day_value?, hold_minutes, fx_rates?, rationale, sources}}` (`unit` a currency or `MW`; `currency` from an older prep image is read as `unit`, both at once is a 400, and so are fixed rates with `MW`) | The checks of "Order limits" run. Passed: 201 `{"status", "version", "checks"}`, the run `succeeded` (`active`, or `held` under the owner's override). Failed: 422 `{"status": "failed_checks", "outcome", "failed": [{check, expected, actual}], "uploads_left"}` and the run keeps running; the third failed upload answers `"status": "rejected"` and ends the run `rejected`. The active limits never change on a failed upload. |
| `{"no_limits": "<reason>"}` | 201; the run ends `no_limits`, a success. The company's active and held agent versions (and its newest agent version if an override superseded it, so removing the override restores nothing) become `withdrawn`, the reason is kept on the company (`declined_at`, `declined_reason`) and its state is `declined` until a newer version. An owner's override stays active. |
| `{"abort": "<reason>"}` | 200 `{"status": "aborted", "retry"}`; the run `failed` and is retried. With `failure_reason: "rate_limited"` (and optionally `rate_limit_resets_at`) it starts the shared pause and goes back to the queue without using an attempt. |

Each may carry `stats`, `transcript`, `failure_reason` and `rate_limit_resets_at`, as the other
Jobs send them. Anything else (bad JSON, an unknown field at the top level, in `limits` or in an
`fx_rates` entry, a missing field, two answers at once) is 400 `{"error", "fields"}` naming the
fields, and does not count as an upload.

**Cancellation.** Disabling a company (by the owner, or because it was unregistered) cancels its
queued and running runs (`cancelled`, detail `company_owner` or `company_unregistered`) and
deletes the running run's Job; its token no longer uploads (409).

Metrics (`docs/guides/metrics.md`, "analyst order limits"): `analyst_order_limit_runs_total{trigger,
outcome}`, `analyst_order_limit_run_seconds{outcome}`, `analyst_order_limit_queue_depth`,
`analyst_order_limit_uploads_total{outcome}`,
`analyst_order_limit_runs_cancelled_total`, `analyst_order_limit_jobs_started_total`, and per
company `analyst_order_limit_last_success_timestamp_seconds` and `analyst_order_limit_watched`;
alert `AnalystOrderLimitsStale` (an enabled company without an override and no successful run
for 200 days; counted from the later of its last success and its last enabling, so a re-enabled
company gets 200 days again).

**Rollout** takes two steps: release the analyst and the prep image first, and make sure the
chart points at both before the first company is enabled (an older prep image without
`order_limits.sh` runs the kernel flow and fails).

## Order trades

An announcement older than `REPLAY_MAX_AGE` (7 d) when consumed is counted
`analyst_order_events_total{outcome="ignored_too_old"}` before anything is claimed, parsed or
written: no row, no trade. Between `MAX_RELEASE_AGE` and `REPLAY_MAX_AGE` it is still stored `stale`.

Live order announcements (NEX-351, `src/orders/live.rs`, `src/orders/consumer.rs`). An
announcement of a company enabled for order trading (see "Order limits") is decided by plain
code and its trade is simulated by the same trade runner as the report trades. Nothing is
traded for real; there is no order endpoint.

**Consumer.** Its own group on `special.events`, `analyst-orders`, starting at the latest offset
on a first start, apart from the report path's `analyst-releases`, so a failure in one can
neither delay nor stop the other. Only `company_announcement` events from source `mfn` of an
enabled company are parsed (title from `description`, body from `text`); everything else is
counted in `analyst_order_events_total{outcome="ignored_<reason>"}` (`event_type`, `source`,
`no_news_id`, `invalid`, `not_enabled`, `undecodable`, `no_payload`). Offsets are committed when
everything before them is written ([`OffsetTracker`]).

**The hot path.** For each message, in the consumer loop and without a database call or a
network request: classify against the in-memory book (enabled companies and their listing
currency, active limits), parse (`parse_order`), decide (`decide`), check the language
versions in memory, add the order to its company's day (`DayLedger`, in memory), and hand the decision to the runner, whose `hand_off` reads the entry quote
from the quote book at once (inside trading hours with a healthy stream). Only then is the
decision written to `order_decisions`, in its own task. Budget: at most 50 ms at p99 from
consuming the message to reading the entry price; `tests/order_trades.rs` measures it with a
fake quote book and asserts that no database call comes first. Metric
`analyst_order_receipt_to_entry_seconds`, recorded by the runner only when it reads the entry
quote from the book at once (not for an entry at the next open or through the fallback).

**Decisions** (`order_decisions`, one row per news id: the row alone explains the decision):
`buy` (at or above the limit; a value exactly at the limit is a buy), `no_buy` (below, or a kind
never bought: `option`, `intent`, `negative`, or a framework without `min_framework_value`),
`undetermined` (no readable value, or none in the limits' unit or convertible to it), `no_limits` (an enabled
company without active limits), `stale` (published more than `MAX_RELEASE_AGE` before it was
consumed; no trade) and `language_version` (below; no trade). Not an order: no row, only
counted. Each row stores the announcement (news id, title, release URL, language, publish,
receipt and decision times), what the parser read (kind, `value_amount` with `value_unit`, a
currency or `MW`, parser reason, evidence sentence), the comparison (limit version,
`limit_unit`, the limit applied, the value in that unit (`converted_value`), the fixed rate with
its date and source, the hold, `reaction_date` and `day_total` (the day's sum with this order,
with a `min_day_value`); for reason `day_total` the limit applied is `min_day_value` and the
evidence lists the news ids and values of the sum; the two unit columns were `value_currency` and `limit_currency`
before NEX-364), the reason code and the trace id. A redelivered announcement gives no
second decision or trade: the news ids of the last 24 h are kept in memory (read back from the
table at startup), and the table's unique news id stops the write (the trade, waiting for its
row, is then never created).

**Trades.** In `sim_trades`, with `order_decision_id` set and `decision_id` NULL (a check allows
exactly one of them; the alternative, separate order trade tables, would duplicate the runner's
storage, resume and observation code). The runner treats them like the report trades: the same
entry at the ask, exit at the bid, observations, restart and quote rules, but each trade is held
for its own `hold_minutes` (the limits', or `HOLD` for `no_limits`), so a trade already open keeps
its hold when the limits change, also across a restart. Changed limits apply to the next
announcement. `buy` is a trade, `no_buy`, `undetermined` and `no_limits` are shadow trades (what
buying would have given: the only honest test of the limits). An order below the limit is never a
reason to sell or short.

**Kept apart from the report trades.** An order trade is never emitted on `analyst.trades`, is
counted in `analyst_order_trades_total{status,shadow}` instead of `analyst_sim_trades_total`, and
is not in `entry_delay`; the report readers (`Store::trade_count`, the "Analyst prep" dashboard,
`insight`'s kernel results) join `sim_trades` on its report `decision_id`, so an order trade
never matches (tests in `tests/order_decisions.rs`, `tests/dashboards.rs` and `insight`). The quote
metrics (`analyst_quotes_total`, quote age and lateness) describe the quote feed and include order
trades' quotes.

**Language versions.** Two announcements are language versions of one only when they are by the
same company, in different languages, published within 120 s of each other, and have no
conflicting values (the same unit with different amounts; values in different units are not
compared). The first version decides and trades; a later one is stored as
`language_version` (with `language_version_of`) and has no trade, with one exception: when the
first version is `undetermined` and a later one has a value, the first is upgraded once, its row
and its trade row changed in one transaction (`upgraded_from`, `upgraded_at`, `upgraded_by`), so
the trade keeps its entry (a second entry would be at a later price) and follows the new decision
and `shadow`. A `buy` is never withdrawn. Two announcements in the same language within a minute
are decided and traded separately.

**The day's sums** are kept in memory per company, trading day and limit version (`DayLedger`), so
the hot path reads no database. A new limit version therefore starts from zero, a restored one
finds its own sum again, and a reload of the limits needs no rebuild; "bought today" holds for the
company under any version. At startup `load_recent` rebuilds them from `order_decisions`
(`reaction_date`, `converted_value` of `firm` rows, `buy`), so a restart loses nothing. The
language versions are recognised first: a version adds nothing, and an `undetermined` first
version adds its value when it is upgraded, under its own news id and day. A `stale`
announcement adds nothing: it is neither compared with the limits nor recognised as a language
version, so counting it could count one order twice. Two language versions published more than
120 s apart are two orders to the live path and both count (signal merges them in the history).

**Watch list.** Every enabled company is on the quote stream's watch list the whole time (the
book's standing part, set with every reload of the limits), since orders are not scheduled; a
company disabled while a trade is open stays watched until its trades end (the trade's pin). As a
result the analyst keeps `saxo-stream`'s Saxo connection open all day, which is expected; Saxo's
subscriptions are split at 100 instruments.

**Tracing.** Each announcement's `process special.events` span continues the `traceparent` of the
message (marked `nexus.path = "order"`), with the child spans `analyst.order_decide`,
`analyst.hand_off` and `analyst.order_decision_write`; the trade's spans join it as for a report,
and the trace id is stored in `order_decisions.trace_id`.

**Metrics** (`docs/guides/metrics.md`, "analyst order trades"):
`analyst_order_decisions_total{decision,reason}`, `analyst_order_events_total{outcome}`,
`analyst_order_publish_to_decision_seconds`, `analyst_order_receipt_to_entry_seconds` and
`analyst_order_trades_total{status,shadow}`.

## Notes

`nexus expect` produces a `ReportNote` event (`model/proto/report_note.proto`) on
`NOTES_TOPIC`; `analyst` consumes it in group `analyst`. Each note is stored once by its
`note_id` (a redelivery is a duplicate, not a second row), and the offset is committed only
after the note was handled, so a database outage holds the partition instead of losing a note.
A note is rejected (counted in `analyst_notes_total`, never stored) when the company is not
registered, the text is over 4 KiB, or the event is not valid. A note without a fiscal period
applies to the company's next report after it arrived. Storing a note wakes the scheduler.

## Database

`report_targets`, `kernels`, `prep_runs` and `notes`, the profile tables `profile_runs`,
`profile_transcripts` and `profile_facts`, and the order tables (`order_companies`,
`order_limit_versions`, `order_limit_checks`, `order_announcement_moves`, `order_limit_runs`,
`order_limit_transcripts`) (`migrations/`). The database
enforces at most one `accepted` kernel per target, one live target per report, and that
kernels are never deleted: a kernel becomes `spent` once its report is decided. Queries are
plain `sqlx::query` / `query_as`.

## Tests

`cargo test -p analyst` needs a Postgres reachable through `DATABASE_URL` (as `#[sqlx::test]`
does elsewhere in the workspace). The retention tests (`tests/retention.rs`) run the migration's constraints and the sweep against the
database. The launcher and watcher tests (`tests/prep_jobs.rs`) run
against a fake Kubernetes API (`tests/common/kube.rs`), no cluster needed. The upload
tests (`tests/kernel_uploads.rs`) build `verdict/kernels/test-kernel` for wasm32 and run a
real server on a free port. The scheduler and notes tests run signal's real migrations in a second
schema of the test database, so they read the real `special_events` and `exchanges` tables.
Never point `DATABASE_URL` at a shared database: each test creates and drops its own.

## Metrics

See `docs/guides/metrics.md` ("analyst kernel runtime", "analyst scheduler and notes",
"analyst preparation Jobs", "analyst kernel uploads").

## Decisions (releases)

Every report release the analyst acts on ends in one `decisions` row (`migrations/20261113000000_create_decisions.sql`), keyed by the release's MFN `news_id`:

| `decision` | Meaning | Target becomes | Kernel |
|---|---|---|---|
| `buy`, `no_buy`, `abstain` | the kernel's verdict | `decided` | `spent` |
| `kernel_error` | the kernel trapped, timed out or returned a bad output | `decided` | `spent` |
| `stale` | the release was older than `MAX_RELEASE_AGE`; never traded | `skipped` | `spent` |
| `skipped_no_kernel` | no prepared kernel was ready (or no target at all) | `skipped` | none |
| `twin_ignored` | another language version of the same report already decided | unchanged | unchanged |

A kernel verdict's metrics are stored in `metrics` and its decision drivers in `drivers` (JSONB, one
`{key, expected, found, surprise, verdict, effect}` per metric `decide` used; `[]` without a verdict, and for a
kernel built before drivers existed). `AnalystDecision` on Kafka carries no drivers.

`Store::record_decision` writes the row and applies those effects in one transaction. It is idempotent
(`ON CONFLICT (news_id) DO NOTHING`: a redelivery returns `Recorded::Duplicate` and changes nothing), and it
locks the target row first, so two language versions racing each other still give one decision per report: the
second is stored as `twin_ignored`.

**Matching a release to its target** (`matching::pick_target`, `Store::match_target`), among the company's
targets of the same kind that are not cancelled: first the same fiscal period (both set and equal); otherwise
the target whose scheduled date is nearest to the release's Stockholm date, within 5 days, skipping targets
whose period differs when both are set. Targets that are not yet settled are preferred to decided or skipped
ones; decided and skipped targets are still candidates, so that a twin finds the target already decided.
`Store::earlier_decision` finds the decision of an earlier language version: for the same target, or, for a
report with no target, for the same company published within 10 minutes.

`AnalystDecision` (`model/proto/analyst_decision.proto`) mirrors the row on `analyst.decisions`.

### Model versions

Every kernel, test run and decision records the **model version** that produced it (NEX-365),
`<agent_version>/i<input_version>`, e.g. `2026-12-20.a1b2c3d/i1`:

| Part | Where it comes from | Stored in |
|---|---|---|
| `agent_version` | the prep image's agent definition (`verdict/prep/README.md`, "The upload"), sent with the upload; `unknown` for an older image | `kernels.agent_version`, kept on the loaded kernel in the `KernelRegistry` (read back at startup by `preload`); `decisions.agent_version`; `test_runs.agent_version` |
| `input_version` | `KERNEL_INPUT_VERSION` in `src/kernel_input.rs`: the format and content of what a kernel is run on | `decisions.input_version`; `test_decisions.input_version` and `test_runs.input_version` (set when the run is queued and again at its decision) |

A decision copies its kernel's `agent_version` and the analyst's `KERNEL_INPUT_VERSION` whenever a
kernel was used (`buy`, `no_buy`, `abstain`, `kernel_error`, and `stale`, which records the kernel it
skipped); one without a kernel (`skipped_no_kernel`, `twin_ignored`) stores `''` and `0`, shown as
`no kernel`. Both go on `AnalystDecision` (fields 17 and 18) and into signal's `analyst_decisions`.
Rows from before NEX-365 have `NULL` in both, shown as `unknown`, and are never backfilled. The release
path only copies two values it already holds (the kernel's version is read once, when it is loaded),
so it adds no latency. `kernel_input::model_version` and `model_version_sql` say how a pair reads; the
dashboards and `GET /tests?model_version=` use the same rule.

Every path that runs a kernel on a release builds its input with `kernel_input::KernelInput` (the
release path from the event's text, a test run from MFN's title and text). `tests/kernel_input.rs`
compares that input for a fixed release with `tests/kernel_input/snapshot.json`, which records the
version it was taken under: change what a kernel gets and the test fails until `KERNEL_INPUT_VERSION`
is bumped and the snapshot refreshed (`REFRESH_KERNEL_INPUT_SNAPSHOT=1 cargo test -p analyst --test
kernel_input`; the refresh refuses a changed input under an unchanged version).

## The release path

`ReleaseProcessor::process` (`release.rs`) decides on one release; `run_release_consumer` (`releases.rs`)
feeds it from `special.events`.

**Which events.** Only a released `quarterly_report` or `annual_report` from `source = "mfn"` that is not a
correction and has text. Everything else is counted as `analyst_release_events_total{outcome="ignored_<reason>"}`
(`event_type`, `source`, `correction`, `no_text`, `no_news_id`, `invalid`, `undecodable`) and does nothing else.
The consumer starts from the **latest** offset on its first start: the poll fallback replays history, and replayed
reports must not open trades.

**Per release**, in its own task (one company's slow database write never holds another's):

1. a redelivery (the `news_id` already has a decision) stops here;
2. match the target (`matching.rs`) and find out whether this is a twin: a target that is already `decided` or
   `skipped`, or a claim another version of the report holds in memory (`claims.rs`), which is what keeps two
   language versions arriving at the same moment from both being traded;
   Before the twin check, a release older than `REPLAY_MAX_AGE` (default 7 d) whose
   target is not `decided` or `skipped` (or that has no target) is counted `ignored_too_old` and ends
   there: no row, no event on `analyst.decisions`, no claim on the company. A too old release with an
   unsettled target goes on and is recorded `stale`, so the target is closed;
3. a twin is `twin_ignored`; a release published more than `MAX_RELEASE_AGE` ago is `stale`; a release whose target
   has no ready, loaded kernel (or no target) is `skipped_no_kernel`; otherwise the kernel runs on the blocking
   pool, giving `buy`, `no_buy`, `abstain`, or `kernel_error` with the error kind;
4. **hand off** `buy`, `no_buy`, `abstain` and `skipped_no_kernel` (marked as a baseline) to the trade scheduler's
   in-memory channel (`TradeHandOff`, a no-op until the next task), before anything is written;
5. write the `decisions` row (`Store::record_decision`), retrying with backoff: a database that is unreachable is
   retried until it comes back, any other failure 5 times, after which the decision is logged in full;
6. emit `AnalystDecision` on `analyst.decisions`, retrying until it is accepted;
7. commit the Kafka offset, only once everything before it is done (`offsets.rs`): releases finish out of order.

The kernels are loaded and warmed ahead of the release (`KernelRegistry`): at startup `preload` loads every accepted
kernel of a report that is not yet decided; acceptance inserts a new one. A decided report's kernel instance is dropped
from memory an hour later (twins may still arrive).

A redelivery does **not** emit the event again: the decision row is the record, and a crash between the write and the
emit leaves the event unsent (the row can be replayed from the table).

**Tracing.** Every release that passes the filter is a `process special.events` span that continues the trace
from `nordic-live` (parent from the message's `traceparent`), with a child span per step above; the trace id is
stored in `decisions.trace_id`, set on `AnalystDecision.trace_id`, and the `traceparent` goes out on the decision
event and, as an OpenTelemetry context, with the `TradeSignal`. Spans: `docs/guides/tracing.md`.

Metrics: `analyst_release_to_decision_seconds` (consumed to handed on), `analyst_publish_to_decision_seconds` (MFN
publish to handed on; includes MFN's and `nordic-live`'s delay, for dashboards), `analyst_release_events_total{outcome}`,
`analyst_decisions_total{decision}`, `analyst_decision_retries_total{step}`. One `info` line per decision with ticker,
period, decision, reason and the three times is the operator's audit line.

## Trading sessions (simulated trades)

`trading.rs` plans the instants of a simulated trade from the exchange calendar, `model::session::Sessions` (the
loader of `exchanges` and `trading_holidays` was moved there from `chronicle`'s Slack code, so `nordic-live` and
`analyst` share one copy; `chronicle` keeps a thin wrapper that adds the Slack label). Continuous trading is
`[open, close - CLOSE_BUFFER)` in the exchange's own time zone, with the half-day close on a half day. `plan_entry`
gives `Now` inside it, the next open otherwise (the same day before the open, else the next trading day), and
`CalendarUnknown` for an unknown MIC or a year the holiday table does not cover: never guessed. `exit_target` is
`HOLD` after entry but never past the cutoff; `observation_slots` gives each horizon's instant, `beyond_close` past
the cutoff, and `close` is the cutoff.

## Simulated trades: storage, quotes, result

Migration `20261114000000_create_sim_trades.sql`: `sim_trades` (one row per traded decision, `decision_id` unique,
`shadow = decision <> 'buy'`, statuses `pending_entry | open | closed | no_entry_quote | no_exit_quote |
exit_missed | calendar_unknown | currency_mismatch | invalid_entry | quote_too_old | exit_quote_too_old`, `version`, `trace_id`, `release_traceparent`,
`trade_trace_id`) and `sim_observations` (one row per trade and horizon: `1m`, ..., `close`, `hold`; `ok | missed |
beyond_close | no_quote | quote_too_old`). Prices are `NUMERIC(20,6)`, `pnl_pct` `NUMERIC(20,4)`; **per share only: no fees, no
position size, no overnight holding**. Every state change bumps `version` (`Store::record_entry`, `record_observation`,
`record_exit`, `set_trade_status`), so a consumer of `analyst.trades` keeps the newest `AnalystTrade`
(`model/proto/analyst_trade.proto`: the full state and every observation so far, prices as decimal strings, times as
unix milliseconds). `sim_trades` also records where each price came from: `entry_quote_source` and `exit_quote_source` (`stream` or `request`, nullable), `entry_quote_saxo_time` and `exit_quote_saxo_time` (Saxo's timestamp on the quote), `entry_quote_age_ms` and `exit_quote_age_ms`; `sim_observations` has `quote_source` and `quote_age_ms`; `AnalystTrade` carries the same fields. `create_trade` is idempotent per decision.

Prices come from a `QuoteBook`, the latest streamed quote per instrument kept in memory from `saxo-stream`'s
`GET /quotes/stream` WebSocket (`QUOTE_STREAM_URL`). The stream is **healthy** when the WebSocket is connected, a
`saxo-stream` heartbeat arrived within `QUOTE_STREAM_HEARTBEAT_TIMEOUT` and that heartbeat said `saxo_connected: true`.
While it is healthy the latest streamed quote is current whatever its age (Saxo only pushes on change, so a thin share
can hold one quote for hours). `GET /quote?ticker=&mic=` on `SAXO_QUOTES_URL` is only the fallback, used when the stream
is not healthy (a test asserts the path; there is no order endpoint); a fallback quote is accepted only if Saxo's
timestamp on it is at most `QUOTE_MAX_AGE` old, otherwise the trade is `quote_too_old` (entry) or `exit_quote_too_old`
(exit) and an observation `quote_too_old`. A quote with a missing or unparseable Saxo timestamp counts as too old on the
fallback path. After a (re)connect the per-instrument `seq` floor is reset (`saxo-stream` restarts at low numbers);
within a connection a quote with a lower `seq` than the stored one is dropped. A quote that arrived on an earlier
connection is not current (the session ends with the connection, so after a reconnect the book is empty until
`saxo-stream` re-sends its snapshots), and a quote is dropped when its pair leaves the watch list. If `saxo-stream`
reported an `error` or `unresolved` for a pair, or no quote arrived for it within 2 s of the price's target, that price
is requested instead of waited for. `quote_age_ms` is never negative (a Saxo clock ahead of ours is clamped to 0 and
counted in `analyst_quote_clock_skew_total`) and is NULL (unset in the proto) when Saxo's timestamp is unknown.

The **watch list**, sent to `saxo-stream` as `{"watch":[{"ticker","mic"}]}`, is recomputed every `SCHEDULER_TICK` and
after each scheduler pass: every active report target whose expected date is today or later in the exchange's time zone
and whose `expected_at` is at most `WATCH_LEAD` ahead, plus every instrument with a trade in `pending_entry` or `open`
(pinned until the trade's task ends, which is after its last observation, because those need the stream too). A release
for an unwatched instrument is added at once; if it is entered at once, that entry uses the fallback (the stream has
nothing for it yet), and if it waits for the open, the source is chosen at the open, by then from the stream.

An entry quote is accepted when `ask_type = "Tradable"`, `delayed_minutes = 0` (a missing value is
not accepted) and `ask > 0`; an exit quote the same with the bid. A 503 from `GET /quote` gives the `retry_after_ms` it asked for.
`pnl.rs`: `pnl_per_share = exit_bid - entry_ask`, `pnl_pct = (exit_bid - entry_ask) / entry_ask * 100` rounded to 4
decimals (away from zero), exact `Decimal` arithmetic, no result for different currencies or a zero entry price.
Metrics: `analyst_entry_delay_seconds`, `analyst_quote_lateness_seconds`, `analyst_sim_trades_total{status,shadow}`,
`analyst_quotes_total{source,purpose,outcome}`, `analyst_quote_age_seconds{source}`, `analyst_quote_stream_connected`, `analyst_quote_stream_reconnects_total` and `analyst_watched_instruments` (`docs/guides/metrics.md`).

## The trade runner

`runner.rs` (`TradeRunner`, a `TradeHandOff`) simulates the trade of every decision the release path hands over
(`buy`, and the shadow decisions `no_buy`, `abstain`, `skipped_no_kernel`; never `stale`, `kernel_error`,
`twin_ignored`). The hand-off spawns one task per trade and returns; the task:

1. plans the entry (`trading.rs`). **Inside continuous trading with a healthy stream the price is read from memory in the
   same task as the decision:** no network call and no database read or write comes first (within 1 ms). Without a
   healthy stream the first `GET /quote` leaves before anything else (the task's target is 5 ms). Otherwise the trade row is created first (`pending_entry`), so a restart finds it, and the task
   sleeps to the session open;
2. the trade row needs the decision's row id, which is only known after the release path's database write, so the
   signal carries a `DecisionHandle` that resolves to it (`Persisted`). A decision that was stored as something else
   (it lost a twin race) or never stored gets no trade;
3. takes the ask at `entry target`: from memory when the stream is healthy (a held quote that is not tradable waits for the
   next update, up to `ENTRY_MAX_WAIT`); with the market closed it waits from the open for the first tradable quote with
   `saxo_time >= open` (the fallback if the stream is unhealthy at the open; there a quote stamped before the open is no
   opening price yet and is retried, and only if the wait ends with the newest of them older than `QUOTE_MAX_AGE` is the
   entry `quote_too_old`); on the fallback it requests quotes, retrying
   every second (the `retry_after_ms` of a 503 instead) for `ENTRY_MAX_WAIT`. It accepts the first tradable, undelayed, positive ask: `entry_at` is the instant its answer
   arrived, `release_to_entry_ms = entry_at - published_at`. No acceptable quote within `ENTRY_MAX_WAIT`: `no_entry_quote`. A fallback quote that is tradable but older than
   `QUOTE_MAX_AGE` ends the entry at once as `quote_too_old` (it is not retried);
4. sets `exit_target = min(entry_at + HOLD, cutoff)`, takes one bid per horizon (a horizon past the cutoff is
   `beyond_close`, `close` is the cutoff) and the exit bid at the exit target (read from memory at the target time; a non-tradable bid waits up to 30 s, never past the cutoff, and an unhealthy stream, or a stream that times out for the exit or the `close` observation, uses the fallback; an observation's wait also ends at the next scheduled event, so it never delays the exit; a requested observation is `ok` only for a tradable, real-time, positive bid; stored as the observation `hold`). The result is per share, `closed`, or
   `currency_mismatch` / `no_exit_quote` / `exit_quote_too_old`;
5. emits the full `AnalystTrade` on `TRADES_TOPIC` after every state change, without waiting for the broker (up to 10
   attempts, 500 ms apart; the `version` lets a consumer keep the newest).

Timers: every quote is slept to with `tokio::time::sleep_until`, on a deadline computed from the wall clock when it is
scheduled; no loop polls whether it is time. Requests of different trades run concurrently, at most
`QUOTE_CONCURRENCY` in flight; a request that waited for a permit is flagged `late` like any fetch more than 2 s after
its target.

**Restart:** at startup `resume` loads every `pending_entry` and `open` trade. A quote whose target passed more than 2
s ago is `missed` (not fetched: a late price is a different price); a missed exit makes the trade `exit_missed`; a
pending entry whose target passed more than 2 s ago is `no_entry_quote`. Observations after the exit of a `closed`
trade are not rescheduled (only open trades are loaded), so a restart after the exit loses the remaining horizons.

The calendars (`SessionsCache`) are loaded from signal's database at startup and reloaded hourly; a failed reload
keeps the last one, and without any every trade is `calendar_unknown`.

**Tracing of trades.** The entry is a span in the release trace (`analyst.trade_entry`, with `analyst.wait_for_session`
and an `analyst.quote` span per fallback request; a wait on a quote update is an `analyst.wait_for_quote` span, a read from memory is not a span); the holding period is a new root `analyst.trade` linked to the decision span,
with one `analyst.observation` per horizon and `analyst.exit`; a resumed trade gets a new root with
`analyst.resumed=true` linked through the stored `release_traceparent`. The three trace columns of `sim_trades` and the
`AnalystTrade` message carry the ids. `analyst.trade_entry`, `analyst.exit` and `analyst.observation` carry `analyst.quote_source`, `analyst.quote_age_ms` and `analyst.quote_saxo_time`. Spans: `docs/guides/tracing.md`.
