//! Watches the order-limit Jobs (NEX-350) and closes the run of each Job that ended without
//! a final upload; a failed or timed-out run queues its retry. The Job loop is the preparation watcher's
//! ([`crate::prep_watch::follow`]).

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use k8s_openapi::api::batch::v1::Job;
use kube::api::{ListParams, WatchEvent};
use kube::Api;
use tracing::{debug, info, warn};

use super::job::{is_order_job, order_run_id_of, ORDER_JOB_SELECTOR};
use super::runs::{OrderRun, OrderRuns, RunEnd};
use crate::clock::Clock;
use crate::launcher::delete_job;
use crate::metrics;
use crate::prep_watch::{follow, job_state, JobFollower, JobState, WatchError, MISSING_GRACE};
use crate::store::RunRecord;

/// Follows the order-limit Jobs.
pub struct OrderLimitWatcher {
    jobs: Api<Job>,
    runs: OrderRuns,
    clock: Arc<dyn Clock>,
    seen: Mutex<HashSet<String>>,
    pause: Option<Arc<crate::pause::ClaudePause>>,
}

impl OrderLimitWatcher {
    /// A watcher of the order-limit Jobs in `namespace`.
    pub fn new(
        client: kube::Client,
        namespace: &str,
        runs: OrderRuns,
        clock: Arc<dyn Clock>,
    ) -> OrderLimitWatcher {
        OrderLimitWatcher {
            jobs: Api::namespaced(client, namespace),
            runs,
            clock,
            seen: Mutex::new(HashSet::new()),
            pause: None,
        }
    }

    /// Gives the probe slot back when a run closes without an upload.
    pub fn with_pause(mut self, pause: Arc<crate::pause::ClaudePause>) -> OrderLimitWatcher {
        self.pause = Some(pause);
        self
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner())
    }

    async fn finish(
        &self,
        run: &OrderRun,
        end: RunEnd,
        outcome: &'static str,
        detail: &str,
    ) -> Result<bool, WatchError> {
        let now = self.clock.now();
        let ended = self
            .runs
            .finish(
                run.id,
                end,
                Some(detail),
                &RunRecord::default(),
                None,
                false,
                now,
            )
            .await?;
        let Some(ended) = ended else {
            return Ok(false);
        };
        metrics::order_limit_run_ended(&ended.run, outcome, now);
        if let Some(pause) = &self.pause {
            if let Err(error) = pause.release_run(run.started_at).await {
                warn!(%error, "cannot release the Claude probe slot");
            }
        }
        if let Some(retry) = ended.retry {
            info!(
                run_id = run.id,
                retry, "order-limit run failed: retry queued"
            );
        }
        Ok(true)
    }

    /// Handles one Job. A Job that ended closes its run if the run is still
    /// running (a run whose upload was accepted is already closed). Returns
    /// whether it closed the run.
    pub async fn handle(&self, job: &Job) -> Result<bool, WatchError> {
        if !is_order_job(job) {
            return Ok(false);
        }
        let state = job_state(job);
        if state == JobState::Running {
            return Ok(false);
        }
        let Some(name) = job.metadata.name.clone() else {
            return Ok(false);
        };
        if !self.seen().insert(name.clone()) {
            return Ok(false);
        }
        let closed = self.close_for(job, &name, &state).await;
        if closed.is_err() {
            self.seen().remove(&name);
        }
        closed
    }

    async fn close_for(&self, job: &Job, name: &str, state: &JobState) -> Result<bool, WatchError> {
        let Some(run_id) = order_run_id_of(job) else {
            warn!(job_name = %name, "a order-limit Job has no run id label");
            return Ok(false);
        };
        let Some(run) = self.runs.run(run_id).await? else {
            return Ok(false);
        };
        if run.status != "running" || run.job_name.as_deref().is_some_and(|stored| stored != name) {
            return Ok(false);
        }
        let (end, outcome, detail) = match state {
            JobState::Running => return Ok(false),
            JobState::Succeeded => (RunEnd::Failed, "no_upload", "no_upload".to_owned()),
            JobState::Failed(reason) => (RunEnd::Failed, "failed", reason.clone()),
            JobState::TimedOut => (RunEnd::TimedOut, "timed_out", "DeadlineExceeded".to_owned()),
        };
        if !self.finish(&run, end, outcome, &detail).await? {
            return Ok(false);
        }
        info!(job_name = %name, run_id, ticker = %run.ticker, outcome, %detail, "order-limit Job ended: run closed");
        Ok(true)
    }

    /// Lists the Jobs, handles each, deletes the Jobs of cancelled runs, and
    /// closes running runs whose Job is gone:
    /// one with a Job name once `grace` has passed, one that never got a Job
    /// name once it is that old too (the analyst stopped between claiming and
    /// launching).
    pub async fn sweep(&self, grace: Duration) -> Result<(u32, String), WatchError> {
        let list = self
            .jobs
            .list(&ListParams::default().labels(ORDER_JOB_SELECTOR))
            .await?;
        let version = list.metadata.resource_version.clone().unwrap_or_default();
        let names: HashSet<String> = list
            .items
            .iter()
            .filter(|job| is_order_job(job))
            .filter_map(|job| job.metadata.name.clone())
            .collect();
        self.seen().retain(|name| names.contains(name));
        let mut closed = 0;
        for job in &list.items {
            if self.handle(job).await? {
                closed += 1;
            }
        }
        self.delete_cancelled(&list.items).await?;
        let now = self.clock.now();
        let grace = chrono::Duration::from_std(grace).unwrap_or(chrono::Duration::MAX);
        for run in self.runs.running().await? {
            if now - run.started_at < grace {
                continue;
            }
            let (outcome, detail) = match &run.job_name {
                Some(name) if names.contains(name) => continue,
                Some(_) => ("job_missing", "job_missing"),
                None => ("launch_failed", "launch_lost"),
            };
            if self.finish(&run, RunEnd::Failed, outcome, detail).await? {
                warn!(run_id = run.id, job_name = ?run.job_name, outcome, "a running order-limit run has no Job: run closed");
                closed += 1;
            }
        }
        Ok((closed, version))
    }

    /// Deletes every listed Job whose run was cancelled (its company was
    /// unregistered while it ran, and the delete then failed or the analyst
    /// stopped before it). Returns how many it deleted.
    pub async fn delete_cancelled(&self, jobs: &[Job]) -> Result<u32, WatchError> {
        let ids: Vec<i64> = jobs
            .iter()
            .filter(|job| is_order_job(job))
            .filter_map(order_run_id_of)
            .collect();
        if ids.is_empty() {
            return Ok(0);
        }
        let mut deleted = 0;
        for run in self.runs.cancelled(&ids).await? {
            for job in jobs
                .iter()
                .filter(|job| is_order_job(job) && order_run_id_of(job) == Some(run.id))
            {
                let Some(name) = job.metadata.name.as_deref() else {
                    continue;
                };
                match delete_job(&self.jobs, name).await {
                    Ok(()) => {
                        warn!(run_id = run.id, ticker = %run.ticker, exchange_mic = %run.exchange_mic, job_name = %name, detail = ?run.detail, "a cancelled order-limit run still had a Job: Job deleted");
                        deleted += 1;
                    }
                    Err(error) => {
                        warn!(run_id = run.id, job_name = %name, %error, "cannot delete the Job of a cancelled order-limit run; the next sweep retries");
                    }
                }
            }
        }
        Ok(deleted)
    }

    /// The startup reconciliation: runs whose Job ended or vanished are closed.
    pub async fn reconcile(&self) -> Result<u32, WatchError> {
        let (closed, _) = self.sweep(Duration::ZERO).await?;
        info!(closed, "order-limit runs reconciled with their Jobs");
        Ok(closed)
    }

    /// Re-lists, then watches, until `shutdown` completes.
    pub async fn run(&self, shutdown: impl Future<Output = ()>) {
        follow(&self.jobs, ORDER_JOB_SELECTOR, self, shutdown).await;
    }
}

#[async_trait]
impl JobFollower for OrderLimitWatcher {
    async fn relist(&self) -> Result<String, WatchError> {
        let (closed, version) = self.sweep(MISSING_GRACE).await?;
        debug!(closed, "order-limit Jobs re-listed");
        Ok(version)
    }

    async fn on_event(&self, event: WatchEvent<Job>) -> bool {
        match event {
            WatchEvent::Added(job) | WatchEvent::Modified(job) => {
                if let Err(error) = self.handle(&job).await {
                    warn!(%error, job_name = ?job.metadata.name, "cannot handle a order-limit Job");
                }
                true
            }
            WatchEvent::Deleted(job) => {
                if let Some(name) = &job.metadata.name {
                    self.seen().remove(name);
                }
                true
            }
            WatchEvent::Bookmark(_) => true,
            WatchEvent::Error(status) => {
                debug!(code = status.code, reason = %status.reason, "the order-limit Job watch ended");
                false
            }
        }
    }
}
