//! Image releases that failed (NEX-387): which images a finished run of a
//! release workflow released or failed to release, the ticket of a failure and
//! the comment that says the image was released after all.
//!
//! A run is seen through GitHub's `workflow_run` webhook, or by a poll that
//! reads on from a stored watermark. The watermark moves only past runs that
//! were handled, so what an error or a stopped conductor left over is done by
//! a later poll.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use chrono::Utc;

use super::github::{ArchitectGithub, RunJob, WorkflowRun};
use super::store::{self, Job, NewJob};
use super::{Architect, Kind};
use crate::github_api::GithubApiError;

/// Title of the notice in which `release-image.yml` names what it releases.
const PLAN_NOTICE: &str = "release-plan";

/// The image a tag without an image name (`v1.2.3`) releases.
const UNNAMED_IMAGE: &str = "nexus";

/// How far the watermark stays behind a poll, for runs GitHub lists late.
const POLL_OVERLAP: chrono::Duration = chrono::Duration::minutes(10);

/// How a release ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseEnd {
    Released,
    Failed,
    /// Cancelled, or there was nothing to release.
    Neither,
}

/// One image in a run of a release workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub image: String,
    /// `None` when it failed before the version was planned.
    pub version: Option<String>,
    pub end: ReleaseEnd,
    /// The image's jobs in the run.
    pub jobs: Vec<RunJob>,
}

impl Release {
    /// `<image> <version>`, as tickets and comments name it.
    pub fn name(&self) -> String {
        let version = self.version.as_deref().unwrap_or("unknown version");
        format!("{} {version}", self.image)
    }
}

/// The ticket key of an image's releases.
pub fn release_key(image: &str) -> String {
    format!("release-{image}")
}

/// The page of one attempt of a run.
pub fn run_url(repo: &str, run: u64, attempt: u64) -> String {
    format!("https://github.com/{repo}/actions/runs/{run}/attempts/{attempt}")
}

/// The run and attempt a `release-failed` job is about.
pub fn run_of(job: &Job) -> Option<(u64, u64)> {
    let (run, attempt) = job.subject.split_once('/')?;
    Some((run.parse().ok()?, attempt.parse().ok()?))
}

fn is_image(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn is_version(text: &str) -> bool {
    let parts: Vec<_> = text.split('.').collect();
    parts.len() == 3 && parts.iter().all(|p| p.parse::<u32>().is_ok())
}

/// The image and version a release tag names: `v1.2.3`, `<image>-v1.2.3`.
fn from_tag(tag: &str) -> Option<(String, String)> {
    let (image, version) = match tag.rsplit_once("-v") {
        Some(named) => named,
        None => (UNNAMED_IMAGE, tag.strip_prefix('v')?),
    };
    (is_image(image) && is_version(version)).then(|| (image.into(), version.into()))
}

/// The image and version of the plan's notice,
/// `image=<image> version=<version> tag=<tag>`.
fn from_notice(message: &str) -> Option<(String, Option<String>)> {
    let get = |key: &str| {
        message
            .split_whitespace()
            .find_map(|word| word.strip_prefix(key)?.strip_prefix('='))
    };
    let image = get("image").filter(|image| is_image(image))?;
    let version = get("version").filter(|version| is_version(version));
    Some((image.into(), version.map(str::to_string)))
}

/// The planning job of `release-image.yml`, in a run that calls it.
pub(super) fn is_plan(job: &RunJob) -> bool {
    job.name.ends_with(" / plan")
}

fn end_of(jobs: &[RunJob]) -> ReleaseEnd {
    let any = |ends: &[&str]| {
        jobs.iter()
            .any(|j| ends.contains(&j.conclusion.as_deref().unwrap_or_default()))
    };
    let built = |j: &RunJob| !is_plan(j) && j.conclusion.as_deref() == Some("success");
    if any(&["failure", "timed_out", "startup_failure"]) {
        ReleaseEnd::Failed
    } else if !any(&["cancelled"]) && jobs.iter().any(built) {
        ReleaseEnd::Released
    } else {
        ReleaseEnd::Neither
    }
}

/// What the plan of `caller` said it releases. A rerun of only the failed jobs
/// does not plan again, so earlier attempts are asked too.
async fn planned(
    github: &dyn ArchitectGithub,
    repo: &str,
    (run, attempt): (u64, u64),
    caller: &str,
    jobs: &[RunJob],
) -> Result<Option<(String, Option<String>)>, GithubApiError> {
    let name = format!("{caller} / plan");
    for earlier in (1..=attempt).rev() {
        let fetched;
        let jobs = if earlier == attempt {
            jobs
        } else {
            fetched = github.run_jobs(repo, run, earlier).await?;
            &fetched
        };
        let Some(plan) = jobs.iter().find(|j| j.name == name) else {
            continue;
        };
        let notices = github.annotations(repo, plan.id).await?;
        let found = notices
            .iter()
            .filter(|n| n.title.as_deref() == Some(PLAN_NOTICE))
            .find_map(|n| from_notice(n.message.as_deref()?));
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

/// The images an attempt of a run released or failed to release. A dry run
/// prints no plan notice, and neither does an image with nothing to release.
/// `automatic` says the run cannot be a dry run: then a failure without a
/// notice (the plan's runner was lost) counts for the image the job is named
/// after.
pub async fn releases(
    github: &dyn ArchitectGithub,
    repo: &str,
    run: u64,
    attempt: u64,
    automatic: bool,
) -> Result<Vec<Release>, GithubApiError> {
    let jobs = github.run_jobs(repo, run, attempt).await?;
    let tag = jobs.first().and_then(|j| j.head_branch.as_deref());
    if let Some((image, version)) = tag.and_then(from_tag) {
        return Ok(vec![Release {
            image,
            version: Some(version),
            end: end_of(&jobs),
            jobs,
        }]);
    }
    let mut callers: Vec<(String, Vec<RunJob>)> = Vec::new();
    for job in &jobs {
        let Some((caller, _)) = job.name.split_once(" / ") else {
            continue;
        };
        match callers.iter_mut().find(|(name, _)| name == caller) {
            Some((_, group)) => group.push(job.clone()),
            None => callers.push((caller.into(), vec![job.clone()])),
        }
    }
    let mut out = Vec::new();
    for (caller, group) in callers {
        let end = end_of(&group);
        if end == ReleaseEnd::Neither {
            continue;
        }
        let plan = planned(github, repo, (run, attempt), &caller, &jobs).await?;
        let lost = automatic && end == ReleaseEnd::Failed && is_image(&caller);
        let Some((image, version)) = plan.or(lost.then_some((caller, None))) else {
            continue;
        };
        out.push(Release {
            image,
            version,
            end,
            jobs: group,
        });
    }
    Ok(out)
}

impl Architect {
    /// A run of some workflow finished. Anything but a release from `main` or
    /// of a release tag is ignored; what fails here is left to the poll.
    pub async fn on_run(&self, repo: &str, run: &WorkflowRun) {
        if !repo.eq_ignore_ascii_case(&self.config.repo) || !self.is_release(run) {
            return;
        }
        if let Err(e) = self.handle_run(run).await {
            tracing::warn!(run = run.id, attempt = run.run_attempt, error = %e, "the release run is not handled yet; the next poll tries again");
        }
    }

    fn is_release(&self, run: &WorkflowRun) -> bool {
        let path = run.path.split('@').next().unwrap_or_default();
        let file = path.rsplit('/').next().unwrap_or_default();
        let branch = run.head_branch.as_deref().unwrap_or_default();
        self.config.release_workflows.iter().any(|w| w == file)
            && (branch == "main" || (run.event == "push" && from_tag(branch).is_some()))
    }

    async fn handle_run(&self, run: &WorkflowRun) -> Result<(), String> {
        let _one_at_a_time = self.handling_run.lock().await;
        let attempt = run.run_attempt;
        let database = |e: sqlx::Error| e.to_string();
        if store::run_seen(&self.pool, run.id, attempt, "")
            .await
            .map_err(database)?
        {
            return Ok(());
        }
        let repo = &self.config.repo;
        let automatic = run.event == "workflow_run";
        let found = match run.conclusion.as_deref() {
            Some("skipped") => Vec::new(),
            _ => releases(self.github.as_ref(), repo, run.id, attempt, automatic)
                .await
                .map_err(|e| format!("its jobs could not be read: {e}"))?,
        };
        let mut left = None;
        for release in &found {
            let image = &release.image;
            if store::run_seen(&self.pool, run.id, attempt, image)
                .await
                .map_err(database)?
            {
                continue;
            }
            match self.handle_release(run, release).await {
                Ok(()) => store::mark_run_seen(&self.pool, run.id, attempt, image)
                    .await
                    .map_err(database)?,
                Err(e) => left = Some(format!("{image}: {e}")),
            }
        }
        if let Some(e) = left {
            return Err(e);
        }
        store::mark_run_seen(&self.pool, run.id, attempt, "")
            .await
            .map_err(database)?;
        let conclusion = run.conclusion.clone().unwrap_or_default();
        metrics::counter!("conductor_release_runs_seen_total", "conclusion" => conclusion)
            .increment(1);
        Ok(())
    }

    async fn handle_release(&self, run: &WorkflowRun, release: &Release) -> Result<(), String> {
        let key = release_key(&release.image);
        if release.end == ReleaseEnd::Failed {
            let job = NewJob {
                dedupe_key: key,
                kind: Kind::ReleaseFailed,
                subject: format!("{}/{}", run.id, run.run_attempt),
                repo: self.config.repo.clone(),
                pr_number: 0,
            };
            if store::enqueue(&self.pool, &job, Utc::now())
                .await
                .map_err(|e| e.to_string())?
            {
                tracing::info!(run = run.id, attempt = run.run_attempt, release = %release.name(), "release failed; architect job queued");
                self.wake.notify_one();
            }
            return Ok(());
        }
        if store::is_open(&self.pool, &key)
            .await
            .map_err(|e| e.to_string())?
        {
            return Err("the ticket of an earlier failure is still being written".into());
        }
        let url = run_url(&self.config.repo, run.id, run.run_attempt);
        let body = format!("Released {}: {url}", release.name());
        let told = self
            .comment_open(&key, &body)
            .await
            .map_err(|e| format!("its ticket could not be told of the release: {e}"))?;
        if !told.is_empty() {
            tracing::info!(%key, tickets = ?told, "image released");
        }
        Ok(())
    }

    /// Polls for release runs until shutdown.
    pub(super) async fn poll_releases(self: Arc<Self>) {
        while !self.shutting_down.load(Ordering::SeqCst) {
            if let Err(e) = self.poll_once().await {
                tracing::warn!(error = %e, "release runs are left over; the next poll tries again");
            }
            tokio::time::sleep(self.config.release_poll_interval).await;
        }
    }

    /// Handles the release runs that finished since the watermark, oldest
    /// first, and moves it when none is left over. The first poll ever only
    /// sets it, so old failures get no ticket.
    pub(super) async fn poll_once(&self) -> Result<(), String> {
        let started = Utc::now();
        let repo = &self.config.repo;
        let since = store::release_watermark(&self.pool, repo, started)
            .await
            .map_err(|e| e.to_string())?;
        let (mut runs, mut left) = (Vec::new(), None);
        for workflow in &self.config.release_workflows {
            match self.github.runs(repo, workflow, since).await {
                Ok(found) => runs.extend(found),
                Err(e) => left = Some(format!("{workflow}: {e}")),
            }
        }
        runs.retain(|run| run.updated_at >= since && self.is_release(run));
        runs.sort_by_key(|run| run.updated_at);
        for run in &runs {
            if let Err(e) = self.handle_run(run).await {
                left = Some(format!("run {}: {e}", run.id));
            }
        }
        match left {
            Some(e) => Err(e),
            None => store::move_release_watermark(&self.pool, repo, started - POLL_OVERLAP)
                .await
                .map_err(|e| e.to_string()),
        }
    }
}
