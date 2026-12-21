//! Test runs: replay a company's latest released report as if it were about to
//! be released (NEX-314).
//!
//! A run picks the company's latest released quarterly or annual report, sets
//! the cutoff to its publish instant minus `PREP_LEAD`, and has the prep agent
//! write a kernel using only what predates the cutoff. The kernel goes through
//! the normal acceptance with the cutoff as its look-ahead limit. Only after it
//! is accepted does the analyst fetch the report's real text from MFN and run
//! the kernel on it, then simulate the trade from historical minute bars.
//!
//! Nothing here is live. A run has its own tables; its preparation run and
//! kernel carry a `test_run_id` instead of a report target; its kernel is never
//! put in the [`crate::KernelRegistry`] and never matched by the release path;
//! nothing is produced to Kafka. The prep agent keeps web access in a test run,
//! so every web call is listed in the result and flagged when it is visibly
//! dated after the cutoff.

pub mod admin;
pub mod bars;
pub mod mfn;
pub mod sim;
pub mod store;
pub mod urls;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::sync::Notify;
use tracing::{info, info_span, warn, Instrument};

use crate::calendar::SessionsCache;
use crate::clock::Clock;
use crate::config::Config;
use crate::decision::DecisionKind;
use crate::kernel_input::{KernelInput, KERNEL_INPUT_VERSION};
use crate::metrics;
use crate::pause::{Admission, ClaudePause, JobKind};
use crate::runtime::{run_blocking, KernelRuntime, RunOutcome};
use crate::schedule::SignalSchedule;
use crate::scheduler::{PrepLauncher, PrepRequest, RunResult, SchedulerError, TestMode};
use crate::store::{ClosedRun, NewKernel, RunRecord, Store, Target};
use crate::testrun::bars::BarSource;
use crate::testrun::mfn::{ReportError, ReportSource};
use crate::testrun::sim::SimSettings;
use crate::testrun::store::{NewTestDecision, NewTestRun, Started, TestRun, TestStatus};

/// How often the runner looks for work when nobody woke it.
pub const TICK: Duration = Duration::from_secs(10);
/// How often the report text is asked for before the run fails.
pub const MFN_ATTEMPTS: u32 = 3;

/// What test runs need from the configuration.
#[derive(Debug, Clone)]
pub struct TestConfig {
    /// How long before the report the preparation starts.
    pub prep_lead: Duration,
    /// The most test runs active at once, apart from live preparations.
    pub max_concurrent: u32,
    /// The trade rules.
    pub sim: SimSettings,
    /// The pause between two attempts to read the report text.
    pub retry_pause: Duration,
}

impl TestConfig {
    /// The settings in `config`.
    pub fn from_config(config: &Config) -> TestConfig {
        TestConfig {
            prep_lead: config.prep_lead,
            max_concurrent: config.test_max_concurrent,
            sim: SimSettings {
                hold: config.hold,
                horizons: config.obs_horizons.clone(),
                close_buffer: config.close_buffer,
                retry_pause: Duration::from_secs(2),
            },
            retry_pause: Duration::from_secs(2),
        }
    }
}

/// Why a test run was not started.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RequestError {
    /// The company is not registered or cannot be prepared for.
    #[error("{0}")]
    Unprocessable(String),
    /// The company has no released quarterly or annual report to replay.
    #[error("{0}")]
    NoReleasedReport(String),
    /// Too many test runs are active; this is one of them.
    #[error("test run {0} is still running")]
    Busy(i64),
    /// A database failed.
    #[error("database error: {0}")]
    Database(String),
}

fn database(error: sqlx::Error) -> RequestError {
    RequestError::Database(error.to_string())
}

/// Starts test runs and carries them from a queued request to a stored trade.
pub struct TestRuns {
    store: Store,
    signal: SignalSchedule,
    launcher: Arc<dyn PrepLauncher>,
    runtime: Arc<KernelRuntime>,
    reports: Arc<dyn ReportSource>,
    bars: Arc<dyn BarSource>,
    sessions: SessionsCache,
    clock: Arc<dyn Clock>,
    config: TestConfig,
    wake: Notify,
    pause: Option<Arc<ClaudePause>>,
}

fn lead(duration: Duration) -> ChronoDuration {
    ChronoDuration::from_std(duration).unwrap_or(ChronoDuration::MAX)
}

fn target_of(run: &TestRun) -> Target {
    Target {
        id: 0,
        ticker: run.ticker.clone(),
        exchange_mic: run.exchange_mic.clone(),
        report_kind: run.report_kind.clone(),
        fiscal_period: run.fiscal_period.clone(),
        expected_date: run.published_at.date_naive(),
        expected_time_known: true,
        expected_at: run.published_at,
        signal_event_id: 0,
        status: "preparing".to_owned(),
        prep_due_at: run.cutoff,
        prep_attempts: 1,
        retry_after: None,
        prepared_for_at: None,
        created_at: run.created_at,
        updated_at: run.created_at,
    }
}

impl TestRuns {
    /// Test runs over the analyst's database, signal's read-only database, a
    /// launcher, the kernel runtime, MFN, the bars and the exchange calendars.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Store,
        signal: SignalSchedule,
        launcher: Arc<dyn PrepLauncher>,
        runtime: Arc<KernelRuntime>,
        reports: Arc<dyn ReportSource>,
        bars: Arc<dyn BarSource>,
        sessions: SessionsCache,
        clock: Arc<dyn Clock>,
        config: TestConfig,
    ) -> TestRuns {
        TestRuns {
            store,
            signal,
            launcher,
            runtime,
            reports,
            bars,
            sessions,
            clock,
            config,
            wake: Notify::new(),
            pause: None,
        }
    }

    /// Makes a test run fail at once while the Claude Jobs are paused, and wait
    /// behind a due preparation while recovering.
    pub fn with_pause(mut self, pause: Arc<ClaudePause>) -> TestRuns {
        self.pause = Some(pause);
        self
    }

    async fn release_run_pause(&self, started_at: chrono::DateTime<chrono::Utc>) {
        if let Some(pause) = &self.pause {
            if let Err(error) = pause.release_run(started_at).await {
                warn!(%error, "cannot release the Claude probe slot");
            }
        }
    }

    async fn release_pause(&self) {
        if let Some(pause) = &self.pause {
            if let Err(error) = pause.release().await {
                warn!(%error, "cannot release the Claude probe slot");
            }
        }
    }

    /// Queues a test run of the company's latest released report and wakes the
    /// runner; returns the run's id.
    ///
    /// # Errors
    ///
    /// [`RequestError::Unprocessable`] for an unregistered company or one with
    /// no MFN slug, [`RequestError::NoReleasedReport`] when it has nothing to
    /// replay, [`RequestError::Busy`] with the id of an active run when
    /// `TEST_MAX_CONCURRENT` runs are active.
    pub async fn request(&self, ticker: &str, exchange_mic: &str) -> Result<i64, RequestError> {
        let company = self
            .signal
            .company(ticker, exchange_mic)
            .await
            .map_err(database)?
            .ok_or_else(|| {
                RequestError::Unprocessable(format!(
                    "{ticker}:{exchange_mic} is not a registered company"
                ))
            })?;
        if company.mfn_slug.as_deref().is_none_or(str::is_empty) {
            return Err(RequestError::Unprocessable(format!(
                "{ticker}:{exchange_mic} has no mfn_slug"
            )));
        }
        let now = self.clock.now();
        let report = self
            .signal
            .latest_released_report(ticker, exchange_mic, now)
            .await
            .map_err(database)?
            .ok_or_else(|| {
                RequestError::NoReleasedReport(format!(
                    "{ticker}:{exchange_mic} has no released quarterly or annual report"
                ))
            })?;
        let new = NewTestRun {
            ticker: ticker.to_owned(),
            exchange_mic: exchange_mic.to_owned(),
            news_id: report.news_id,
            lang: report.lang,
            report_kind: report.kind,
            fiscal_period: report.fiscal_period,
            title: report.title,
            published_at: report.published_at,
            cutoff: cutoff_of(report.published_at, self.config.prep_lead),
            created_at: now,
            input_version: KERNEL_INPUT_VERSION,
        };
        match self
            .store
            .start_test_run(&new, i64::from(self.config.max_concurrent))
            .await
            .map_err(database)?
        {
            Started::Queued(id) => {
                info!(test_run_id = id, ticker, exchange_mic, news_id = %new.news_id, cutoff = %new.cutoff, "test run queued");
                self.wake.notify_one();
                Ok(id)
            }
            Started::Busy(id) => Err(RequestError::Busy(id)),
        }
    }

    /// Looks for work every [`TICK`], and at once when woken, until `shutdown`
    /// completes. A failed step is logged and tried again at the next tick.
    pub async fn run(&self, shutdown: impl Future<Output = ()>) {
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            self.tick().await;
            tokio::select! {
                () = &mut shutdown => return,
                () = self.wake.notified() => {}
                () = tokio::time::sleep(TICK) => {}
            }
        }
    }

    /// One pass: starts every queued run, runs the kernel of every deciding
    /// run, simulates the trade of every simulating run.
    pub async fn tick(&self) {
        for status in [
            TestStatus::Queued,
            TestStatus::Deciding,
            TestStatus::Simulating,
        ] {
            let runs = match self.store.test_runs_in(status).await {
                Ok(runs) => runs,
                Err(error) => {
                    warn!(%error, status = status.as_str(), "cannot list the test runs");
                    continue;
                }
            };
            for run in runs {
                let span = info_span!(
                    parent: None,
                    "analyst.test_run",
                    nexus.test_run_id = run.id,
                    nexus.test_run_step = status.as_str()
                );
                let step = async {
                    let result = match status {
                        TestStatus::Queued => self.launch(&run).await,
                        TestStatus::Deciding => self.decide(&run).await,
                        _ => self.simulate(&run).await,
                    };
                    if let Err(error) = result {
                        warn!(test_run_id = run.id, %error, "a test run step failed; it is tried again");
                    }
                };
                step.instrument(span).await;
            }
        }
    }

    async fn conclude(&self, test_run_id: i64, status: TestStatus, error: &str) {
        let outcome = if status == TestStatus::Rejected {
            "rejected"
        } else {
            "failed"
        };
        self.conclude_as(test_run_id, status, error, outcome).await;
    }

    async fn conclude_as(
        &self,
        test_run_id: i64,
        status: TestStatus,
        error: &str,
        outcome: &'static str,
    ) {
        match self
            .store
            .end_test_run(test_run_id, status, error, self.clock.now())
            .await
        {
            Ok(true) => {
                warn!(test_run_id, status = status.as_str(), outcome, %error, "test run ended");
                self.record_end(test_run_id, outcome).await;
            }
            Ok(false) => {}
            Err(db) => warn!(test_run_id, error = %db, "cannot end the test run"),
        }
    }

    async fn record_end(&self, test_run_id: i64, outcome: &'static str) {
        if let Ok(Some(run)) = self.store.test_run(test_run_id).await {
            let seconds = (self.clock.now() - run.created_at).num_milliseconds() as f64 / 1000.0;
            metrics::test_run_ended(outcome, seconds.max(0.0));
        }
    }

    async fn launch(&self, run: &TestRun) -> Result<(), sqlx::Error> {
        let now = self.clock.now();
        if let Some(pause) = &self.pause {
            match pause.admit(JobKind::Test).await? {
                Admission::Admitted => {}
                Admission::Paused(until) => {
                    self.conclude_as(
                        run.id,
                        TestStatus::Failed,
                        &format!("Claude paused until {until}"),
                        "rate_limited",
                    )
                    .await;
                    return Ok(());
                }
                held => {
                    info!(
                        test_run_id = run.id,
                        ?held,
                        "the test run waits for the Claude probe"
                    );
                    return Ok(());
                }
            }
        }
        let Some(prep_run_id) = self.store.start_test_preparation(run.id, now).await? else {
            self.release_pause().await;
            return Ok(());
        };
        let since = self
            .signal
            .previous_reports(&run.ticker, &run.exchange_mic, run.cutoff, 1)
            .await?
            .first()
            .map(|report| report.published_at);
        let notes = self
            .store
            .notes_before(
                &run.ticker,
                &run.exchange_mic,
                run.fiscal_period.as_deref(),
                run.cutoff,
                since,
            )
            .await?;
        let request = PrepRequest {
            target: target_of(run),
            run_id: prep_run_id,
            attempt: 1,
            notes,
            started_at: run.cutoff,
            test: Some(TestMode {
                test_run_id: run.id,
                cutoff: run.cutoff,
            }),
        };
        match self.launcher.launch(&request).await {
            Ok(info) => {
                self.store
                    .set_run_launch(
                        prep_run_id,
                        info.job_name.as_deref(),
                        info.upload_token_hash.as_deref(),
                        info.image.as_deref(),
                    )
                    .await?;
                info!(
                    test_run_id = run.id,
                    run_id = prep_run_id,
                    "test preparation started"
                );
            }
            Err(error) => {
                self.release_pause().await;
                self.store
                    .close_run(prep_run_id, "failed", Some(&error.0), now)
                    .await?;
                self.conclude(
                    run.id,
                    TestStatus::Failed,
                    &format!("the preparation could not be started: {error}"),
                )
                .await;
            }
        }
        Ok(())
    }

    async fn store_web_calls(&self, test_run_id: i64, record: &RunRecord) {
        let Some(transcript) = &record.transcript else {
            return;
        };
        let cutoff = match self.store.test_run(test_run_id).await {
            Ok(Some(run)) => run.cutoff,
            _ => return,
        };
        let calls = crate::testrun::urls::web_calls(&transcript.gzip, cutoff);
        if let Err(error) = self.store.set_web_calls(test_run_id, &calls).await {
            warn!(test_run_id, %error, "cannot store the web calls");
        }
    }

    /// A preparation Job of a test run ended without uploading (the watcher
    /// saw it fail, run out of time or disappear).
    pub async fn finish_run(
        &self,
        test_run_id: i64,
        run_id: i64,
        result: RunResult,
        detail: Option<&str>,
    ) -> Result<(), SchedulerError> {
        if !self
            .store
            .close_run(run_id, result.outcome(), detail, self.clock.now())
            .await?
        {
            return Err(SchedulerError::NotRunning(run_id));
        }
        if let Ok(started) = self.store.prep_run_started_at(run_id).await {
            self.release_run_pause(started).await;
        }
        let why = format!(
            "the preparation {}{}",
            result.outcome(),
            detail.map(|d| format!(": {d}")).unwrap_or_default()
        );
        self.conclude(test_run_id, TestStatus::Failed, &why).await;
        Ok(())
    }

    /// A preparation that reported on itself without a kernel (an abort).
    pub async fn finish_recorded(
        &self,
        test_run_id: i64,
        run_id: i64,
        result: RunResult,
        detail: Option<&str>,
        record: &RunRecord,
    ) -> Result<ClosedRun, SchedulerError> {
        let closed = self
            .store
            .close_test_prep_run(
                run_id,
                result.outcome(),
                detail,
                self.clock.now(),
                record,
                None,
            )
            .await?
            .ok_or(SchedulerError::NotRunning(run_id))?;
        self.store_web_calls(test_run_id, record).await;
        let mut why = format!(
            "the preparation was aborted{}",
            detail.map(|d| format!(": {d}")).unwrap_or_default()
        );
        let outcome = if result == RunResult::RateLimited {
            "rate_limited"
        } else {
            "failed"
        };
        let started = self.store.prep_run_started_at(run_id).await?;
        match (&self.pause, result) {
            (Some(pause), RunResult::RateLimited) => {
                let until = pause
                    .rate_limited(JobKind::Test, run_id, started, record.rate_limit_resets_at)
                    .await?;
                why = format!("{why}; Claude paused until {until}");
            }
            _ => self.release_run_pause(started).await,
        }
        self.conclude_as(test_run_id, TestStatus::Failed, &why, outcome)
            .await;
        Ok(closed)
    }

    /// A preparation's uploaded kernel, accepted or rejected. An accepted one
    /// moves the run to `deciding`; a rejected one ends it.
    pub async fn finish_upload(
        &self,
        test_run_id: i64,
        run_id: i64,
        result: RunResult,
        detail: Option<&str>,
        kernel: &NewKernel,
        record: &RunRecord,
    ) -> Result<ClosedRun, SchedulerError> {
        let now = self.clock.now();
        let closed = self
            .store
            .close_test_prep_run(run_id, result.outcome(), detail, now, record, Some(kernel))
            .await?
            .ok_or(SchedulerError::NotRunning(run_id))?;
        self.store_web_calls(test_run_id, record).await;
        if let Some(pause) = &self.pause {
            pause.resolved().await?;
        }
        match (result, closed.kernel) {
            (RunResult::Succeeded, Some(stored)) => {
                if self
                    .store
                    .begin_deciding(test_run_id, stored.id, now)
                    .await?
                {
                    info!(
                        test_run_id,
                        kernel_id = stored.id,
                        "the test kernel was accepted"
                    );
                    self.wake.notify_one();
                }
            }
            _ => {
                let why = detail.unwrap_or("the kernel was rejected");
                self.conclude(test_run_id, TestStatus::Rejected, why).await;
            }
        }
        Ok(closed)
    }

    async fn report_text(
        &self,
        slug: &str,
        news_id: &str,
        published_at: DateTime<Utc>,
    ) -> Result<String, String> {
        let mut last = String::new();
        for attempt in 1..=MFN_ATTEMPTS {
            match self.reports.text(slug, news_id, published_at).await {
                Ok(text) => return Ok(text),
                Err(error @ ReportError::NotFound(_)) => return Err(error.to_string()),
                Err(error) => {
                    last = error.to_string();
                    if attempt < MFN_ATTEMPTS {
                        tokio::time::sleep(self.config.retry_pause).await;
                    }
                }
            }
        }
        Err(format!("the report text could not be fetched: {last}"))
    }

    async fn decide(&self, run: &TestRun) -> Result<(), sqlx::Error> {
        let Some((kernel_id, wasm)) = self.store.test_kernel_wasm(run.id).await? else {
            self.conclude(run.id, TestStatus::Failed, "the test kernel's code is gone")
                .await;
            return Ok(());
        };
        let Some(slug) = self
            .signal
            .company(&run.ticker, &run.exchange_mic)
            .await?
            .and_then(|company| company.mfn_slug)
            .filter(|slug| !slug.is_empty())
        else {
            self.conclude(run.id, TestStatus::Failed, "the company has no mfn_slug")
                .await;
            return Ok(());
        };
        let runtime = Arc::clone(&self.runtime);
        let id = u64::try_from(kernel_id).unwrap_or(0);
        let loaded = tokio::task::spawn_blocking(move || runtime.load(id, &wasm)).await;
        let kernel = match loaded {
            Ok(Ok(kernel)) => Arc::new(kernel),
            Ok(Err(error)) => {
                self.conclude(
                    run.id,
                    TestStatus::Failed,
                    &format!("the test kernel does not load: {error}"),
                )
                .await;
                return Ok(());
            }
            Err(error) => {
                self.conclude(
                    run.id,
                    TestStatus::Failed,
                    &format!("loading the test kernel panicked: {error}"),
                )
                .await;
                return Ok(());
            }
        };
        let text = match self
            .report_text(&slug, &run.news_id, run.published_at)
            .await
        {
            Ok(text) => text,
            Err(why) => {
                self.conclude(run.id, TestStatus::Failed, &why).await;
                return Ok(());
            }
        };
        let input = KernelInput::new(text, &run.lang);
        let outcome = run_blocking(kernel, input.text, input.lang).await;
        let now = self.clock.now();
        let decision = match outcome {
            RunOutcome::Ok { verdict, micros } => NewTestDecision {
                test_run_id: run.id,
                kernel_id: Some(kernel_id),
                decision: DecisionKind::from(verdict.decision).as_str().to_owned(),
                reason: Some(verdict.reason),
                metrics: verdict.metrics,
                drivers: verdict.drivers,
                kernel_micros: i64::try_from(micros).ok(),
                error: None,
                decided_at: now,
                input_version: KERNEL_INPUT_VERSION,
            },
            RunOutcome::Err(failure) => NewTestDecision {
                test_run_id: run.id,
                kernel_id: Some(kernel_id),
                decision: "kernel_error".to_owned(),
                reason: Some(failure.to_string()),
                metrics: Vec::new(),
                drivers: Vec::new(),
                kernel_micros: None,
                error: Some(failure.kind().to_owned()),
                decided_at: now,
                input_version: KERNEL_INPUT_VERSION,
            },
        };
        info!(test_run_id = run.id, decision = %decision.decision, "the test kernel decided");
        self.store.record_test_decision(&decision, now).await
    }

    async fn simulate(&self, run: &TestRun) -> Result<(), sqlx::Error> {
        let Some(decision) = self.store.test_decision(run.id).await? else {
            self.conclude(run.id, TestStatus::Failed, "the run has no decision")
                .await;
            return Ok(());
        };
        let now = self.clock.now();
        if decision.decision == "kernel_error" {
            self.store
                .finish_test_run_without_trade(run.id, now)
                .await?;
            self.record_end(run.id, "done").await;
            return Ok(());
        }
        let sessions = self.sessions.get();
        let trade = sim::simulate(
            &*self.bars,
            &sessions,
            &run.ticker,
            &run.exchange_mic,
            run.published_at,
            &self.config.sim,
        )
        .await;
        info!(
            test_run_id = run.id,
            status = trade.outcome.as_str(),
            "the test trade was simulated"
        );
        self.store
            .record_test_trade(run.id, &decision.decision, &trade, self.clock.now())
            .await?;
        self.record_end(run.id, "done").await;
        Ok(())
    }

    /// A test run as JSON, with its decision and trade; `None` for an unknown id.
    pub async fn describe(&self, id: i64) -> Result<Option<Value>, sqlx::Error> {
        let Some(run) = self.store.test_run(id).await? else {
            return Ok(None);
        };
        let decision = self.store.test_decision(id).await?;
        let trade = self.store.test_trade(id).await?;
        let kernel = self
            .store
            .test_kernel_info(id)
            .await?
            .map(|(metadata, rejection, checks)| {
                let declared = metadata.get("kernel").cloned().unwrap_or(Value::Null);
                json!({
                    "decision_rule": declared.get("decision_rule"),
                    "metrics": declared.get("metrics").cloned().unwrap_or_else(|| json!([])),
                    "rejection_reason": rejection,
                    "failures": checks
                        .as_ref()
                        .and_then(|checks| checks.get("failures"))
                        .cloned()
                        .unwrap_or_else(|| json!([])),
                })
            });
        let observations = match &trade {
            Some(trade) => self.store.test_observations(trade.id).await?,
            None => Vec::new(),
        };
        Ok(Some(json!({
            "test_id": run.id,
            "status": run.status,
            "model_version": run.model_version(),
            "agent_version": run.agent_version,
            "input_version": run.input_version,
            "company": {"ticker": run.ticker, "exchange_mic": run.exchange_mic},
            "report": {
                "news_id": run.news_id,
                "lang": run.lang,
                "kind": run.report_kind,
                "fiscal_period": run.fiscal_period,
                "title": run.title,
                "published_at": run.published_at,
            },
            "cutoff": run.cutoff,
            "web_allowed": run.web_allowed,
            "web_note": "web allowed: may contain look-ahead",
            "web_urls": run.web_urls.0,
            "lookahead_flags": run.lookahead_flags.0,
            "error": run.error,
            "kernel_id": run.kernel_id,
            "kernel": kernel,
            "times": {
                "created_at": run.created_at,
                "preparing_at": run.preparing_at,
                "deciding_at": run.deciding_at,
                "simulating_at": run.simulating_at,
                "finished_at": run.finished_at,
            },
            "decision": decision.map(|d| json!({
                "decision": d.decision,
                "reason": d.reason,
                "metrics": d.metrics.0,
                "drivers": d.drivers.0,
                "kernel_micros": d.kernel_micros,
                "error": d.error,
                "decided_at": d.decided_at,
            })),
            "trade": trade.map(|t| json!({
                "decision": t.decision,
                "status": t.status,
                "price_kind": t.price_kind,
                "entry_planned_at": t.entry_planned_at,
                "entry_at": t.entry_at,
                "entry_price": t.entry_price.map(|p| p.to_string()),
                "exit_planned_at": t.exit_planned_at,
                "exit_at": t.exit_at,
                "exit_price": t.exit_price.map(|p| p.to_string()),
                "pnl_per_share": t.pnl_per_share.map(|p| p.to_string()),
                "pnl_pct": t.pnl_pct.map(|p| p.to_string()),
                "detail": t.detail,
                "observations": observations.iter().map(|o| json!({
                    "horizon": o.horizon,
                    "planned_at": o.planned_at,
                    "observed_at": o.observed_at,
                    "price": o.price.map(|p| p.to_string()),
                    "pnl_pct": o.pnl_pct.map(|p| p.to_string()),
                    "status": o.status,
                })).collect::<Vec<_>>(),
            })),
        })))
    }

    /// The `limit` latest test runs, newest first, each with its model version,
    /// its decision and `pnl_pct` once there are any, but not the rest of its
    /// result. Only runs of `model_version` when given.
    pub async fn list(
        &self,
        limit: i64,
        model_version: Option<&str>,
    ) -> Result<Vec<Value>, sqlx::Error> {
        let mut runs = Vec::new();
        for run in self.store.recent_test_runs(limit, model_version).await? {
            let decision = self.store.test_decision(run.id).await?.map(|d| d.decision);
            let pnl_pct = self
                .store
                .test_trade(run.id)
                .await?
                .and_then(|t| t.pnl_pct)
                .map(|p| p.to_string());
            runs.push(json!({
                "test_id": run.id,
                "status": run.status,
                "model_version": run.model_version(),
                "ticker": run.ticker,
                "exchange_mic": run.exchange_mic,
                "news_id": run.news_id,
                "title": run.title,
                "fiscal_period": run.fiscal_period,
                "published_at": run.published_at,
                "cutoff": run.cutoff,
                "decision": decision,
                "pnl_pct": pnl_pct,
                "error": run.error,
                "created_at": run.created_at,
                "finished_at": run.finished_at,
            }));
        }
        Ok(runs)
    }
}

/// The cutoff of a test run of a report published at `published_at`: nothing
/// published after `published_at - prep_lead` may be used.
pub fn cutoff_of(published_at: DateTime<Utc>, prep_lead: Duration) -> DateTime<Utc> {
    published_at - lead(prep_lead)
}
