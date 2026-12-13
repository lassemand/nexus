//! The profile scheduler: starts queued profile runs as Jobs, at most
//! `PROFILE_MAX_CONCURRENT` at a time, apart from the preparation slots.
//!
//! A pass claims the oldest queued run (queued -> running) while a slot is
//! free, checks the company is still registered, builds `PROFILE_INPUT` and
//! launches the Job. A pass runs when a trigger queues a run (`wake`, so a
//! Job starts within seconds of the registration) and every `tick` as the
//! fallback, which also retries runs deferred because signal had not yet
//! stored a new company.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tracing::{debug, info, warn};

use super::job::{current_profile, dynamic_input, profile_input, ProfileLauncher};
use super::runs::ProfileRun;
use crate::clock::Clock;
use crate::metrics;
use crate::pause::{ClaudePause, JobKind};
use crate::schedule::SignalSchedule;
use crate::store::Store;

/// How long a run waits for signal to store its company before it is cancelled.
pub const REGISTRATION_GRACE: Duration = Duration::from_secs(5 * 60);
/// How far back the announcements of a company never refreshed reach: the
/// `announcements_summary` covers the last three months.
pub const DEFAULT_LOOKBACK: chrono::Duration = chrono::Duration::days(90);
/// The furthest back a refresh reads announcements, however long ago the
/// profile was last refreshed.
pub const MAX_LOOKBACK: chrono::Duration = chrono::Duration::days(120);
/// The most announcements one run is given.
pub const MAX_ANNOUNCEMENTS: i64 = 150;

/// What one pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProfilePass {
    /// Jobs started.
    pub started: u32,
    /// Runs put back because their company or reports could not be read yet.
    pub deferred: u32,
    /// Runs cancelled because their company is not registered.
    pub cancelled: u32,
    /// Runs that failed to launch.
    pub failed: u32,
}

enum Started {
    Launched,
    Deferred,
    Cancelled,
    Failed,
}

/// Starts queued profile runs.
pub struct ProfileScheduler {
    store: Store,
    signal: SignalSchedule,
    launcher: Arc<dyn ProfileLauncher>,
    clock: Arc<dyn Clock>,
    max_concurrent: u32,
    tick: Duration,
    grace: Duration,
    pause: Option<Arc<ClaudePause>>,
}

impl ProfileScheduler {
    /// A scheduler running at most `max_concurrent` Jobs, passing every `tick`.
    pub fn new(
        store: Store,
        signal: SignalSchedule,
        launcher: Arc<dyn ProfileLauncher>,
        clock: Arc<dyn Clock>,
        max_concurrent: u32,
        tick: Duration,
    ) -> ProfileScheduler {
        ProfileScheduler {
            store,
            signal,
            launcher,
            clock,
            max_concurrent,
            tick,
            grace: REGISTRATION_GRACE,
            pause: None,
        }
    }

    /// Makes the scheduler start no profile Job while the Claude Jobs are paused.
    pub fn with_pause(mut self, pause: Arc<ClaudePause>) -> ProfileScheduler {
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

    /// Changes how long a run waits for its company to appear in signal.
    pub fn with_registration_grace(mut self, grace: Duration) -> ProfileScheduler {
        self.grace = grace;
        self
    }

    /// Starts as many queued runs as there are free slots.
    pub async fn pass(&self) -> Result<ProfilePass, sqlx::Error> {
        let now = self.clock.now();
        let mut report = ProfilePass::default();
        let mut deferred = Vec::new();
        loop {
            if self.store.running_profile_count().await? >= i64::from(self.max_concurrent) {
                break;
            }
            if let Some(pause) = &self.pause {
                let admission = pause.admit(JobKind::Profile).await?;
                if !admission.admitted() {
                    debug!(
                        ?admission,
                        "profile runs are held back: Claude Jobs are paused"
                    );
                    break;
                }
            }
            let Some(run) = self.store.claim_profile_run(now, &deferred).await? else {
                self.release_pause().await;
                break;
            };
            match self.start(&run).await? {
                Started::Launched => report.started += 1,
                Started::Deferred => {
                    self.release_pause().await;
                    deferred.push(run.id);
                    report.deferred += 1;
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
        metrics::profile_queue_depth(self.store.profile_queue_depth(self.clock.now()).await?);
        Ok(report)
    }

    async fn defer(&self, run: &ProfileRun, why: &str) -> Result<Started, sqlx::Error> {
        debug!(run_id = run.id, ticker = %run.ticker, why, "profile run deferred");
        self.store.requeue_profile_run(run.id).await?;
        Ok(Started::Deferred)
    }

    async fn fail(&self, run: &ProfileRun, detail: &str) -> Result<Started, sqlx::Error> {
        let now = self.clock.now();
        if self
            .store
            .fail_unlaunched_profile_run(run.id, detail, now)
            .await?
        {
            metrics::profile_run_ended(run, "launch_failed", now);
        }
        Ok(Started::Failed)
    }

    async fn still_running(&self, run: &ProfileRun) -> Result<bool, sqlx::Error> {
        let status = self.store.profile_run(run.id).await?.map(|run| run.status);
        if status.as_deref() == Some("running") {
            return Ok(true);
        }
        info!(run_id = run.id, ticker = %run.ticker, exchange_mic = %run.exchange_mic, ?status, "profile run cancelled while claimed: no Job is created");
        Ok(false)
    }

    async fn drop_job(&self, run: &ProfileRun, job_name: &str) {
        match self.launcher.delete_profile_job(job_name).await {
            Ok(()) => {
                info!(run_id = run.id, ticker = %run.ticker, exchange_mic = %run.exchange_mic, %job_name, "profile run cancelled while its Job was created: Job deleted")
            }
            Err(error) => {
                warn!(run_id = run.id, ticker = %run.ticker, exchange_mic = %run.exchange_mic, %job_name, %error, "cannot delete the Job of a profile run cancelled while it was created")
            }
        }
    }

    async fn start(&self, run: &ProfileRun) -> Result<Started, sqlx::Error> {
        let now = self.clock.now();
        let company = match self.signal.company(&run.ticker, &run.exchange_mic).await {
            Ok(company) => company,
            Err(error) => {
                warn!(run_id = run.id, ticker = %run.ticker, %error, "cannot read the company from signal");
                return self.defer(run, "signal unavailable").await;
            }
        };
        let Some(company) = company else {
            let waited = (now - run.queued_at).to_std().unwrap_or_default();
            if waited < self.grace {
                return self.defer(run, "the company is not in signal yet").await;
            }
            if self
                .store
                .cancel_profile_run(run.id, "the company is not registered", now)
                .await?
            {
                metrics::profile_run_ended(run, "cancelled", now);
                info!(run_id = run.id, ticker = %run.ticker, exchange_mic = %run.exchange_mic, "profile run cancelled: the company is not registered");
            }
            return Ok(Started::Cancelled);
        };
        let facts = self
            .store
            .profile_facts(&run.ticker, &run.exchange_mic, None)
            .await?;
        let current = current_profile(&facts);
        let input = if run.kind == "static" {
            match self
                .signal
                .latest_reports(&run.ticker, &run.exchange_mic)
                .await
            {
                Ok(reports) => profile_input(&company, &reports, current, now),
                Err(error) => {
                    warn!(run_id = run.id, ticker = %run.ticker, %error, "cannot read the latest reports from signal");
                    return self.defer(run, "signal unavailable").await;
                }
            }
        } else {
            let section = run.section.as_deref();
            let since = self
                .store
                .last_refresh_started(&run.ticker, &run.exchange_mic, section)
                .await?
                .unwrap_or(now - DEFAULT_LOOKBACK)
                .max(now - MAX_LOOKBACK);
            match self
                .signal
                .announcements_since(&run.ticker, &run.exchange_mic, since, MAX_ANNOUNCEMENTS)
                .await
            {
                Ok(announcements) => {
                    dynamic_input(&company, section, &announcements, current, since, now)
                }
                Err(error) => {
                    warn!(run_id = run.id, ticker = %run.ticker, %error, "cannot read the announcements from signal");
                    return self.defer(run, "signal unavailable").await;
                }
            }
        };
        let json = match serde_json::to_string(&input) {
            Ok(json) => json,
            Err(error) => {
                return self
                    .fail(run, &format!("cannot encode PROFILE_INPUT: {error}"))
                    .await
            }
        };
        if !self.still_running(run).await? {
            return Ok(Started::Cancelled);
        }
        match self.launcher.launch(run, &json).await {
            Ok(info) => {
                if let (Some(name), Some(hash)) = (&info.job_name, &info.upload_token_hash) {
                    if !self
                        .store
                        .set_profile_launch(run.id, name, hash, info.image.as_deref())
                        .await?
                    {
                        self.drop_job(run, name).await;
                        return Ok(Started::Cancelled);
                    }
                }
                Ok(Started::Launched)
            }
            Err(error) => {
                warn!(run_id = run.id, ticker = %run.ticker, exchange_mic = %run.exchange_mic, %error, "cannot launch a profile Job");
                self.fail(run, &format!("launch: {error}")).await
            }
        }
    }

    /// Runs a pass every tick, and right away when `wake` is notified, until
    /// `shutdown` completes. A failed pass is logged and the loop goes on.
    pub async fn run(&self, wake: Arc<Notify>, shutdown: impl Future<Output = ()>) {
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            match self.pass().await {
                Ok(report) if report != ProfilePass::default() => {
                    info!(?report, "profile scheduler pass")
                }
                Ok(_) => {}
                Err(error) => warn!(%error, "profile scheduler pass failed"),
            }
            tokio::select! {
                () = &mut shutdown => return,
                () = wake.notified() => {}
                () = tokio::time::sleep(self.tick) => {}
            }
        }
    }
}
