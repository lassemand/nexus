//! The order-limit scheduler (NEX-350): starts queued order-limit runs as
//! Jobs, at most `ORDER_LIMITS_MAX_CONCURRENT` (1) at a time, apart from the
//! preparation, test and profile slots, and only when the shared Claude pause
//! admits it (after due preparations and queued test runs, before profiles).

use chrono::{DateTime, Utc};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use super::job::{fit, order_limits_input, OrderJobLauncher, MAX_ORDER_LIMITS_INPUT_BYTES};
use super::limits::OrderLimits;
use super::runs::{OrderRun, OrderRuns, RunEnd};
use crate::clock::Clock;
use crate::metrics;
use crate::pause::{ClaudePause, JobKind};
use crate::profile::Profiles;
use crate::schedule::SignalSchedule;
use crate::store::RunRecord;

/// What one pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OrderPass {
    /// Jobs started.
    pub started: u32,
    /// Runs put back because signal could not be read.
    pub deferred: u32,
    /// Runs cancelled because their company is not enabled any more.
    pub cancelled: u32,
    /// Runs that failed to launch.
    pub failed: u32,
}

enum Prepared {
    Input(String, DateTime<Utc>),
    Deferred,
    Cancelled,
    Failed,
}

enum Started {
    Launched,
    Cancelled,
    Failed,
}

/// Starts queued order-limit runs.
pub struct OrderLimitScheduler {
    runs: OrderRuns,
    limits: OrderLimits,
    signal: SignalSchedule,
    profiles: Option<Profiles>,
    launcher: Arc<dyn OrderJobLauncher>,
    clock: Arc<dyn Clock>,
    pause: Option<Arc<ClaudePause>>,
    max_concurrent: u32,
    tick: Duration,
}

impl OrderLimitScheduler {
    /// A scheduler running at most `max_concurrent` Jobs, passing every `tick`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        runs: OrderRuns,
        limits: OrderLimits,
        signal: SignalSchedule,
        profiles: Option<Profiles>,
        launcher: Arc<dyn OrderJobLauncher>,
        clock: Arc<dyn Clock>,
        max_concurrent: u32,
        tick: Duration,
    ) -> OrderLimitScheduler {
        OrderLimitScheduler {
            runs,
            limits,
            signal,
            profiles,
            launcher,
            clock,
            pause: None,
            max_concurrent,
            tick,
        }
    }

    /// Starts no Job while the Claude Jobs are paused, and lets the probe be
    /// an order-limit run.
    pub fn with_pause(mut self, pause: Arc<ClaudePause>) -> OrderLimitScheduler {
        self.pause = Some(pause);
        self
    }

    async fn release_pause(&self) {
        if let Some(pause) = &self.pause {
            if let Err(error) = pause.release().await {
                warn!(%error, "cannot release the Claude probe slot");
            }
        }
    }

    /// Starts as many queued runs as there are free slots. A run's input
    /// (the history may fetch minute bars for a while) is built while the
    /// run is still `queued`; it is claimed only right before its Job is
    /// created, so the watcher never closes it as a lost launch.
    pub async fn pass(&self) -> Result<OrderPass, sqlx::Error> {
        let now = self.clock.now();
        let mut report = OrderPass::default();
        let mut skipped = Vec::new();
        loop {
            if self.runs.running_count().await? >= i64::from(self.max_concurrent) {
                break;
            }
            let Some(run) = self.runs.next_due(now, &skipped).await? else {
                break;
            };
            if let Some(pause) = &self.pause {
                let admission = pause.admit(JobKind::OrderLimits).await?;
                if !admission.admitted() {
                    debug!(?admission, "order-limit runs are held back");
                    break;
                }
            }
            let (json, through) = match self.prepare(&run).await? {
                Prepared::Input(json, through) => (json, through),
                Prepared::Deferred => {
                    self.release_pause().await;
                    skipped.push(run.id);
                    report.deferred += 1;
                    continue;
                }
                Prepared::Cancelled => {
                    self.release_pause().await;
                    report.cancelled += 1;
                    continue;
                }
                Prepared::Failed => {
                    self.release_pause().await;
                    report.failed += 1;
                    continue;
                }
            };
            let Some(claimed) = self.runs.claim(run.id, self.clock.now()).await? else {
                self.release_pause().await;
                report.cancelled += 1;
                continue;
            };
            match self.launch(&claimed, &json).await? {
                Started::Launched => {
                    report.started += 1;
                    if let Err(error) = self
                        .limits
                        .advance_input_watermark(&run.ticker, &run.exchange_mic, through)
                        .await
                    {
                        warn!(run_id = run.id, %error, "cannot move the order-limit input watermark");
                    }
                }
                Started::Cancelled => {
                    self.release_pause().await;
                    report.cancelled += 1;
                }
                Started::Failed => {
                    self.release_pause().await;
                    report.failed += 1;
                }
            }
        }
        if let Some(pause) = &self.pause {
            pause.publish().await?;
        }
        metrics::order_limit_queue_depth(self.runs.queue_depth(self.clock.now()).await?);
        Ok(report)
    }

    fn defer(&self, run: &OrderRun, why: &str) -> Prepared {
        debug!(run_id = run.id, ticker = %run.ticker, why, "order-limit run deferred");
        Prepared::Deferred
    }

    async fn fail(&self, run: &OrderRun, detail: &str) -> Result<(), sqlx::Error> {
        let now = self.clock.now();
        if let Some(ended) = self
            .runs
            .finish(
                run.id,
                RunEnd::Failed,
                Some(detail),
                &RunRecord::default(),
                None,
                false,
                now,
            )
            .await?
        {
            metrics::order_limit_run_ended(&ended.run, "launch_failed", now);
        }
        Ok(())
    }

    async fn prepare(&self, run: &OrderRun) -> Result<Prepared, sqlx::Error> {
        let now = self.clock.now();
        let view = match self.limits.company(&run.ticker, &run.exchange_mic).await {
            Ok(view) => view,
            Err(error) => {
                warn!(run_id = run.id, %error, "cannot read the order limits of a company");
                return Ok(self.defer(run, "database unavailable"));
            }
        };
        let Some(view) = view.filter(|view| view.summary.enabled) else {
            if self
                .runs
                .cancel(run.id, "the company is not enabled", now)
                .await?
            {
                metrics::order_limit_runs_cancelled(1);
            }
            return Ok(Prepared::Cancelled);
        };
        let company = match self.signal.company(&run.ticker, &run.exchange_mic).await {
            Ok(Some(company)) => company,
            Ok(None) => {
                self.runs
                    .cancel(run.id, "the company is not registered", now)
                    .await?;
                return Ok(Prepared::Cancelled);
            }
            Err(error) => {
                warn!(run_id = run.id, %error, "cannot read the company from signal");
                return Ok(self.defer(run, "signal unavailable"));
            }
        };
        let since = match self
            .limits
            .input_watermark(&run.ticker, &run.exchange_mic, now)
            .await
        {
            Ok(since) => since,
            Err(error) => {
                warn!(run_id = run.id, %error, "cannot read the order-limit input watermark");
                return Ok(self.defer(run, "database unavailable"));
            }
        };
        let history = match self
            .limits
            .history(&run.ticker, &run.exchange_mic, Some(since), now, true)
            .await
        {
            Ok(history) => history,
            Err(error) => {
                warn!(run_id = run.id, %error, "cannot build the order history");
                return Ok(self.defer(run, "history unavailable"));
            }
        };
        let reports = match self
            .signal
            .latest_reports(&run.ticker, &run.exchange_mic)
            .await
        {
            Ok(reports) => reports,
            Err(error) => {
                warn!(run_id = run.id, %error, "cannot read the latest reports");
                return Ok(self.defer(run, "signal unavailable"));
            }
        };
        let profile = match &self.profiles {
            Some(profiles) => match profiles
                .profile(&run.ticker, &run.exchange_mic, Some(now))
                .await
            {
                Ok(profile) => serde_json::to_value(profile).ok(),
                Err(error) => {
                    warn!(run_id = run.id, %error, "cannot read the company profile; the run starts without it");
                    None
                }
            },
            None => None,
        };
        let current = json!({
            "state": view.summary.state,
            "active": view.summary.active,
            "latest_version": view.latest,
            "latest_check": view.latest_check.unwrap_or(Value::Null),
        });
        let mut input = order_limits_input(
            run,
            &company,
            &history,
            current,
            &self.limits.settings().checks,
            profile,
            &reports,
            since,
            now,
        );
        let trimmed = fit(&mut input, MAX_ORDER_LIMITS_INPUT_BYTES);
        if !trimmed.is_empty() {
            warn!(
                run_id = run.id,
                ticker = %run.ticker,
                exchange_mic = %run.exchange_mic,
                dropped = ?trimmed.dropped,
                rows_dropped = trimmed.rows,
                limit = MAX_ORDER_LIMITS_INPUT_BYTES,
                "ORDER_LIMITS_INPUT is too large for an environment variable: trimmed it"
            );
        }
        match serde_json::to_string(&input) {
            Ok(json) if json.len() > MAX_ORDER_LIMITS_INPUT_BYTES => {
                if let Some(claimed) = self.runs.claim(run.id, now).await? {
                    self.fail(
                        &claimed,
                        &format!(
                            "ORDER_LIMITS_INPUT is {} bytes after trimming, over the limit of {MAX_ORDER_LIMITS_INPUT_BYTES}",
                            json.len()
                        ),
                    )
                    .await?;
                }
                Ok(Prepared::Failed)
            }
            Ok(json) => Ok(Prepared::Input(json, now)),
            Err(error) => {
                if let Some(claimed) = self.runs.claim(run.id, now).await? {
                    self.fail(
                        &claimed,
                        &format!("cannot encode ORDER_LIMITS_INPUT: {error}"),
                    )
                    .await?;
                }
                Ok(Prepared::Failed)
            }
        }
    }

    async fn launch(&self, run: &OrderRun, json: &str) -> Result<Started, sqlx::Error> {
        match self.launcher.launch(run, json).await {
            Ok(info) => {
                if let (Some(name), Some(hash)) = (&info.job_name, &info.upload_token_hash) {
                    if !self
                        .runs
                        .set_launch(run.id, name, hash, info.image.as_deref())
                        .await?
                    {
                        if let Err(error) = self.launcher.delete(name).await {
                            warn!(run_id = run.id, %error, "cannot delete the Job of a run cancelled while it was created");
                        }
                        return Ok(Started::Cancelled);
                    }
                }
                info!(run_id = run.id, ticker = %run.ticker, exchange_mic = %run.exchange_mic, "order-limit Job started");
                Ok(Started::Launched)
            }
            Err(error) => {
                warn!(run_id = run.id, %error, "cannot launch an order-limit Job");
                self.fail(run, &format!("launch: {error}")).await?;
                Ok(Started::Failed)
            }
        }
    }

    /// Runs a pass every tick and when `wake` is notified, until `shutdown`.
    pub async fn run(&self, wake: Arc<Notify>, shutdown: impl Future<Output = ()>) {
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            match self.pass().await {
                Ok(report) if report != OrderPass::default() => {
                    info!(?report, "order-limit scheduler pass")
                }
                Ok(_) => {}
                Err(error) => warn!(%error, "order-limit scheduler pass failed"),
            }
            if let Err(error) = self.publish_staleness().await {
                warn!(%error, "cannot read the last successful order-limit runs");
            }
            tokio::select! {
                () = &mut shutdown => return,
                () = wake.notified() => {}
                () = tokio::time::sleep(self.tick) => {}
            }
        }
    }

    /// Sets `analyst_order_limit_last_success_timestamp_seconds` per enabled
    /// company without an override (its enable time until a run succeeded),
    /// and drops the series of the others.
    pub async fn publish_staleness(&self) -> Result<(), sqlx::Error> {
        let rows = self.runs.last_success_per_company().await?;
        metrics::order_limit_last_success(&rows);
        Ok(())
    }
}
