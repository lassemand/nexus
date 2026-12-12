use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use thiserror::Error;
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::clock::Clock;
use crate::config::{Config, PREP_RETRY_BACKOFF};
use crate::metrics;
use crate::pause::{Admission, ClaudePause, JobKind};
use crate::schedule::{match_reports, SignalSchedule};
use crate::store::{ClosedRun, NewKernel, Note, PrepRun, RunRecord, Store, Target};
use crate::testrun::TestRuns;
use crate::types::{ScheduledReport, TargetStatus};

const LOOK_AHEAD_EXTRA: Duration = Duration::days(7);

/// What a launcher needs to start a preparation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepRequest {
    /// The report to prepare a kernel for.
    pub target: Target,
    /// The run that tracks this preparation.
    pub run_id: i64,
    /// Which attempt of the cycle this is, from 1.
    pub attempt: i32,
    /// The notes the kernel must take into account.
    pub notes: Vec<Note>,
    /// When the run started: the `prep_runs.started_at` the acceptance check
    /// uses as the cutoff for the kernel's expectations. For a test run it is
    /// the test cutoff: the launcher builds the input as of that instant.
    pub started_at: DateTime<Utc>,
    /// Set for a test run, whose Job runs in test mode.
    pub test: Option<TestMode>,
}

/// What makes a preparation a test run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestMode {
    /// The test run.
    pub test_run_id: i64,
    /// Nothing published after this may be used.
    pub cutoff: DateTime<Utc>,
}

/// What a launcher records about the Job it started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchInfo {
    /// The Kubernetes Job's name.
    pub job_name: Option<String>,
    /// The hash of the token the Job uploads its kernel with.
    pub upload_token_hash: Option<String>,
    /// The prep image the Job runs.
    pub image: Option<String>,
}

/// A preparation could not be started.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct LaunchError(pub String);

/// Starts the preparation of a kernel for a report. The scheduler decides
/// when; the launcher decides how.
#[async_trait]
pub trait PrepLauncher: Send + Sync {
    /// Starts a preparation. It returns once the preparation has started, not
    /// when it is done; the outcome is reported through
    /// [`Scheduler::finish_run`].
    async fn launch(&self, request: &PrepRequest) -> Result<LaunchInfo, LaunchError>;
}

/// A launcher that starts nothing: it logs the request and reports that it
/// could not start, so no preparation is left running with nobody to finish it.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopLauncher;

#[async_trait]
impl PrepLauncher for NoopLauncher {
    async fn launch(&self, request: &PrepRequest) -> Result<LaunchInfo, LaunchError> {
        info!(
            target_id = request.target.id,
            ticker = %request.target.ticker,
            exchange_mic = %request.target.exchange_mic,
            attempt = request.attempt,
            notes = request.notes.len(),
            "no launcher is configured: a preparation is due and was not started"
        );
        Err(LaunchError("no launcher configured".to_owned()))
    }
}

/// How a preparation run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunResult {
    /// A kernel was accepted.
    Succeeded,
    /// The Job failed.
    Failed,
    /// The Job ran out of time.
    TimedOut,
    /// The kernel it uploaded was rejected.
    Rejected,
    /// The Job failed because Claude Code hit a usage or rate limit. Stored as
    /// `failed` with `failure_reason = 'rate_limited'`, retried like a failure.
    RateLimited,
}

impl RunResult {
    /// The outcome as stored in `prep_runs.outcome`.
    pub fn outcome(self) -> &'static str {
        match self {
            RunResult::Succeeded => "succeeded",
            RunResult::Failed | RunResult::RateLimited => "failed",
            RunResult::TimedOut => "timed_out",
            RunResult::Rejected => "rejected",
        }
    }

    /// The outcome as the metrics count it: `rate_limited` apart from other
    /// failures.
    pub fn reason(self) -> &'static str {
        match self {
            RunResult::Succeeded => "succeeded",
            RunResult::Failed => "failed",
            RunResult::TimedOut => "timed_out",
            RunResult::Rejected => "rejected",
            RunResult::RateLimited => "rate_limited",
        }
    }
}

/// What the scheduler does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerConfig {
    /// How long before a report its preparation starts.
    pub prep_lead: std::time::Duration,
    /// A preparation that cannot finish this long before the report is not started.
    pub prep_min_lead: std::time::Duration,
    /// The most preparations running at once.
    pub prep_max_concurrent: u32,
    /// The most preparations started for one report in one cycle.
    pub prep_max_attempts: u32,
    /// How often the schedule is read.
    pub tick: std::time::Duration,
}

impl From<&Config> for SchedulerConfig {
    fn from(config: &Config) -> SchedulerConfig {
        SchedulerConfig {
            prep_lead: config.prep_lead,
            prep_min_lead: config.prep_min_lead,
            prep_max_concurrent: config.prep_max_concurrent,
            prep_max_attempts: config.prep_max_attempts,
            tick: config.scheduler_tick,
        }
    }
}

/// The scheduler failed to read or write a database.
#[derive(Debug, Error)]
pub enum SchedulerError {
    /// A query failed.
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    /// A stored value is not one the code knows.
    #[error("{0}")]
    Data(String),
    /// The run is unknown or was already finished.
    #[error("run {0} is not running")]
    NotRunning(i64),
}

/// What one scheduler pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    /// Targets created for newly scheduled reports.
    pub created: u32,
    /// Targets whose date, time, period or source row changed.
    pub updated: u32,
    /// Ready targets sent back to be prepared again.
    pub reprepared: u32,
    /// Failed targets given one more attempt.
    pub retried: u32,
    /// Targets cancelled because their report left the schedule.
    pub cancelled: u32,
    /// Preparations started.
    pub started: u32,
    /// Preparations whose launch failed.
    pub launch_failed: u32,
    /// Updates skipped because they would duplicate another target.
    pub conflicts: u32,
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .is_some_and(|code| code == "23505")
}

fn lead(duration: std::time::Duration) -> Duration {
    Duration::from_std(duration).unwrap_or(Duration::MAX)
}

/// Decides, per upcoming report, when to start preparing a kernel and starts it.
pub struct Scheduler {
    store: Store,
    signal: SignalSchedule,
    config: SchedulerConfig,
    clock: Arc<dyn Clock>,
    launcher: Arc<dyn PrepLauncher>,
    pass_lock: tokio::sync::Mutex<()>,
    after_pass: Option<Arc<Notify>>,
    tests: Option<Arc<TestRuns>>,
    pause: Option<Arc<ClaudePause>>,
}

impl Scheduler {
    /// Builds a scheduler over the analyst's database, signal's schedule, a
    /// clock and a launcher.
    pub fn new(
        store: Store,
        signal: SignalSchedule,
        config: SchedulerConfig,
        clock: Arc<dyn Clock>,
        launcher: Arc<dyn PrepLauncher>,
    ) -> Scheduler {
        Scheduler {
            store,
            signal,
            config,
            clock,
            launcher,
            pass_lock: tokio::sync::Mutex::new(()),
            after_pass: None,
            tests: None,
            pause: None,
        }
    }

    /// Makes the scheduler start no preparation while the Claude Jobs are paused.
    pub fn with_pause(mut self, pause: Arc<ClaudePause>) -> Scheduler {
        self.pause = Some(pause);
        self
    }

    /// The shared pause of the Claude Jobs, when the scheduler has one.
    pub fn pause(&self) -> Option<&Arc<ClaudePause>> {
        self.pause.as_ref()
    }

    /// Hands the end of every test run's preparation to `tests`: such a run
    /// has no report target, so none of the target logic applies to it.
    pub fn with_test_runs(mut self, tests: Arc<TestRuns>) -> Scheduler {
        self.tests = Some(tests);
        self
    }

    /// The test run `run_id` prepares, when it prepares one. Without a
    /// [`TestRuns`] such a run is unknown here: it is not running.
    async fn test_run_of(
        &self,
        run_id: i64,
    ) -> Result<Option<(i64, Arc<TestRuns>)>, SchedulerError> {
        let Some(test_run_id) = self.store.test_run_of_prep_run(run_id).await? else {
            return Ok(None);
        };
        match &self.tests {
            Some(tests) => Ok(Some((test_run_id, Arc::clone(tests)))),
            None => Err(SchedulerError::NotRunning(run_id)),
        }
    }

    /// Notifies `notify` after every pass, which is when report targets change.
    pub fn with_pass_notify(mut self, notify: Arc<Notify>) -> Scheduler {
        self.after_pass = Some(notify);
        self
    }

    /// One pass: follow signal's schedule, prepare again what notes and date
    /// moves made stale, start what is due, publish the metrics. Passes never
    /// overlap.
    pub async fn pass(&self) -> Result<PassReport, SchedulerError> {
        let _guard = self.pass_lock.lock().await;
        let now = self.clock.now();
        let mut report = PassReport::default();
        self.reconcile(now, &mut report).await?;
        self.reprepare_on_notes(now, &mut report).await?;
        self.start_due(now, &mut report).await?;
        self.publish_metrics(now).await?;
        if let Some(pause) = &self.pause {
            pause.publish().await?;
        }
        if let Some(notify) = &self.after_pass {
            notify.notify_one();
        }
        Ok(report)
    }

    /// Runs passes every tick, and right away when `wake` is notified, until
    /// `shutdown` completes. A failed pass is logged and the loop goes on.
    pub async fn run(&self, wake: Arc<Notify>, shutdown: impl Future<Output = ()>) {
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            match self.pass().await {
                Ok(report) => debug!(?report, "scheduler pass"),
                Err(error) => warn!(%error, "scheduler pass failed"),
            }
            tokio::select! {
                () = &mut shutdown => return,
                () = wake.notified() => {}
                () = tokio::time::sleep(self.config.tick) => {}
            }
        }
    }

    async fn reconcile(
        &self,
        now: DateTime<Utc>,
        report: &mut PassReport,
    ) -> Result<(), SchedulerError> {
        let prep_lead = lead(self.config.prep_lead);
        let horizon = now + prep_lead + LOOK_AHEAD_EXTRA;
        let from = (now - Duration::days(1)).date_naive();
        let to = (horizon + Duration::days(1)).date_naive();
        let reports = self.signal.upcoming(from, to).await?;
        let targets = self.store.active_targets().await?;
        let matching = match_reports(&targets, &reports);
        for &(ti, ri) in &matching.pairs {
            self.follow(&targets[ti], &reports[ri], now, report).await?;
        }
        for &ri in &matching.new_reports {
            let new = &reports[ri];
            if new.expected_at <= now || new.expected_at > horizon {
                continue;
            }
            match self
                .store
                .insert_target(new, new.expected_at - prep_lead, now)
                .await
            {
                Ok(Some(id)) => {
                    report.created += 1;
                    info!(target_id = id, ticker = %new.ticker, exchange_mic = %new.exchange_mic, expected_at = %new.expected_at, "report target created");
                }
                Ok(None) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let unmatched: Vec<&Target> = matching
            .missing_targets
            .iter()
            .map(|&ti| &targets[ti])
            .collect();
        if unmatched.is_empty() {
            return Ok(());
        }
        let ids: Vec<i64> = unmatched.iter().map(|t| t.signal_event_id).collect();
        let still_scheduled: HashMap<i64, ScheduledReport> = self
            .signal
            .by_ids(&ids)
            .await?
            .into_iter()
            .map(|r| (r.signal_event_id, r))
            .collect();
        for target in unmatched {
            match still_scheduled.get(&target.signal_event_id) {
                Some(row) => self.follow(target, row, now, report).await?,
                None => {
                    let open = matches!(
                        target.status(),
                        Ok(TargetStatus::Waiting | TargetStatus::Preparing)
                    );
                    if open && self.store.cancel_target(target.id, now).await? {
                        report.cancelled += 1;
                        info!(target_id = target.id, ticker = %target.ticker, "report left the schedule: target cancelled");
                    }
                }
            }
        }
        Ok(())
    }

    async fn follow(
        &self,
        target: &Target,
        row: &ScheduledReport,
        now: DateTime<Utc>,
        report: &mut PassReport,
    ) -> Result<(), SchedulerError> {
        let period = row
            .fiscal_period
            .clone()
            .or_else(|| target.fiscal_period.clone());
        let unchanged = target.expected_at == row.expected_at
            && target.expected_date == row.expected_date
            && target.expected_time_known == row.expected_time_known
            && target.fiscal_period == period
            && target.signal_event_id == row.signal_event_id;
        if unchanged {
            return Ok(());
        }
        let prep_lead = lead(self.config.prep_lead);
        let status = target.status().map_err(SchedulerError::Data)?;
        let moved_much_later = status == TargetStatus::Ready
            && target
                .prepared_for_at
                .is_some_and(|prepared| row.expected_at - prepared > prep_lead);
        let mut updated = row.clone();
        updated.fiscal_period = period;
        match self
            .store
            .update_schedule(
                target.id,
                &updated,
                row.expected_at - prep_lead,
                moved_much_later,
                now,
            )
            .await
        {
            Ok(()) => {
                report.updated += 1;
                if moved_much_later {
                    report.reprepared += 1;
                }
                info!(target_id = target.id, ticker = %target.ticker, from = %target.expected_at, to = %row.expected_at, moved_much_later, "report target follows its new schedule");
                Ok(())
            }
            Err(error) if is_unique_violation(&error) => {
                report.conflicts += 1;
                warn!(
                    target_id = target.id,
                    "schedule change would duplicate another target, skipped"
                );
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn reprepare_on_notes(
        &self,
        now: DateTime<Utc>,
        report: &mut PassReport,
    ) -> Result<(), SchedulerError> {
        let min_lead = lead(self.config.prep_min_lead);
        for target in self.store.active_targets().await? {
            if target.expected_at - now < min_lead {
                continue;
            }
            match target.status().map_err(SchedulerError::Data)? {
                TargetStatus::Ready => {
                    let Some(kernel) = self.store.accepted_kernel(target.id).await? else {
                        continue;
                    };
                    let notes = self.store.notes_for(&target).await?;
                    if notes
                        .iter()
                        .any(|note| note.received_at > kernel.created_at)
                    {
                        self.store
                            .set_target_state(
                                target.id,
                                TargetStatus::Waiting,
                                None,
                                true,
                                None,
                                now,
                            )
                            .await?;
                        self.store.pull_due_forward(target.id, now).await?;
                        report.reprepared += 1;
                        info!(target_id = target.id, ticker = %target.ticker, kernel_version = kernel.version, "a note arrived after the accepted kernel: preparing again");
                    }
                }
                TargetStatus::Failed => {
                    let finished = self.store.last_run_finished(target.id).await?;
                    let notes = self.store.notes_for(&target).await?;
                    if notes
                        .iter()
                        .any(|note| finished.is_none_or(|at| note.received_at > at))
                    {
                        let max = i32::try_from(self.config.prep_max_attempts).unwrap_or(i32::MAX);
                        self.store
                            .give_one_more_attempt(target.id, max, now)
                            .await?;
                        report.retried += 1;
                        info!(target_id = target.id, ticker = %target.ticker, "a note arrived for a failed target: one more attempt");
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn start_due(
        &self,
        now: DateTime<Utc>,
        report: &mut PassReport,
    ) -> Result<(), SchedulerError> {
        let running = self.store.preparing_count().await?;
        let free = i64::from(self.config.prep_max_concurrent) - running;
        if free <= 0 {
            return Ok(());
        }
        let min_lead_secs = self.config.prep_min_lead.as_secs_f64();
        for target in self.store.due_targets(now, min_lead_secs, free).await? {
            if let Some(pause) = &self.pause {
                match pause.admit(JobKind::Preparation).await? {
                    Admission::Admitted => {}
                    held => {
                        debug!(?held, "preparations are held back: Claude Jobs are paused");
                        break;
                    }
                }
            }
            let Some(run) = self.store.start_preparation(target.id, now).await? else {
                self.release_pause().await;
                continue;
            };
            let notes = self.store.notes_for(&target).await?;
            let request = PrepRequest {
                target,
                run_id: run.id,
                attempt: run.attempt,
                notes,
                started_at: now,
                test: None,
            };
            metrics::prep_started();
            match self.launcher.launch(&request).await {
                Ok(info) => {
                    self.store
                        .set_run_launch(
                            run.id,
                            info.job_name.as_deref(),
                            info.upload_token_hash.as_deref(),
                            info.image.as_deref(),
                        )
                        .await?;
                    report.started += 1;
                    info!(target_id = request.target.id, run_id = run.id, attempt = run.attempt, ticker = %request.target.ticker, "preparation started");
                }
                Err(error) => {
                    report.launch_failed += 1;
                    warn!(target_id = request.target.id, run_id = run.id, %error, "preparation could not be started");
                    self.store
                        .close_run(run.id, "failed", Some(&error.0), now)
                        .await?;
                    metrics::prep_run_ended("launch");
                    self.release_pause().await;
                    self.fail(&run, "launch", now, None).await?;
                }
            }
        }
        Ok(())
    }

    /// Records how a preparation run ended and moves its target on: a success
    /// makes it `ready`; a failure retries after a backoff while attempts and
    /// time allow, then gives up.
    pub async fn finish_run(
        &self,
        run_id: i64,
        result: RunResult,
        detail: Option<&str>,
    ) -> Result<(), SchedulerError> {
        if let Some((test_run_id, tests)) = self.test_run_of(run_id).await? {
            return tests.finish_run(test_run_id, run_id, result, detail).await;
        }
        let _guard = self.pass_lock.lock().await;
        let now = self.clock.now();
        let run = self
            .store
            .run(run_id)
            .await?
            .ok_or(SchedulerError::NotRunning(run_id))?;
        if !self
            .store
            .close_run(run_id, result.outcome(), detail, now)
            .await?
        {
            return Err(SchedulerError::NotRunning(run_id));
        }
        self.after_close(&run, result, None, now).await
    }

    /// Ends a run that reported on itself without a kernel (an abort): the run
    /// closes with `record` stored in one transaction, then the target moves on
    /// as in [`Scheduler::finish_run`]. Holds the lock every run change takes.
    pub async fn finish_recorded(
        &self,
        run_id: i64,
        result: RunResult,
        detail: Option<&str>,
        record: &RunRecord,
    ) -> Result<ClosedRun, SchedulerError> {
        self.finish_with_kernel(run_id, result, detail, record, None)
            .await
    }

    /// Ends a run with its uploaded kernel: the kernel row, the run's stats and
    /// transcript, and the run's close are stored in one transaction (nothing
    /// is stored when the run is no longer running), then the target moves on
    /// as in [`Scheduler::finish_run`]. Once the transaction has committed the
    /// stored row is returned even if moving the target on fails (that is
    /// logged), so the caller serves the kernel that is stored. Holds the lock
    /// every run change takes.
    pub async fn finish_upload(
        &self,
        run_id: i64,
        result: RunResult,
        detail: Option<&str>,
        kernel: &NewKernel,
        record: &RunRecord,
    ) -> Result<ClosedRun, SchedulerError> {
        self.finish_with_kernel(run_id, result, detail, record, Some(kernel))
            .await
    }

    async fn finish_with_kernel(
        &self,
        run_id: i64,
        result: RunResult,
        detail: Option<&str>,
        record: &RunRecord,
        kernel: Option<&NewKernel>,
    ) -> Result<ClosedRun, SchedulerError> {
        if let Some((test_run_id, tests)) = self.test_run_of(run_id).await? {
            return match kernel {
                Some(kernel) => {
                    tests
                        .finish_upload(test_run_id, run_id, result, detail, kernel, record)
                        .await
                }
                None => {
                    tests
                        .finish_recorded(test_run_id, run_id, result, detail, record)
                        .await
                }
            };
        }
        let _guard = self.pass_lock.lock().await;
        let now = self.clock.now();
        let run = self
            .store
            .run(run_id)
            .await?
            .filter(|run| run.outcome == "running")
            .ok_or(SchedulerError::NotRunning(run_id))?;
        let closed = self
            .store
            .close_run_recorded(run_id, result.outcome(), detail, now, record, kernel)
            .await?
            .ok_or(SchedulerError::NotRunning(run_id))?;
        if let Err(error) = self
            .after_close(&run, result, record.rate_limit_resets_at, now)
            .await
        {
            warn!(run_id, target_id = run.target_id, %error, "the run is closed and stored, but the target could not be moved on");
        }
        Ok(closed)
    }

    async fn release_pause(&self) {
        if let Some(pause) = &self.pause {
            if let Err(error) = pause.release().await {
                warn!(%error, "cannot release the Claude probe slot");
            }
        }
    }

    async fn after_close(
        &self,
        run: &PrepRun,
        result: RunResult,
        resets_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Result<(), SchedulerError> {
        metrics::prep_run_ended(result.reason());
        let mut paused_until = None;
        if let Some(pause) = &self.pause {
            match result {
                RunResult::RateLimited => {
                    let started_at = self.store.prep_run_started_at(run.id).await?;
                    paused_until = Some(
                        pause
                            .rate_limited(JobKind::Preparation, run.id, started_at, resets_at)
                            .await?,
                    );
                }
                RunResult::Succeeded | RunResult::Rejected => pause.resolved().await?,
                RunResult::Failed | RunResult::TimedOut => {
                    let started_at = self.store.prep_run_started_at(run.id).await?;
                    pause.release_run(started_at).await?
                }
            }
        }
        match result {
            RunResult::Succeeded => {
                self.store
                    .set_target_state(
                        run.target_id,
                        TargetStatus::Ready,
                        None,
                        true,
                        Some(run.prepared_for_at),
                        now,
                    )
                    .await?;
                Ok(())
            }
            other => self.fail(run, other.reason(), now, paused_until).await,
        }
    }

    /// Closes a run whose agent found that its report was already published:
    /// the run fails with `detail` (and `record` is stored) and the target is
    /// cancelled, not retried.
    pub async fn cancel_released(
        &self,
        run_id: i64,
        detail: &str,
        record: &RunRecord,
    ) -> Result<ClosedRun, SchedulerError> {
        if let Some((test_run_id, tests)) = self.test_run_of(run_id).await? {
            return tests
                .finish_recorded(test_run_id, run_id, RunResult::Failed, Some(detail), record)
                .await;
        }
        let _guard = self.pass_lock.lock().await;
        let run = self
            .store
            .run(run_id)
            .await?
            .filter(|run| run.outcome == "running")
            .ok_or(SchedulerError::NotRunning(run_id))?;
        let now = self.clock.now();
        let closed = self
            .store
            .close_run_recorded(run_id, "failed", Some(detail), now, record, None)
            .await?
            .ok_or(SchedulerError::NotRunning(run_id))?;
        metrics::prep_run_ended("already_released");
        if let Some(pause) = &self.pause {
            match self.store.prep_run_started_at(run.id).await {
                Ok(started_at) => {
                    if let Err(error) = pause.release_run(started_at).await {
                        warn!(%error, "cannot release the Claude probe slot");
                    }
                }
                Err(error) => warn!(%error, "cannot read the run's start"),
            }
        }
        if self.store.cancel_target(run.target_id, now).await? {
            info!(
                target_id = run.target_id,
                run_id, "the report was already released: target cancelled"
            );
        }
        Ok(closed)
    }

    async fn fail(
        &self,
        run: &PrepRun,
        reason: &'static str,
        now: DateTime<Utc>,
        paused_until: Option<DateTime<Utc>>,
    ) -> Result<(), SchedulerError> {
        metrics::prep_failed(reason);
        let Some(target) = self.store.target(run.target_id).await? else {
            return Ok(());
        };
        if target.status().map_err(SchedulerError::Data)? != TargetStatus::Preparing {
            return Ok(());
        }
        let retry_at = paused_until.unwrap_or(now + lead(PREP_RETRY_BACKOFF));
        let attempts_left = paused_until.is_some()
            || u32::try_from(target.prep_attempts).unwrap_or(u32::MAX)
                < self.config.prep_max_attempts;
        let time_left = target.expected_at - retry_at >= lead(self.config.prep_min_lead);
        if attempts_left && time_left {
            if paused_until.is_some() {
                self.store
                    .requeue_rate_limited_target(target.id, retry_at, now)
                    .await?;
                info!(target_id = target.id, ticker = %target.ticker, retry_at = %retry_at, "preparation hit the Claude usage limit: put back to wait for the pause to end, the attempt does not count");
            } else {
                self.store
                    .set_target_state(
                        target.id,
                        TargetStatus::Waiting,
                        Some(retry_at),
                        false,
                        None,
                        now,
                    )
                    .await?;
            }
        } else if self.store.accepted_kernel(target.id).await?.is_some() {
            if paused_until.is_some() {
                metrics::prep_missed_rate_limited();
            }
            warn!(target_id = target.id, ticker = %target.ticker, "preparing again failed: the accepted kernel stays");
            self.store
                .set_target_state(target.id, TargetStatus::Ready, None, true, None, now)
                .await?;
        } else {
            if paused_until.is_some() {
                metrics::prep_missed_rate_limited();
            }
            warn!(target_id = target.id, ticker = %target.ticker, attempts = target.prep_attempts, "no kernel could be prepared: target failed");
            self.store
                .set_target_state(target.id, TargetStatus::Failed, None, false, None, now)
                .await?;
        }
        Ok(())
    }

    async fn publish_metrics(&self, now: DateTime<Utc>) -> Result<(), SchedulerError> {
        let counts: HashMap<String, i64> =
            self.store.counts_by_status().await?.into_iter().collect();
        for status in TargetStatus::ALL {
            metrics::targets(
                status.as_str(),
                counts.get(status.as_str()).copied().unwrap_or(0),
            );
        }
        let soonest = self
            .store
            .active_targets()
            .await?
            .iter()
            .filter(|t| {
                matches!(
                    t.status(),
                    Ok(TargetStatus::Waiting | TargetStatus::Preparing | TargetStatus::Failed)
                )
            })
            .map(|t| t.expected_at)
            .filter(|at| *at > now)
            .min();
        metrics::next_report(
            soonest.map_or(-1.0, |at| (at - now).num_milliseconds() as f64 / 1000.0),
        );
        Ok(())
    }
}
