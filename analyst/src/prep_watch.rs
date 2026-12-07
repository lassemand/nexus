//! Watches the preparation Jobs and tells the scheduler how each one ended,
//! so its retry logic runs. A kube watch is the fast path; a re-list every
//! [`RELIST_EVERY`] is the fallback, and it also finds running runs whose Job
//! is gone.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{StreamExt, TryStreamExt};
use k8s_openapi::api::batch::v1::Job;
use kube::api::{ListParams, WatchEvent, WatchParams};
use kube::Api;
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::clock::Clock;
use crate::launcher::{JOB_SELECTOR, RUN_ID_LABEL};
use crate::metrics;
use crate::profile::job::is_profile_job;
use crate::scheduler::{RunResult, Scheduler, SchedulerError};
use crate::store::{RunningRun, Store};

/// How often the Jobs are listed again, whatever the watch does.
pub const RELIST_EVERY: Duration = Duration::from_secs(60);
/// A running run with no Job is closed as `job_missing` only once it is this
/// old, so a launch in progress is never mistaken for a lost Job.
pub const MISSING_GRACE: Duration = Duration::from_secs(120);
/// How long the server keeps one watch open.
const WATCH_TIMEOUT_SECS: u32 = 290;
/// The least time between two watches, so a watch that ends at once does not spin.
const MIN_WATCH_INTERVAL: Duration = Duration::from_secs(1);
/// How long to wait after the Kubernetes API failed.
const ERROR_BACKOFF: Duration = Duration::from_secs(5);

/// Where a preparation Job is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    /// Not finished.
    Running,
    /// It completed.
    Succeeded,
    /// It failed, with Kubernetes' reason and message.
    Failed(String),
    /// It ran past `activeDeadlineSeconds`.
    TimedOut,
}

/// How a Job ended, from its status conditions. `FailureTarget` and
/// `SuccessCriteriaMet` count as soon as they appear, before the pod is gone.
pub fn job_state(job: &Job) -> JobState {
    let Some(status) = job.status.as_ref() else {
        return JobState::Running;
    };
    for condition in status.conditions.iter().flatten() {
        if condition.status != "True" {
            continue;
        }
        match condition.type_.as_str() {
            "Failed" | "FailureTarget" => {
                let reason = condition.reason.clone().unwrap_or_default();
                if reason == "DeadlineExceeded" {
                    return JobState::TimedOut;
                }
                let message = condition.message.clone().unwrap_or_default();
                let detail = match (reason.is_empty(), message.is_empty()) {
                    (true, true) => "job failed".to_owned(),
                    (false, true) => reason,
                    (true, false) => message,
                    (false, false) => format!("{reason}: {message}"),
                };
                return JobState::Failed(detail);
            }
            "Complete" | "SuccessCriteriaMet" => return JobState::Succeeded,
            _ => {}
        }
    }
    if status.succeeded.unwrap_or(0) > 0 {
        return JobState::Succeeded;
    }
    JobState::Running
}

/// The run a Job prepares for, from its label.
pub fn run_id_of(job: &Job) -> Option<i64> {
    job.metadata
        .labels
        .as_ref()?
        .get(RUN_ID_LABEL)?
        .parse()
        .ok()
}

/// The watcher could not read the Jobs or the runs.
#[derive(Debug, Error)]
pub enum WatchError {
    /// The Kubernetes API failed.
    #[error("kubernetes: {0}")]
    Kube(#[from] kube::Error),
    /// The analyst's database failed.
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    /// The scheduler failed.
    #[error("scheduler: {0}")]
    Scheduler(#[from] SchedulerError),
}

/// What a reconciliation did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Jobs listed.
    pub jobs: usize,
    /// Runs closed because their Job ended.
    pub finished: u32,
    /// Runs closed because their Job is gone.
    pub missing: u32,
    /// Running runs whose Job is still running.
    pub watched: u32,
}

/// Follows the preparation Jobs and reports each one's end to the scheduler.
pub struct PrepWatcher {
    jobs: Api<Job>,
    store: Store,
    scheduler: Arc<Scheduler>,
    clock: Arc<dyn Clock>,
    seen: Mutex<HashSet<String>>,
}

impl PrepWatcher {
    /// A watcher of the Jobs in `namespace`.
    pub fn new(
        client: kube::Client,
        namespace: &str,
        store: Store,
        scheduler: Arc<Scheduler>,
        clock: Arc<dyn Clock>,
    ) -> PrepWatcher {
        PrepWatcher {
            jobs: Api::namespaced(client, namespace),
            store,
            scheduler,
            clock,
            seen: Mutex::new(HashSet::new()),
        }
    }

    fn seen(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner())
    }

    async fn finish(
        &self,
        run_id: i64,
        result: RunResult,
        detail: &str,
    ) -> Result<bool, WatchError> {
        match self
            .scheduler
            .finish_run(run_id, result, Some(detail))
            .await
        {
            Ok(()) => Ok(true),
            Err(SchedulerError::NotRunning(_)) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Handles one Job. A finished Job closes its run if the run is still
    /// running; a run already closed is left alone. Each Job is counted in
    /// `analyst_prep_jobs_finished_total` once; with `count_closed` false
    /// (the startup reconciliation) only Jobs whose run it closes are counted.
    /// Returns whether it closed the run.
    pub async fn handle(&self, job: &Job, count_closed: bool) -> Result<bool, WatchError> {
        if is_profile_job(job) {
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
        let result = self.close_for(job, &name, &state).await;
        match result {
            Ok(Some(outcome)) => {
                metrics::prep_job_finished(outcome);
                Ok(true)
            }
            Ok(None) => {
                if count_closed {
                    metrics::prep_job_finished(match state {
                        JobState::Succeeded => "succeeded",
                        JobState::TimedOut => "timed_out",
                        _ => "failed",
                    });
                }
                Ok(false)
            }
            Err(error) => {
                self.seen().remove(&name);
                Err(error)
            }
        }
    }

    async fn close_for(
        &self,
        job: &Job,
        name: &str,
        state: &JobState,
    ) -> Result<Option<&'static str>, WatchError> {
        let Some(run_id) = run_id_of(job) else {
            warn!(job_name = %name, "a preparation Job has no run id label");
            return Ok(None);
        };
        let Some(run) = self.store.running_run(run_id).await? else {
            return Ok(None);
        };
        if run.job_name.as_deref().is_some_and(|stored| stored != name) {
            return Ok(None);
        }
        let (result, detail, outcome) = match state {
            JobState::Running => return Ok(None),
            JobState::Succeeded => (RunResult::Failed, "no_upload".to_owned(), "no_upload"),
            JobState::Failed(reason) => (RunResult::Failed, reason.clone(), "failed"),
            JobState::TimedOut => (
                RunResult::TimedOut,
                "DeadlineExceeded".to_owned(),
                "timed_out",
            ),
        };
        if !self.finish(run_id, result, &detail).await? {
            return Ok(None);
        }
        info!(job_name = %name, run_id, outcome, %detail, "preparation Job ended: run closed");
        Ok(Some(outcome))
    }

    async fn close_missing(&self, run: &RunningRun) -> Result<bool, WatchError> {
        if !self
            .finish(run.id, RunResult::Failed, "job_missing")
            .await?
        {
            return Ok(false);
        }
        metrics::prep_job_finished("job_missing");
        warn!(run_id = run.id, job_name = ?run.job_name, "a running preparation has no Job: run closed");
        Ok(true)
    }

    async fn sweep(
        &self,
        grace: Duration,
        count_closed: bool,
    ) -> Result<(ReconcileReport, String), WatchError> {
        let list = self
            .jobs
            .list(&ListParams::default().labels(JOB_SELECTOR))
            .await?;
        let version = list.metadata.resource_version.clone().unwrap_or_default();
        let mut report = ReconcileReport {
            jobs: list.items.len(),
            ..ReconcileReport::default()
        };
        let names: HashSet<String> = list
            .items
            .iter()
            .filter_map(|job| job.metadata.name.clone())
            .collect();
        self.seen().retain(|name| names.contains(name));
        let mut by_run: HashMap<i64, Vec<&Job>> = HashMap::new();
        for job in &list.items {
            if let Some(run_id) = run_id_of(job) {
                by_run.entry(run_id).or_default().push(job);
            }
        }
        for job in &list.items {
            if self.handle(job, count_closed).await? {
                report.finished += 1;
            }
        }
        let now = self.clock.now();
        let grace = chrono::Duration::from_std(grace).unwrap_or(chrono::Duration::MAX);
        for run in self.store.running_runs().await? {
            let jobs = by_run.get(&run.id).map(Vec::as_slice).unwrap_or_default();
            let has_job = jobs.iter().any(|job| match &run.job_name {
                Some(stored) => job.metadata.name.as_deref() == Some(stored.as_str()),
                None => true,
            });
            if has_job {
                report.watched += 1;
            } else if now - run.started_at >= grace && self.close_missing(&run).await? {
                report.missing += 1;
            }
        }
        Ok((report, version))
    }

    /// The startup reconciliation, before the scheduler starts anything: every
    /// running run whose Job is missing is closed as `job_missing`, every one
    /// whose Job finished is closed by how it ended, and the rest are watched.
    pub async fn reconcile(&self) -> Result<ReconcileReport, WatchError> {
        let (report, _) = self.sweep(Duration::ZERO, false).await?;
        info!(?report, "preparation runs reconciled with their Jobs");
        Ok(report)
    }

    /// One re-list: every listed Job is handled, and running runs older than
    /// [`MISSING_GRACE`] with no Job are closed. Returns the list's resource
    /// version.
    pub async fn relist(&self) -> Result<(ReconcileReport, String), WatchError> {
        self.sweep(MISSING_GRACE, true).await
    }

    pub(crate) async fn on_event(&self, event: WatchEvent<Job>) -> bool {
        match event {
            WatchEvent::Added(job) | WatchEvent::Modified(job) => {
                if let Err(error) = self.handle(&job, true).await {
                    warn!(%error, job_name = ?job.metadata.name, "cannot handle a preparation Job");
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
                debug!(code = status.code, reason = %status.reason, "the Job watch ended");
                false
            }
        }
    }

    /// Re-lists, then watches from the list's version, every [`RELIST_EVERY`]
    /// and whenever the watch ends, until `shutdown` completes.
    pub async fn run(&self, shutdown: impl Future<Output = ()>) {
        follow(&self.jobs, JOB_SELECTOR, self, shutdown).await;
    }
}

#[async_trait]
impl JobFollower for PrepWatcher {
    async fn relist(&self) -> Result<String, WatchError> {
        let (report, version) = PrepWatcher::relist(self).await?;
        debug!(?report, "preparation Jobs re-listed");
        Ok(version)
    }

    async fn on_event(&self, event: WatchEvent<Job>) -> bool {
        PrepWatcher::on_event(self, event).await
    }
}

/// What [`follow`] needs of a watcher of Jobs.
#[async_trait]
pub(crate) trait JobFollower: Send + Sync {
    /// Handles every listed Job and returns the list's resource version.
    async fn relist(&self) -> Result<String, WatchError>;
    /// Handles one watch event; false ends the watch.
    async fn on_event(&self, event: WatchEvent<Job>) -> bool;
}

/// Re-lists, then watches the Jobs matching `selector` from the list's
/// version, every [`RELIST_EVERY`] and whenever the watch ends, until
/// `shutdown` completes. The re-list is the fallback of the watch.
pub(crate) async fn follow(
    jobs: &Api<Job>,
    selector: &str,
    follower: &dyn JobFollower,
    shutdown: impl Future<Output = ()>,
) {
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let version = match follower.relist().await {
            Ok(version) => version,
            Err(error) => {
                warn!(%error, "cannot re-list the Jobs");
                tokio::select! {
                    () = &mut shutdown => return,
                    () = tokio::time::sleep(ERROR_BACKOFF) => continue,
                }
            }
        };
        let next_relist = tokio::time::sleep(RELIST_EVERY);
        let mut next_relist = std::pin::pin!(next_relist);
        let params = WatchParams::default()
            .labels(selector)
            .timeout(WATCH_TIMEOUT_SECS);
        let started = tokio::time::Instant::now();
        match jobs.watch(&params, &version).await {
            Ok(stream) => {
                let mut stream = stream.boxed();
                loop {
                    tokio::select! {
                        () = &mut shutdown => return,
                        () = &mut next_relist => break,
                        event = stream.try_next() => match event {
                            Ok(Some(event)) => {
                                if !follower.on_event(event).await {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(error) => {
                                warn!(%error, "the Job watch failed");
                                break;
                            }
                        },
                    }
                }
            }
            Err(error) => {
                warn!(%error, "cannot watch the Jobs");
                tokio::select! {
                    () = &mut shutdown => return,
                    () = tokio::time::sleep(ERROR_BACKOFF) => {}
                }
            }
        }
        let elapsed = started.elapsed();
        if elapsed < MIN_WATCH_INTERVAL {
            tokio::select! {
                () = &mut shutdown => return,
                () = tokio::time::sleep(MIN_WATCH_INTERVAL - elapsed) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::batch::v1::{JobCondition, JobStatus};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use std::collections::BTreeMap;

    fn job(conditions: &[(&str, &str, Option<&str>)], succeeded: Option<i32>) -> Job {
        Job {
            metadata: ObjectMeta {
                name: Some("analyst-prep-1-abcdef".into()),
                labels: Some(BTreeMap::from([(RUN_ID_LABEL.to_owned(), "1".to_owned())])),
                ..ObjectMeta::default()
            },
            spec: None,
            status: Some(JobStatus {
                conditions: Some(
                    conditions
                        .iter()
                        .map(|(type_, status, reason)| JobCondition {
                            type_: (*type_).into(),
                            status: (*status).into(),
                            reason: reason.map(str::to_owned),
                            message: reason.map(|_| "details".to_owned()),
                            ..JobCondition::default()
                        })
                        .collect(),
                ),
                succeeded,
                ..JobStatus::default()
            }),
        }
    }

    #[test]
    fn job_states_from_conditions() {
        assert_eq!(job_state(&job(&[], None)), JobState::Running);
        assert_eq!(
            job_state(&job(&[("Failed", "False", Some("X"))], None)),
            JobState::Running
        );
        assert_eq!(
            job_state(&job(&[("Complete", "True", None)], Some(1))),
            JobState::Succeeded
        );
        assert_eq!(
            job_state(&job(&[("SuccessCriteriaMet", "True", None)], None)),
            JobState::Succeeded
        );
        assert_eq!(job_state(&job(&[], Some(1))), JobState::Succeeded);
        assert_eq!(
            job_state(&job(
                &[("Failed", "True", Some("BackoffLimitExceeded"))],
                None
            )),
            JobState::Failed("BackoffLimitExceeded: details".into())
        );
        assert_eq!(
            job_state(&job(
                &[("FailureTarget", "True", Some("DeadlineExceeded"))],
                None
            )),
            JobState::TimedOut
        );
        assert_eq!(
            job_state(&job(&[("Failed", "True", Some("DeadlineExceeded"))], None)),
            JobState::TimedOut
        );
        assert_eq!(
            job_state(&job(&[("Failed", "True", None)], None)),
            JobState::Failed("job failed".into())
        );
    }

    #[test]
    fn the_run_id_comes_from_the_label() {
        assert_eq!(run_id_of(&job(&[], None)), Some(1));
        let mut unlabelled = job(&[], None);
        unlabelled.metadata.labels = None;
        assert_eq!(run_id_of(&unlabelled), None);
    }
}
