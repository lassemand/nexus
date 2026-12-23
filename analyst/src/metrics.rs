//! Metric names and recording helpers for the kernel runtime.
//!
//! The `metrics` macros do nothing until a recorder is installed (the service
//! installs one with `telemetry`), so the runtime and its tests need none.

use std::time::Duration;

use crate::KernelError;

/// Histogram: seconds per kernel run, successful or not.
pub const RUN_SECONDS: &str = "analyst_kernel_run_seconds";
/// Counter: failed runs, labelled `kind`.
pub const ERRORS_TOTAL: &str = "analyst_kernel_errors_total";
/// Histogram: seconds per load step, labelled `step` (`validate`, `compile`,
/// `instantiate`, `warm`).
pub const LOAD_SECONDS: &str = "analyst_kernel_load_seconds";
/// Gauge: kernels currently loaded.
pub const KERNELS_LOADED: &str = "analyst_kernels_loaded";

/// Bucket bounds (seconds) for [`RUN_SECONDS`]: from 1 µs to the 50 ms deadline and beyond.
pub const RUN_BUCKETS: &[f64] = &[
    1e-6, 2e-6, 5e-6, 1e-5, 2e-5, 5e-5, 1e-4, 2e-4, 5e-4, 1e-3, 5e-3, 2e-2, 5e-2, 0.1,
];
/// Bucket bounds (seconds) for [`LOAD_SECONDS`].
pub const LOAD_BUCKETS: &[f64] = &[1e-4, 1e-3, 5e-3, 2e-2, 5e-2, 0.1, 0.25, 0.5, 1.0, 2.5];

pub(crate) fn run(elapsed: Duration, result: &Result<(), &KernelError>) {
    metrics::histogram!(RUN_SECONDS).record(elapsed.as_secs_f64());
    if let Err(error) = result {
        metrics::counter!(ERRORS_TOTAL, "kind" => error.kind()).increment(1);
    }
}

pub(crate) fn load_step(step: &'static str, elapsed: Duration) {
    metrics::histogram!(LOAD_SECONDS, "step" => step).record(elapsed.as_secs_f64());
}

pub(crate) fn loaded(delta: f64) {
    if delta >= 0.0 {
        metrics::gauge!(KERNELS_LOADED).increment(delta);
    } else {
        metrics::gauge!(KERNELS_LOADED).decrement(-delta);
    }
}

/// Gauge: report targets, labelled `status`.
pub const TARGETS: &str = "analyst_targets";
/// Counter: preparations started.
pub const PREP_STARTED_TOTAL: &str = "analyst_prep_started_total";
/// Counter: failed preparations, labelled `reason` (`launch`, `failed`, `timed_out`, `rejected`,
/// `rate_limited`).
pub const PREP_FAILED_TOTAL: &str = "analyst_prep_failed_total";
/// Counter: live preparation runs that ended, labelled `outcome` (`succeeded`, `failed`,
/// `timed_out`, `rejected`, `rate_limited`, `launch`, `already_released`).
pub const PREP_RUNS_TOTAL: &str = "analyst_prep_runs_total";
/// The values of the `outcome` label of [`PREP_RUNS_TOTAL`].
pub const PREP_RUN_OUTCOMES: [&str; 7] = [
    "succeeded",
    "failed",
    "timed_out",
    "rejected",
    "rate_limited",
    "launch",
    "already_released",
];
/// Gauge: 1 while all Claude Jobs are paused after a usage or rate limit, else 0.
pub const CLAUDE_PAUSED: &str = "analyst_claude_paused";
/// Gauge: when the last pause ends (Unix time); 0 before the first pause.
pub const CLAUDE_PAUSE_UNTIL_TIMESTAMP_SECONDS: &str =
    "analyst_claude_pause_until_timestamp_seconds";
/// Counter: pauses started.
pub const CLAUDE_PAUSES_TOTAL: &str = "analyst_claude_pauses_total";
/// Counter: preparations that ran out of time because a Claude pause held them back.
pub const PREP_MISSED_RATE_LIMITED_TOTAL: &str = "analyst_prep_missed_rate_limited_total";
/// Counter: runs that ended on a usage or rate limit, labelled `kind` (`preparation`, `test`,
/// `profile`).
pub const RATE_LIMITED_RUNS_TOTAL: &str = "analyst_rate_limited_runs_total";
/// Gauge: seconds until the soonest report that has no ready kernel; -1 when there is none.
pub const NEXT_REPORT_SECONDS: &str = "analyst_next_report_seconds";

/// Counter: preparation Jobs created on Kubernetes.
pub const PREP_JOBS_STARTED_TOTAL: &str = "analyst_prep_jobs_started_total";
/// Counter: preparation Jobs seen ending, labelled `outcome` (`succeeded`, `no_upload`,
/// `failed`, `timed_out`, `job_missing`).
pub const PREP_JOBS_FINISHED_TOTAL: &str = "analyst_prep_jobs_finished_total";

/// Counter: kernel uploads, labelled `outcome` (`accepted`, `rejected`, `aborted`,
/// `unauthorized`, `conflict`).
pub const KERNEL_UPLOADS_TOTAL: &str = "analyst_kernel_uploads_total";
/// Counter: profile fact uploads, labelled `outcome` (`stored`, `rejected`,
/// `aborted`, `unauthorized`, `conflict`).
pub const PROFILE_UPLOADS_TOTAL: &str = "analyst_profile_uploads_total";
/// Counter: profile runs that ended, labelled `kind` (`static`, `dynamic`, `section`),
/// `trigger` (`registered`, `backfill`, `schedule`, `event`, `manual`, `annual_report`) and
/// `outcome` (`succeeded`, `failed`, `rate_limited`, `timed_out`, `cancelled`, `launch_failed`,
/// `no_upload`, `job_missing`).
pub const PROFILE_RUNS_TOTAL: &str = "analyst_profile_runs_total";
/// Histogram: seconds from a profile run's launch to its end, labelled `kind`.
pub const PROFILE_RUN_SECONDS: &str = "analyst_profile_run_seconds";
/// Counter: data requests from profile Jobs, by outcome: `received` and `dropped`
/// (at upload), `filed`, `commented`, `skipped_recent`, `suppressed`,
/// `deferred_daily_cap` and `error` (when filing).
pub const PROFILE_DATA_REQUESTS_TOTAL: &str = "analyst_profile_data_requests_total";
/// Gauge: profile runs waiting for a slot.
pub const PROFILE_QUEUE_DEPTH: &str = "analyst_profile_queue_depth";
/// Counter: profile Jobs created on Kubernetes.
pub const PROFILE_JOBS_STARTED_TOTAL: &str = "analyst_profile_jobs_started_total";
/// Counter: announcements that read like a board or management change, by
/// result: `queued`, `capped` (already refreshed that day), `already_active`,
/// `not_registered`.
pub const PROFILE_EVENT_TRIGGERS_TOTAL: &str = "analyst_profile_event_triggers_total";
/// Gauge: when a company's next scheduled dynamic run is (Unix time), labelled
/// `ticker` and `exchange_mic`; 0 once the company is no longer scheduled.
pub const PROFILE_NEXT_RUN_TIMESTAMP: &str = "analyst_profile_next_run_timestamp";
/// Gauge: when a company's profile runs last succeeded (Unix time), labelled
/// `ticker`, `exchange_mic` and `kind`; 0 once the company is no longer registered.
pub const PROFILE_LAST_SUCCESS_TIMESTAMP: &str = "analyst_profile_last_success_timestamp";
/// Gauge: the dynamic refresh interval in seconds (`PROFILE_DYNAMIC_INTERVAL`).
pub const PROFILE_DYNAMIC_INTERVAL_SECONDS: &str = "analyst_profile_dynamic_interval_seconds";
/// Bucket bounds (seconds) for [`PROFILE_RUN_SECONDS`]: a run takes up to 30 minutes.
pub const PROFILE_SECONDS_BUCKETS: &[f64] = &[
    30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1200.0, 1800.0, 2700.0, 3600.0,
];
/// Counter: rejected kernels, labelled `check` (`load`, `declared`, `find`,
/// `undeclared_key`, `foreign`, `decide`, `consistency`); one per failed check.
pub const KERNEL_REJECTIONS_TOTAL: &str = "analyst_kernel_rejections_total";
/// Histogram: seconds from an upload's arrival to its kernel being in the registry.
pub const KERNEL_ACCEPT_SECONDS: &str = "analyst_kernel_accept_seconds";
/// Bucket bounds (seconds) for [`KERNEL_ACCEPT_SECONDS`]; the target is under 1 s.
pub const ACCEPT_BUCKETS: &[f64] = &[0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];

/// Counter: test runs that ended, labelled `outcome` (`done`, `rejected`, `failed`,
/// `rate_limited`).
pub const TEST_RUNS_TOTAL: &str = "analyst_test_runs_total";
/// Histogram: seconds from a test run being queued to its end, labelled `outcome`.
pub const TEST_RUN_SECONDS: &str = "analyst_test_run_seconds";
/// Bucket bounds (seconds) for [`TEST_RUN_SECONDS`]; a run takes 10 to 30 minutes.
pub const TEST_RUN_BUCKETS: &[f64] = &[
    30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1200.0, 1800.0, 2700.0, 3600.0, 5400.0,
];

/// Histogram: CPU seconds of a preparation Job, from its cgroup, labelled `image` and `outcome`.
pub const PREP_CPU_SECONDS: &str = "analyst_prep_cpu_seconds";
/// Histogram: wall seconds of a preparation Job, labelled `image` and `outcome`.
pub const PREP_WALL_SECONDS: &str = "analyst_prep_wall_seconds";
/// Histogram: peak memory in bytes of a preparation Job, labelled `image` and `outcome`.
pub const PREP_MEMORY_PEAK_BYTES: &str = "analyst_prep_memory_peak_bytes";
/// Counter: kernels whose code (source, tests, WASM) was cleared by retention.
pub const KERNEL_CODE_CLEARED_TOTAL: &str = "analyst_kernel_code_cleared_total";
/// Gauge: Unix time of the last successful retention sweep.
pub const RETENTION_LAST_SUCCESS: &str = "analyst_retention_last_success_timestamp";

/// Bucket bounds (seconds) for [`PREP_CPU_SECONDS`] and [`PREP_WALL_SECONDS`]: a preparation
/// takes minutes and is killed at `PREP_TIMEOUT`.
pub const PREP_SECONDS_BUCKETS: &[f64] = &[
    10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1200.0, 1800.0, 3600.0,
];
/// Bucket bounds (bytes) for [`PREP_MEMORY_PEAK_BYTES`], 256 MiB to 16 GiB.
pub const PREP_MEMORY_BUCKETS: &[f64] = &[
    268_435_456.0,
    536_870_912.0,
    1_073_741_824.0,
    2_147_483_648.0,
    3_221_225_472.0,
    4_294_967_296.0,
    8_589_934_592.0,
    17_179_869_184.0,
];

/// Gauge: companies taking part in order trading, labelled `state` (`disabled`,
/// `no_limits`, `insufficient_history`, `rejected`, `active`, `override`,
/// `declined`).
pub const ORDER_COMPANIES: &str = "analyst_order_companies";
/// Counter: check runs of order limit versions, labelled `outcome` (`passed`,
/// `failed`, `insufficient_history`, `override`).
pub const ORDER_LIMIT_CHECKS_TOTAL: &str = "analyst_order_limit_checks_total";
/// Counter: failed reads of the active order limits; the book keeps the last
/// known limits.
pub const ORDER_LIMITS_RELOAD_FAILURES_TOTAL: &str = "analyst_order_limits_reload_failures_total";
/// Gauge: Unix time of the last successful read of the active order limits.
pub const ORDER_LIMITS_LAST_RELOAD: &str = "analyst_order_limits_last_reload_timestamp_seconds";
/// Gauge: companies with active order limits in memory.
pub const ORDER_LIMITS_ACTIVE: &str = "analyst_order_limits_active";
/// Counter: order-limit runs that ended, labelled `trigger` and `outcome`
/// (`succeeded`, `no_limits`, `rejected`, `failed`, `timed_out`,
/// `rate_limited`, `launch_failed`, `no_upload`).
pub const ORDER_LIMIT_RUNS_TOTAL: &str = "analyst_order_limit_runs_total";
/// Histogram: seconds from an order-limit run's start to its end, labelled
/// `outcome`.
pub const ORDER_LIMIT_RUN_SECONDS: &str = "analyst_order_limit_run_seconds";
/// Counter: order-limit runs cancelled because their company was disabled or
/// unregistered.
pub const ORDER_LIMIT_RUNS_CANCELLED_TOTAL: &str = "analyst_order_limit_runs_cancelled_total";
/// Counter: order-limit Jobs created.
pub const ORDER_LIMIT_JOBS_STARTED_TOTAL: &str = "analyst_order_limit_jobs_started_total";
/// Gauge: order-limit runs due and waiting for a slot.
pub const ORDER_LIMIT_QUEUE_DEPTH: &str = "analyst_order_limit_queue_depth";
/// Counter: uploads to `POST /order-limits`, labelled `outcome` (`accepted`,
/// `no_limits`, `failed_checks`, `rejected`, `aborted`, `bad_request`,
/// `conflict`, `unauthorized`).
pub const ORDER_LIMIT_UPLOADS_TOTAL: &str = "analyst_order_limit_uploads_total";
/// Gauge: Unix time of a company's last successful order-limit run
/// (`succeeded` or `no_limits`), else of its enabling, labelled `ticker`,
/// `exchange_mic`.
pub const ORDER_LIMIT_LAST_SUCCESS: &str = "analyst_order_limit_last_success_timestamp_seconds";
/// Gauge: 1 while a company is enabled without an owner's override (its
/// limits are expected to be refreshed), 0 once it is not; labelled `ticker`,
/// `exchange_mic`. The staleness alert joins on it.
pub const ORDER_LIMIT_WATCHED: &str = "analyst_order_limit_watched";
/// Bucket bounds (seconds) for [`ORDER_LIMIT_RUN_SECONDS`]: up to an hour.
pub const ORDER_LIMIT_RUN_BUCKETS: &[f64] = &[
    30.0, 60.0, 120.0, 300.0, 600.0, 900.0, 1200.0, 1800.0, 2400.0, 3600.0,
];

/// Counter: simulated trades of order announcements that ended (or changed
/// status), labelled `status` and `shadow`; kept apart from
/// `analyst_sim_trades_total`, which counts report trades only.
pub const ORDER_TRADES_TOTAL: &str = "analyst_order_trades_total";

/// Counter: `special.events` messages seen by the order path, labelled
/// `outcome`: `decided`, `upgraded`, `duplicate`, `not_an_order` and
/// `ignored_<reason>` (`event_type`, `source`, `no_news_id`, `invalid`,
/// `not_enabled`, `undecodable`, `no_payload`).
pub const ORDER_EVENTS_TOTAL: &str = "analyst_order_events_total";
/// Counter: order decisions stored, labelled `decision` (`buy`, `no_buy`,
/// `undetermined`, `no_limits`, `stale`, `language_version`) and `reason`
/// (`order_decisions.reason`: `at_or_above_limit`, `day_total`,
/// `already_bought_today`, `below_limit`, ...).
pub const ORDER_DECISIONS_TOTAL: &str = "analyst_order_decisions_total";
/// Every `decision` and `reason` pair of [`ORDER_DECISIONS_TOTAL`],
/// registered at zero.
const ORDER_DECISION_REASONS: [(&str, &str); 11] = [
    ("buy", "at_or_above_limit"),
    ("buy", "day_total"),
    ("no_buy", "below_limit"),
    ("no_buy", "already_bought_today"),
    ("no_buy", "kind_not_bought"),
    ("no_buy", "framework_not_bought"),
    ("undetermined", "no_value"),
    ("undetermined", "no_fx_rate"),
    ("no_limits", "no_limits"),
    ("stale", "stale"),
    ("language_version", "language_version"),
];
/// Counter: order announcements decided (each once, language versions not
/// counted), labelled `read` (`yes`: the parser read a value, or a capacity
/// for a company whose limits are in MW; `no`: it could not), and `read="upgraded"` once for each `no` that a later language
/// version with a value upgraded (so `no - upgraded` is what stays unread).
/// The alert `AnalystOrderValuesUnread` reads it.
pub const ORDER_VALUES_TOTAL: &str = "analyst_order_values_total";
/// Histogram: seconds from MFN publishing an order announcement to its decision.
pub const ORDER_PUBLISH_TO_DECISION_SECONDS: &str = "analyst_order_publish_to_decision_seconds";
/// Histogram: seconds from consuming an order announcement to its entry quote
/// being read from the quote book; recorded only when that read happens at
/// once (inside trading hours, healthy stream, instrument watched).
pub const ORDER_RECEIPT_TO_ENTRY_SECONDS: &str = "analyst_order_receipt_to_entry_seconds";
/// Bucket bounds (seconds) for [`ORDER_RECEIPT_TO_ENTRY_SECONDS`]: 0.1 ms to 1 s
/// (the budget is 50 ms at p99).
pub const ORDER_ENTRY_BUCKETS: &[f64] = &[
    0.0001, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 1.0,
];

/// Counter: notes consumed, labelled `outcome` (`stored`, `duplicate`, `rejected_unregistered`,
/// `rejected_too_large`, `rejected_invalid`).
pub const NOTES_TOTAL: &str = "analyst_notes_total";

/// Describes the scheduler's and the notes consumer's metrics.
pub fn describe() {
    metrics::describe_gauge!(TARGETS, "Report targets by status");
    metrics::describe_counter!(PREP_STARTED_TOTAL, "Kernel preparations started");
    metrics::describe_counter!(
        PREP_FAILED_TOTAL,
        "Kernel preparations that failed, by reason"
    );
    metrics::describe_counter!(
        PREP_RUNS_TOTAL,
        "Live kernel preparation runs that ended, by outcome"
    );
    for outcome in PREP_RUN_OUTCOMES {
        metrics::counter!(PREP_RUNS_TOTAL, "outcome" => outcome).absolute(0);
    }
    metrics::describe_gauge!(
        CLAUDE_PAUSED,
        "1 while all Claude Jobs are paused after a usage or rate limit"
    );
    metrics::describe_gauge!(
        CLAUDE_PAUSE_UNTIL_TIMESTAMP_SECONDS,
        "When the last Claude pause ends (Unix time), 0 before the first"
    );
    metrics::describe_counter!(CLAUDE_PAUSES_TOTAL, "Claude pauses started");
    metrics::describe_counter!(
        RATE_LIMITED_RUNS_TOTAL,
        "Runs that ended on a usage or rate limit, by kind"
    );
    metrics::gauge!(CLAUDE_PAUSED).set(0.0);
    metrics::counter!(CLAUDE_PAUSES_TOTAL).absolute(0);
    metrics::describe_counter!(
        PREP_MISSED_RATE_LIMITED_TOTAL,
        "Preparations that ran out of time because of a Claude pause"
    );
    metrics::counter!(PREP_MISSED_RATE_LIMITED_TOTAL).absolute(0);
    for kind in ["preparation", "test", "profile"] {
        metrics::counter!(RATE_LIMITED_RUNS_TOTAL, "kind" => kind).absolute(0);
    }
    metrics::describe_gauge!(
        NEXT_REPORT_SECONDS,
        "Seconds until the soonest report with no ready kernel (-1 when none)"
    );
    metrics::describe_counter!(NOTES_TOTAL, "Report notes consumed, by outcome");
    metrics::describe_counter!(KERNEL_UPLOADS_TOTAL, "Kernel uploads, by outcome");
    metrics::describe_counter!(PROFILE_UPLOADS_TOTAL, "Profile fact uploads, by outcome");
    metrics::describe_counter!(
        PROFILE_RUNS_TOTAL,
        "Profile runs that ended, by kind, trigger and outcome"
    );
    metrics::describe_histogram!(
        PROFILE_RUN_SECONDS,
        "Seconds from a profile run's launch to its end, by kind"
    );
    metrics::describe_counter!(
        PROFILE_DATA_REQUESTS_TOTAL,
        "Data requests from profile Jobs, by outcome"
    );
    metrics::describe_gauge!(PROFILE_QUEUE_DEPTH, "Profile runs waiting for a slot");
    metrics::describe_counter!(
        PROFILE_EVENT_TRIGGERS_TOTAL,
        "Announcements that read like a board or management change, by result"
    );
    metrics::describe_gauge!(
        PROFILE_NEXT_RUN_TIMESTAMP,
        "Unix time of a company's next scheduled dynamic profile run"
    );
    metrics::describe_gauge!(
        PROFILE_LAST_SUCCESS_TIMESTAMP,
        "Unix time a company's profile runs of a kind last succeeded"
    );
    metrics::describe_gauge!(
        PROFILE_DYNAMIC_INTERVAL_SECONDS,
        "The dynamic profile refresh interval in seconds"
    );
    metrics::describe_counter!(
        PROFILE_JOBS_STARTED_TOTAL,
        "Profile Jobs created on Kubernetes"
    );
    metrics::describe_histogram!(
        PREP_CPU_SECONDS,
        "CPU seconds of a preparation Job from its cgroup, by image and outcome"
    );
    metrics::describe_histogram!(
        PREP_WALL_SECONDS,
        "Wall seconds of a preparation Job, by image and outcome"
    );
    metrics::describe_histogram!(
        PREP_MEMORY_PEAK_BYTES,
        "Peak memory of a preparation Job from its cgroup, by image and outcome"
    );
    metrics::describe_counter!(
        KERNEL_CODE_CLEARED_TOTAL,
        "Kernels whose code was cleared after the retention period"
    );
    metrics::describe_gauge!(
        RETENTION_LAST_SUCCESS,
        "Unix time of the last successful kernel code retention sweep"
    );
    metrics::describe_counter!(
        KERNEL_REJECTIONS_TOTAL,
        "Rejected kernels, one per failed check"
    );
    metrics::describe_histogram!(
        KERNEL_ACCEPT_SECONDS,
        "Seconds from a kernel upload's arrival to the kernel being in the registry"
    );
    metrics::describe_gauge!(ORDER_COMPANIES, "Order-trading companies, by state");
    metrics::describe_counter!(
        ORDER_LIMIT_CHECKS_TOTAL,
        "Check runs of order limit versions, by outcome"
    );
    for outcome in ["passed", "failed", "insufficient_history", "override"] {
        metrics::counter!(ORDER_LIMIT_CHECKS_TOTAL, "outcome" => outcome).absolute(0);
    }
    metrics::describe_counter!(
        ORDER_LIMITS_RELOAD_FAILURES_TOTAL,
        "Failed reads of the active order limits (the last known ones are kept)"
    );
    metrics::counter!(ORDER_LIMITS_RELOAD_FAILURES_TOTAL).absolute(0);
    metrics::describe_gauge!(
        ORDER_LIMITS_LAST_RELOAD,
        "Unix time of the last successful read of the active order limits"
    );
    metrics::describe_gauge!(
        ORDER_LIMITS_ACTIVE,
        "Companies with active order limits in memory"
    );
    metrics::describe_counter!(
        ORDER_LIMIT_RUNS_TOTAL,
        "Order-limit runs that ended, by trigger and outcome"
    );
    metrics::describe_histogram!(
        ORDER_LIMIT_RUN_SECONDS,
        "Seconds from an order-limit run's start to its end, by outcome"
    );
    metrics::describe_counter!(
        ORDER_LIMIT_RUNS_CANCELLED_TOTAL,
        "Order-limit runs cancelled because their company was disabled or unregistered"
    );
    metrics::counter!(ORDER_LIMIT_RUNS_CANCELLED_TOTAL).absolute(0);
    metrics::describe_counter!(ORDER_LIMIT_JOBS_STARTED_TOTAL, "Order-limit Jobs created");
    metrics::counter!(ORDER_LIMIT_JOBS_STARTED_TOTAL).absolute(0);
    metrics::describe_gauge!(
        ORDER_LIMIT_QUEUE_DEPTH,
        "Order-limit runs due and waiting for a slot"
    );
    metrics::describe_counter!(
        ORDER_LIMIT_UPLOADS_TOTAL,
        "Uploads to POST /order-limits, by outcome"
    );
    metrics::describe_gauge!(
        ORDER_LIMIT_LAST_SUCCESS,
        "Unix time of a company's last successful order-limit run, else of its enabling"
    );
    metrics::describe_gauge!(
        ORDER_LIMIT_WATCHED,
        "1 while a company is enabled without an owner's override, else 0"
    );
    metrics::describe_counter!(TEST_RUNS_TOTAL, "Test runs that ended, by outcome");
    metrics::describe_histogram!(
        TEST_RUN_SECONDS,
        "Seconds from a test run being queued to its end, by outcome"
    );
    for outcome in ["done", "rejected", "failed", "rate_limited"] {
        metrics::counter!(TEST_RUNS_TOTAL, "outcome" => outcome).absolute(0);
    }
    metrics::describe_counter!(
        PREP_JOBS_STARTED_TOTAL,
        "Preparation Jobs created on Kubernetes"
    );
    metrics::describe_counter!(
        PREP_JOBS_FINISHED_TOTAL,
        "Preparation Jobs seen ending, by outcome"
    );
}

pub(crate) fn targets(status: &'static str, count: i64) {
    metrics::gauge!(TARGETS, "status" => status).set(count as f64);
}

pub(crate) fn prep_run_stats(
    image: Option<&str>,
    outcome: &'static str,
    stats: &crate::store::RunStats,
) {
    let image = image.unwrap_or("unknown").to_owned();
    if let Some(cpu) = stats.cpu_seconds {
        metrics::histogram!(PREP_CPU_SECONDS, "image" => image.clone(), "outcome" => outcome)
            .record(cpu);
    }
    if let Some(wall) = stats.wall_seconds {
        metrics::histogram!(PREP_WALL_SECONDS, "image" => image.clone(), "outcome" => outcome)
            .record(wall);
    }
    if let Some(peak) = stats.memory_peak_bytes {
        metrics::histogram!(PREP_MEMORY_PEAK_BYTES, "image" => image, "outcome" => outcome)
            .record(peak as f64);
    }
}

pub(crate) fn test_run_ended(outcome: &'static str, seconds: f64) {
    metrics::counter!(TEST_RUNS_TOTAL, "outcome" => outcome).increment(1);
    metrics::histogram!(TEST_RUN_SECONDS, "outcome" => outcome).record(seconds);
}

pub(crate) fn kernel_code_cleared(count: u64) {
    metrics::counter!(KERNEL_CODE_CLEARED_TOTAL).increment(count);
}

pub(crate) fn retention_succeeded(at: chrono::DateTime<chrono::Utc>) {
    metrics::gauge!(RETENTION_LAST_SUCCESS).set(at.timestamp() as f64);
}

pub(crate) fn kernel_upload(outcome: &'static str) {
    metrics::counter!(KERNEL_UPLOADS_TOTAL, "outcome" => outcome).increment(1);
}

pub(crate) fn profile_run_ended(
    run: &crate::profile::ProfileRun,
    outcome: &'static str,
    now: chrono::DateTime<chrono::Utc>,
) {
    metrics::counter!(
        PROFILE_RUNS_TOTAL,
        "kind" => run.kind.clone(),
        "trigger" => run.trigger.clone(),
        "outcome" => outcome
    )
    .increment(1);
    if matches!(
        outcome,
        "succeeded" | "failed" | "rate_limited" | "timed_out" | "no_upload"
    ) {
        let seconds = (now - run.started_at).num_milliseconds() as f64 / 1000.0;
        if seconds >= 0.0 {
            metrics::histogram!(PROFILE_RUN_SECONDS, "kind" => run.kind.clone()).record(seconds);
        }
    }
}

pub(crate) fn profile_data_request(outcome: &'static str) {
    metrics::counter!(PROFILE_DATA_REQUESTS_TOTAL, "outcome" => outcome).increment(1);
}

pub(crate) fn profile_next_run(ticker: &str, exchange_mic: &str, at: f64) {
    metrics::gauge!(
        PROFILE_NEXT_RUN_TIMESTAMP,
        "ticker" => ticker.to_owned(),
        "exchange_mic" => exchange_mic.to_owned()
    )
    .set(at);
}

pub(crate) fn profile_last_success(ticker: &str, exchange_mic: &str, kind: &str, at: f64) {
    metrics::gauge!(
        PROFILE_LAST_SUCCESS_TIMESTAMP,
        "ticker" => ticker.to_owned(),
        "exchange_mic" => exchange_mic.to_owned(),
        "kind" => kind.to_owned()
    )
    .set(at);
}

pub(crate) fn profile_event_trigger(result: &'static str) {
    metrics::counter!(PROFILE_EVENT_TRIGGERS_TOTAL, "result" => result).increment(1);
}

pub(crate) fn profile_dynamic_interval(seconds: i64) {
    metrics::gauge!(PROFILE_DYNAMIC_INTERVAL_SECONDS).set(seconds as f64);
}

pub(crate) fn rate_limited_run(kind: &'static str) {
    metrics::counter!(RATE_LIMITED_RUNS_TOTAL, "kind" => kind).increment(1);
}

pub(crate) fn prep_missed_rate_limited() {
    metrics::counter!(PREP_MISSED_RATE_LIMITED_TOTAL).increment(1);
}

pub(crate) fn claude_pause_started() {
    metrics::counter!(CLAUDE_PAUSES_TOTAL).increment(1);
}

pub(crate) fn claude_pause(paused: bool, until_timestamp: f64) {
    metrics::gauge!(CLAUDE_PAUSED).set(if paused { 1.0 } else { 0.0 });
    metrics::gauge!(CLAUDE_PAUSE_UNTIL_TIMESTAMP_SECONDS).set(until_timestamp);
}

pub(crate) fn profile_queue_depth(depth: i64) {
    metrics::gauge!(PROFILE_QUEUE_DEPTH).set(depth as f64);
}

pub(crate) fn profile_job_started() {
    metrics::counter!(PROFILE_JOBS_STARTED_TOTAL).increment(1);
}

pub(crate) fn profile_upload(outcome: &'static str) {
    metrics::counter!(PROFILE_UPLOADS_TOTAL, "outcome" => outcome).increment(1);
}

pub(crate) fn kernel_rejection(check: &'static str) {
    metrics::counter!(KERNEL_REJECTIONS_TOTAL, "check" => check).increment(1);
}

pub(crate) fn kernel_accepted(elapsed: Duration) {
    metrics::histogram!(KERNEL_ACCEPT_SECONDS).record(elapsed.as_secs_f64());
}

pub(crate) fn prep_job_started() {
    metrics::counter!(PREP_JOBS_STARTED_TOTAL).increment(1);
}

pub(crate) fn prep_job_finished(outcome: &'static str) {
    metrics::counter!(PREP_JOBS_FINISHED_TOTAL, "outcome" => outcome).increment(1);
}

pub(crate) fn prep_started() {
    metrics::counter!(PREP_STARTED_TOTAL).increment(1);
}

pub(crate) fn prep_run_ended(outcome: &'static str) {
    metrics::counter!(PREP_RUNS_TOTAL, "outcome" => outcome).increment(1);
}

pub(crate) fn prep_failed(reason: &'static str) {
    metrics::counter!(PREP_FAILED_TOTAL, "reason" => reason).increment(1);
}

pub(crate) fn next_report(seconds: f64) {
    metrics::gauge!(NEXT_REPORT_SECONDS).set(seconds);
}

pub(crate) fn note(outcome: &'static str) {
    metrics::counter!(NOTES_TOTAL, "outcome" => outcome).increment(1);
}

/// Histogram: seconds from consuming a release to its decision being handed on.
pub const RELEASE_TO_DECISION_SECONDS: &str = "analyst_release_to_decision_seconds";
/// Histogram: seconds from MFN publishing a release to its decision being handed on.
/// Includes MFN's and `nordic-live`'s delay: for dashboards, not alerts.
pub const PUBLISH_TO_DECISION_SECONDS: &str = "analyst_publish_to_decision_seconds";
/// Counter: release events, labelled `outcome` (`decided`, `duplicate`, `ignored_<reason>`).
pub const RELEASE_EVENTS_TOTAL: &str = "analyst_release_events_total";
/// Counter: decisions recorded, labelled `decision`.
pub const DECISIONS_TOTAL: &str = "analyst_decisions_total";
/// Counter: retried attempts to write a decision or to emit it, labelled `step`.
pub const DECISION_RETRIES_TOTAL: &str = "analyst_decision_retries_total";

/// Bucket bounds (seconds) for [`RELEASE_TO_DECISION_SECONDS`]: 100 µs to 5 s.
pub const RELEASE_BUCKETS: &[f64] = &[
    1e-4, 2e-4, 5e-4, 1e-3, 2e-3, 5e-3, 1e-2, 2e-2, 5e-2, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
];
/// Bucket bounds (seconds) for [`PUBLISH_TO_DECISION_SECONDS`]: 0.5 s to 30 min.
pub const PUBLISH_BUCKETS: &[f64] = &[0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 300.0, 900.0, 1800.0];

/// Describes the order path's metrics (NEX-351).
pub fn describe_orders() {
    metrics::describe_counter!(
        ORDER_EVENTS_TOTAL,
        "special.events messages seen by the order path, by outcome"
    );
    metrics::describe_counter!(
        ORDER_DECISIONS_TOTAL,
        "Order decisions stored, by decision and reason"
    );
    metrics::describe_counter!(
        ORDER_VALUES_TOTAL,
        "Order announcements decided, by whether the parser read their value"
    );
    for read in ["yes", "no", "upgraded"] {
        metrics::counter!(ORDER_VALUES_TOTAL, "read" => read).absolute(0);
    }
    for (decision, reason) in ORDER_DECISION_REASONS {
        metrics::counter!(ORDER_DECISIONS_TOTAL, "decision" => decision, "reason" => reason)
            .absolute(0);
    }
    metrics::describe_histogram!(
        ORDER_PUBLISH_TO_DECISION_SECONDS,
        "Seconds from MFN publishing an order announcement to its decision"
    );
    metrics::describe_histogram!(
        ORDER_RECEIPT_TO_ENTRY_SECONDS,
        "Seconds from consuming an order announcement to its entry quote being read (in session, healthy stream)"
    );
    metrics::describe_counter!(
        ORDER_TRADES_TOTAL,
        "Simulated trades of order announcements, by status and shadow"
    );
}

pub(crate) fn order_event(outcome: &str) {
    metrics::counter!(ORDER_EVENTS_TOTAL, "outcome" => outcome.to_owned()).increment(1);
}

pub(crate) fn order_value(read: bool) {
    metrics::counter!(ORDER_VALUES_TOTAL, "read" => if read { "yes" } else { "no" }).increment(1);
}

pub(crate) fn order_value_upgraded() {
    metrics::counter!(ORDER_VALUES_TOTAL, "read" => "upgraded").increment(1);
}

pub(crate) fn order_decision(decision: &'static str, reason: &str) {
    metrics::counter!(ORDER_DECISIONS_TOTAL, "decision" => decision, "reason" => reason.to_owned())
        .increment(1);
}

pub(crate) fn order_publish_to_decision(seconds: f64) {
    metrics::histogram!(ORDER_PUBLISH_TO_DECISION_SECONDS).record(seconds.max(0.0));
}

pub(crate) fn order_receipt_to_entry(elapsed: Duration) {
    metrics::histogram!(ORDER_RECEIPT_TO_ENTRY_SECONDS).record(elapsed.as_secs_f64());
}

/// Describes the release path's metrics.
pub fn describe_releases() {
    metrics::describe_histogram!(
        RELEASE_TO_DECISION_SECONDS,
        "Seconds from consuming a release to its decision being handed on"
    );
    metrics::describe_histogram!(
        PUBLISH_TO_DECISION_SECONDS,
        "Seconds from MFN publishing a release to its decision being handed on"
    );
    metrics::describe_counter!(RELEASE_EVENTS_TOTAL, "Release events by outcome");
    metrics::describe_counter!(DECISIONS_TOTAL, "Decisions recorded by decision");
    metrics::describe_counter!(
        DECISION_RETRIES_TOTAL,
        "Retried attempts to write or emit a decision, by step"
    );
}

pub(crate) fn release_event(outcome: &str) {
    metrics::counter!(RELEASE_EVENTS_TOTAL, "outcome" => outcome.to_owned()).increment(1);
}

pub(crate) fn decision(decision: &'static str) {
    metrics::counter!(DECISIONS_TOTAL, "decision" => decision).increment(1);
}

pub(crate) fn decision_retry(step: &'static str) {
    metrics::counter!(DECISION_RETRIES_TOTAL, "step" => step).increment(1);
}

pub(crate) fn release_to_decision(elapsed: Duration) {
    metrics::histogram!(RELEASE_TO_DECISION_SECONDS).record(elapsed.as_secs_f64());
}

pub(crate) fn publish_to_decision(seconds: f64) {
    metrics::histogram!(PUBLISH_TO_DECISION_SECONDS).record(seconds.max(0.0));
}

/// Seconds from a decision to its entry quote, for decisions taken in session.
pub const ENTRY_DELAY_SECONDS: &str = "analyst_entry_delay_seconds";
/// Seconds a scheduled quote was fetched after its target.
pub const QUOTE_LATENESS_SECONDS: &str = "analyst_quote_lateness_seconds";
/// Simulated trades by final status and shadow flag.
pub const SIM_TRADES_TOTAL: &str = "analyst_sim_trades_total";
/// Prices taken or sought, by source, purpose and outcome.
pub const QUOTES_TOTAL: &str = "analyst_quotes_total";
/// Seconds between Saxo's timestamp of a quote and the moment it was taken.
pub const QUOTE_AGE_SECONDS: &str = "analyst_quote_age_seconds";
/// Bucket bounds (seconds) for [`QUOTE_AGE_SECONDS`]: 10 ms to 8 hours (a streamed
/// quote of a thin share can be hours old and still current).
pub const QUOTE_AGE_BUCKETS: &[f64] = &[
    0.01, 0.1, 0.5, 1.0, 5.0, 30.0, 60.0, 300.0, 900.0, 1800.0, 3600.0, 7200.0, 14400.0, 28800.0,
];

/// Bucket bounds (seconds) for [`ENTRY_DELAY_SECONDS`]: 1 ms to 5 min.
pub const ENTRY_DELAY_BUCKETS: &[f64] = &[
    1e-3, 5e-3, 1e-2, 5e-2, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 300.0,
];
/// Bucket bounds (seconds) for [`QUOTE_LATENESS_SECONDS`]: 1 ms to 30 s.
pub const LATENESS_BUCKETS: &[f64] = &[1e-3, 5e-3, 1e-2, 5e-2, 0.1, 0.5, 1.0, 2.0, 5.0, 30.0];

/// Describes the simulated trades' metrics.
pub fn describe_trades() {
    metrics::describe_histogram!(
        ENTRY_DELAY_SECONDS,
        "Seconds from a decision taken in session to its accepted entry quote"
    );
    metrics::describe_histogram!(
        QUOTE_LATENESS_SECONDS,
        "Seconds a scheduled quote was fetched after its target"
    );
    metrics::describe_counter!(SIM_TRADES_TOTAL, "Simulated trades by status and shadow");
    metrics::describe_counter!(
        QUOTES_TOTAL,
        "Prices taken or sought by source (stream, request), purpose and outcome"
    );
    metrics::describe_histogram!(
        QUOTE_AGE_SECONDS,
        "Seconds between Saxo's timestamp of a quote and the moment it was taken, by source"
    );
    metrics::describe_gauge!(
        QUOTE_STREAM_CONNECTED,
        "1 while the quote stream is connected and healthy"
    );
    metrics::describe_counter!(
        QUOTE_STREAM_RECONNECTS_TOTAL,
        "Attempts to reconnect the quote stream"
    );
    metrics::describe_gauge!(WATCHED_INSTRUMENTS, "Instruments on the watch list");
}

/// Records the delay from a decision taken in session to its entry quote.
pub fn entry_delay(elapsed: Duration) {
    metrics::histogram!(ENTRY_DELAY_SECONDS).record(elapsed.as_secs_f64());
}

/// Records how late a scheduled quote was fetched.
pub fn quote_lateness(seconds: f64) {
    metrics::histogram!(QUOTE_LATENESS_SECONDS).record(seconds.max(0.0));
}

/// Counts a simulated trade that reached `status`.
pub fn sim_trade(status: &'static str, shadow: bool) {
    metrics::counter!(SIM_TRADES_TOTAL, "status" => status, "shadow" => shadow.to_string())
        .increment(1);
}

/// Counts a price taken or sought: `source` is `stream` or `request`, `purpose`
/// `entry`, `exit` or `observation`, and `outcome` how it went (`ok`, `accepted`,
/// `rejected`, `too_old`, `not_tradable`, `no_quote`, or a request error).
pub fn quote(source: &'static str, purpose: &'static str, outcome: &'static str) {
    metrics::counter!(QUOTES_TOTAL, "source" => source, "purpose" => purpose, "outcome" => outcome)
        .increment(1);
}

/// Records the age of a quote (now minus Saxo's timestamp) when it was taken.
pub fn quote_age(source: &'static str, seconds: f64) {
    metrics::histogram!(QUOTE_AGE_SECONDS, "source" => source).record(seconds.max(0.0));
}

/// Counter: quotes whose Saxo timestamp was ahead of the analyst's clock (the
/// age was clamped to 0).
pub const QUOTE_CLOCK_SKEW_TOTAL: &str = "analyst_quote_clock_skew_total";

/// Counts a quote stamped in the future by Saxo.
pub fn quote_clock_skew(source: &'static str) {
    metrics::counter!(QUOTE_CLOCK_SKEW_TOTAL, "source" => source).increment(1);
}

/// Gauge: instruments on the watch list.
pub const WATCHED_INSTRUMENTS: &str = "analyst_watched_instruments";

/// Sets the number of watched instruments.
pub fn watched_instruments(count: usize) {
    metrics::gauge!(WATCHED_INSTRUMENTS).set(count as f64);
}

/// Gauge: 1 while the quote stream is healthy.
pub const QUOTE_STREAM_CONNECTED: &str = "analyst_quote_stream_connected";
/// Counter: attempts to reconnect the quote stream.
pub const QUOTE_STREAM_RECONNECTS_TOTAL: &str = "analyst_quote_stream_reconnects_total";

/// Sets the stream health gauge.
pub fn quote_stream_connected(healthy: bool) {
    metrics::gauge!(QUOTE_STREAM_CONNECTED).set(if healthy { 1.0 } else { 0.0 });
}

/// Counts one reconnect attempt.
pub fn quote_stream_reconnect() {
    metrics::counter!(QUOTE_STREAM_RECONNECTS_TOTAL).increment(1);
}

pub(crate) fn order_companies(counts: &std::collections::BTreeMap<&'static str, usize>) {
    for state in crate::orders::limits::CompanyState::ALL {
        let count = counts.get(state.as_str()).copied().unwrap_or(0);
        metrics::gauge!(ORDER_COMPANIES, "state" => state.as_str()).set(count as f64);
    }
}

pub(crate) fn order_limit_checked(outcome: &'static str) {
    metrics::counter!(ORDER_LIMIT_CHECKS_TOTAL, "outcome" => outcome).increment(1);
}

pub(crate) fn order_limits_reload_failed() {
    metrics::counter!(ORDER_LIMITS_RELOAD_FAILURES_TOTAL).increment(1);
}

pub(crate) fn order_limits_reloaded(at: chrono::DateTime<chrono::Utc>, active: usize) {
    metrics::gauge!(ORDER_LIMITS_LAST_RELOAD).set(at.timestamp() as f64);
    metrics::gauge!(ORDER_LIMITS_ACTIVE).set(active as f64);
}

pub(crate) fn order_limit_run_ended(
    run: &crate::orders::runs::OrderRun,
    outcome: &'static str,
    now: chrono::DateTime<chrono::Utc>,
) {
    metrics::counter!(
        ORDER_LIMIT_RUNS_TOTAL,
        "trigger" => run.trigger.clone(),
        "outcome" => outcome
    )
    .increment(1);
    let seconds = (now - run.started_at).num_milliseconds() as f64 / 1000.0;
    if seconds >= 0.0 && outcome != "launch_failed" {
        metrics::histogram!(ORDER_LIMIT_RUN_SECONDS, "outcome" => outcome).record(seconds);
    }
}

pub(crate) fn order_limit_runs_cancelled(count: usize) {
    metrics::counter!(ORDER_LIMIT_RUNS_CANCELLED_TOTAL).increment(count as u64);
}

pub(crate) fn order_limit_job_started() {
    metrics::counter!(ORDER_LIMIT_JOBS_STARTED_TOTAL).increment(1);
}

pub(crate) fn order_limit_queue_depth(depth: i64) {
    metrics::gauge!(ORDER_LIMIT_QUEUE_DEPTH).set(depth as f64);
}

pub(crate) fn order_limit_upload(outcome: &'static str) {
    metrics::counter!(ORDER_LIMIT_UPLOADS_TOTAL, "outcome" => outcome).increment(1);
}

static ORDER_LIMIT_WATCHED_PAIRS: std::sync::Mutex<std::collections::BTreeSet<(String, String)>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Publishes the last successful order-limit run of every enabled company
/// without an override, and sets [`ORDER_LIMIT_WATCHED`] to 0 for a company
/// that left that set.
pub(crate) fn order_limit_last_success(rows: &[(String, String, chrono::DateTime<chrono::Utc>)]) {
    let now: std::collections::BTreeSet<(String, String)> = rows
        .iter()
        .map(|(ticker, mic, _)| (ticker.clone(), mic.clone()))
        .collect();
    for (ticker, mic, at) in rows {
        let labels = [("ticker", ticker.clone()), ("exchange_mic", mic.clone())];
        metrics::gauge!(ORDER_LIMIT_LAST_SUCCESS, &labels).set(at.timestamp() as f64);
        metrics::gauge!(ORDER_LIMIT_WATCHED, &labels).set(1.0);
    }
    let mut watched = ORDER_LIMIT_WATCHED_PAIRS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (ticker, mic) in watched.difference(&now) {
        let labels = [("ticker", ticker.clone()), ("exchange_mic", mic.clone())];
        metrics::gauge!(ORDER_LIMIT_WATCHED, &labels).set(0.0);
    }
    *watched = now;
}

pub(crate) fn order_trade(status: &'static str, shadow: bool) {
    metrics::counter!(ORDER_TRADES_TOTAL, "status" => status, "shadow" => shadow.to_string())
        .increment(1);
}
