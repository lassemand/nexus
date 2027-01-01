//! Linear tickets written by the architect agent, one short session per job
//! (NEX-386).
//!
//! When every check on the head of a Dependabot pull request has completed,
//! [`Architect::on_checks`] queues a job if any check failed, or if all passed
//! and an update is a major one. A job runs one Claude Code session that
//! writes one ticket, or one comment on the ticket that is already open. The
//! ticket is found again by the marker in its description,
//! `<!-- architect-ticket:<dedupe_key> -->`.
//!
//! A failed release of an image gets a ticket the same way (NEX-387,
//! [`release`]).
//!
//! The session reads logs and text that anyone upstream may have written, so
//! everything that must hold is done by conductor or enforced by [`guard`]:
//! conductor collects the context, decides between a new ticket and a comment,
//! and afterwards checks in Linear what was written. The session has its own
//! uid, no shell, no GitHub credentials, and is never a session set.

pub mod cli;
pub mod context;
pub mod dependabot;
pub mod github;
pub mod guard;
pub mod linear;
pub mod prompt;
pub mod release;
pub mod session;
pub mod store;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::PgPool;
use tokio::sync::{Notify, Semaphore};

use crate::github_api::types::PullDetail;
use crate::linear_api::LinearApiError;
use crate::review::ci_gate::{classify, CheckRun, CommitChecks};
use crate::review::{parse_duration, PullRequest};
use crate::Accepted;
use dependabot::DEPENDABOT;
use github::ArchitectGithub;
use linear::{ArchitectLinear, Setup, Ticket};
use prompt::{IssueRef, Plan};
use release::{Release, ReleaseEnd};
use session::{ArchitectSession, Outcome};
use store::{Job, NewJob};

/// Attempts per job: the first and two retries.
pub const MAX_ATTEMPTS: i32 = 3;

/// Turns a session may take.
pub const MAX_TURNS: u32 = 30;

/// How often the queue is looked at when nothing wakes it.
const TICK: Duration = Duration::from_secs(30);

/// How long all jobs wait after a usage limit that names no reset time.
const LIMIT_PAUSE: chrono::Duration = chrono::Duration::minutes(30);

/// Longest pause after a usage limit, whatever reset time it names.
const LIMIT_PAUSE_MAX: chrono::Duration = chrono::Duration::hours(6);

/// Searches for a ticket after a session; Linear's search can lag.
const SEARCHES: usize = 4;

/// Attempts at the comment on a closed pull request's ticket.
const CLOSE_ATTEMPTS: u32 = 4;

/// Largest context file written for the session.
const MAX_CONTEXT_FILE: usize = 1024 * 1024;

/// Why a ticket is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// A check failed on a Dependabot pull request.
    DependabotCiFailed,
    /// A Dependabot pull request with a major update passed.
    DependabotMajor,
    /// The release of an image failed.
    ReleaseFailed,
}

impl Kind {
    /// Every kind.
    pub const ALL: [Kind; 3] = [
        Kind::DependabotCiFailed,
        Kind::DependabotMajor,
        Kind::ReleaseFailed,
    ];

    /// The name in the database, the prompt and the metrics.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::DependabotCiFailed => "dependabot-ci-failed",
            Kind::DependabotMajor => "dependabot-major",
            Kind::ReleaseFailed => "release-failed",
        }
    }

    /// The kind of this name.
    pub fn parse(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.as_str() == name)
    }

    /// The labels of a ticket of this kind.
    fn labels(self) -> &'static [&'static str] {
        match self {
            Kind::DependabotCiFailed | Kind::DependabotMajor => &["dependabot"],
            Kind::ReleaseFailed => &["release-failure"],
        }
    }
}

/// Command line and environment of the architect jobs.
#[derive(Debug, Clone, clap::Args)]
pub struct ArchitectArgs {
    /// Concurrent architect sessions, counted apart from every other limit.
    #[arg(long, env = "CONDUCTOR_MAX_ARCHITECT_SESSIONS", default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..))]
    pub max_architect_sessions: u16,

    /// How long one architect session may run: `20m`, `900s`, or plain minutes.
    #[arg(long, env = "CONDUCTOR_ARCHITECT_TIMEOUT", default_value = "20m", value_parser = parse_duration)]
    pub architect_timeout: Duration,

    /// Model of the architect sessions.
    #[arg(long, env = "CONDUCTOR_ARCHITECT_MODEL", default_value = "opus", value_parser = crate::dispatcher::parse_model)]
    pub architect_model: String,

    /// The workflow files whose runs release images.
    #[arg(
        long,
        env = "CONDUCTOR_RELEASE_WORKFLOWS",
        value_delimiter = ',',
        default_value = "release-auto.yml,release.yml,release-conductor.yml,release-analyst-prep.yml"
    )]
    pub release_workflows: Vec<String>,

    /// How often release runs the webhook missed are looked for.
    #[arg(long, env = "CONDUCTOR_RELEASE_POLL_INTERVAL", default_value = "10m", value_parser = parse_duration)]
    pub release_poll_interval: Duration,

    /// The uid switch that starts a session.
    #[arg(
        long,
        env = "CONDUCTOR_ARCHITECT_SWITCH",
        default_value = "/usr/local/libexec/conductor-architect-switch",
        hide = true
    )]
    pub architect_switch: PathBuf,

    /// The uid the switch becomes.
    #[arg(
        long,
        env = "CONDUCTOR_ARCHITECT_UID",
        default_value_t = 1002,
        hide = true
    )]
    pub architect_uid: u32,

    /// Where job folders are made; compiled into the switch.
    #[arg(
        long,
        env = "CONDUCTOR_ARCHITECT_JOBS",
        default_value = "/data/architect/jobs",
        hide = true
    )]
    pub architect_jobs: PathBuf,
}

/// Settings of [`Architect`].
#[derive(Debug, Clone)]
pub struct ArchitectConfig {
    /// `owner/name` of the repository whose pull requests are handled.
    pub repo: String,
    /// The clone whose `origin/main` the checkout is taken from.
    pub repo_root: PathBuf,
    /// Where job folders are made.
    pub jobs_dir: PathBuf,
    pub max_sessions: usize,
    /// Wait between two searches for a ticket.
    pub search_wait: Duration,
    /// The workflow files whose runs release images.
    pub release_workflows: Vec<String>,
    /// How often release runs are polled.
    pub release_poll_interval: Duration,
}

/// What [`Architect::on_checks`] made of a head with finished checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Noted {
    /// A job was queued.
    Queued,
    /// Nothing to do: checks unfinished, no ticket needed, or already queued.
    Nothing,
    /// GitHub or the database could not be read; the poll tries again.
    Unread,
}

/// How one attempt at a job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    Created(String),
    Commented(String),
    /// No ticket is needed any more.
    Moot(String),
    /// Failed; another attempt may help.
    Retry(String),
    /// Failed; another attempt cannot help.
    Failed(String),
    /// Claude's usage limit, with its reset time if known.
    Limited(Option<DateTime<Utc>>),
}

/// What a job is about, as it is when the job runs.
enum About {
    Pull(PullDetail),
    Release(Release),
}

impl About {
    fn title(&self) -> String {
        match self {
            About::Pull(pull) => pull.title.clone(),
            About::Release(release) => format!("Release failed: {}", release.name()),
        }
    }

    /// The lines of [`Plan::facts`].
    fn facts(&self, job: &Job) -> String {
        match self {
            About::Pull(pull) => format!(
                "- Pull request: #{} {}\n- Head commit: {}",
                job.pr_number, pull.url, job.subject
            ),
            About::Release(release) => {
                let (run, attempt) = release::run_of(job).unwrap_or_default();
                format!(
                    "- Failed release: {}\n- Run: {}",
                    release.name(),
                    release::run_url(&job.repo, run, attempt)
                )
            }
        }
    }
}

/// The ticket key of a Dependabot pull request.
pub fn dependabot_key(number: u64) -> String {
    format!("dependabot-pr-{number}")
}

/// Whether Dependabot opened this pull request from a branch of its own
/// repository.
pub fn is_dependabot(pr: &PullRequest) -> bool {
    pr.author == DEPENDABOT
        && pr
            .head_repo
            .as_deref()
            .is_some_and(|head| head.eq_ignore_ascii_case(&pr.repo))
}

fn count(kind: Kind, outcome: &'static str, by: u64) {
    metrics::counter!("conductor_architect_jobs_total", "kind" => kind.as_str(), "outcome" => outcome)
        .increment(by);
}

/// Queues and runs the architect jobs.
pub struct Architect {
    config: ArchitectConfig,
    pool: PgPool,
    github: Arc<dyn ArchitectGithub>,
    linear: Arc<dyn ArchitectLinear>,
    session: Arc<dyn ArchitectSession>,
    shutting_down: Arc<AtomicBool>,
    wake: Notify,
    slots: Arc<Semaphore>,
    paused_until: Mutex<Option<DateTime<Utc>>>,
    /// Heads that passed without a major update, by pull request, so the poll
    /// reads their commits once.
    settled: Mutex<HashMap<u64, String>>,
    /// Held while a release run is handled: the webhook and the poll can see
    /// the same one.
    handling_run: tokio::sync::Mutex<()>,
}

impl Architect {
    /// Builds the queue on conductor's database.
    pub fn new(
        config: ArchitectConfig,
        pool: PgPool,
        github: Arc<dyn ArchitectGithub>,
        linear: Arc<dyn ArchitectLinear>,
        session: Arc<dyn ArchitectSession>,
        shutting_down: Arc<AtomicBool>,
    ) -> Self {
        let slots = Arc::new(Semaphore::new(config.max_sessions));
        Self {
            config,
            pool,
            github,
            linear,
            session,
            shutting_down,
            wake: Notify::new(),
            slots,
            paused_until: Mutex::new(None),
            settled: Mutex::new(HashMap::new()),
            handling_run: tokio::sync::Mutex::default(),
        }
    }

    /// Looks at the checks of a Dependabot pull request's head and queues a
    /// job when they are all completed and call for a ticket. At most one job
    /// per head and kind is ever queued.
    pub async fn on_checks(&self, pr: &PullRequest, runs: &[CheckRun]) -> Noted {
        if !is_dependabot(pr) || !pr.repo.eq_ignore_ascii_case(&self.config.repo) {
            return Noted::Nothing;
        }
        if runs.iter().any(|r| r.status != "completed") {
            return Noted::Nothing;
        }
        let failed = match classify(runs) {
            CommitChecks::Pending => return Noted::Nothing,
            CommitChecks::Failed(_) => true,
            CommitChecks::Green => false,
        };
        let updates = if failed {
            Vec::new()
        } else {
            let settled = |map: &HashMap<u64, String>| map.get(&pr.number) == Some(&pr.head_sha);
            if self.settled.lock().is_ok_and(|map| settled(&map)) {
                return Noted::Nothing;
            }
            match self.github.commits(&pr.repo, pr.number).await {
                Ok(commits) => dependabot::updates(&commits),
                Err(e) => {
                    tracing::warn!(repo = %pr.repo, pr = pr.number, error = %e, "cannot read what the pull request updates");
                    return Noted::Unread;
                }
            }
        };
        let Some(kind) = dependabot::decide(failed, &updates) else {
            tracing::info!(repo = %pr.repo, pr = pr.number, head = %pr.head_sha, "checks passed and no dependency is a major update; no ticket");
            if let Ok(mut map) = self.settled.lock() {
                map.insert(pr.number, pr.head_sha.clone());
            }
            return Noted::Nothing;
        };
        let job = NewJob {
            dedupe_key: dependabot_key(pr.number),
            kind,
            subject: pr.head_sha.clone(),
            repo: pr.repo.clone(),
            pr_number: pr.number,
        };
        match store::enqueue(&self.pool, &job, Utc::now()).await {
            Ok(true) => {
                tracing::info!(repo = %pr.repo, pr = pr.number, head = %pr.head_sha, kind = kind.as_str(), "architect job queued");
                self.wake.notify_one();
                Noted::Queued
            }
            Ok(false) => Noted::Nothing,
            Err(e) => {
                tracing::error!(error = %e, "cannot queue the architect job");
                Noted::Unread
            }
        }
    }

    /// A Dependabot pull request was merged or closed: drops its waiting jobs
    /// and says so on its open ticket. A running job says it itself.
    pub async fn on_closed(&self, repo: &str, number: u64, merged: bool) -> Accepted {
        if !repo.eq_ignore_ascii_case(&self.config.repo) {
            return Accepted::Done;
        }
        let key = dependabot_key(number);
        if let Ok(mut map) = self.settled.lock() {
            map.remove(&number);
        }
        match store::drop_queued(&self.pool, &key, "the pull request was closed", Utc::now()).await
        {
            Ok(0) => {}
            Ok(n) => {
                tracing::info!(%key, jobs = n, "architect jobs dropped; the pull request was closed")
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot drop the architect jobs");
                return Accepted::Retry;
            }
        }
        match store::is_open(&self.pool, &key).await {
            Ok(true) => return Accepted::Done,
            Ok(false) => {}
            Err(e) => {
                tracing::error!(error = %e, "cannot read the architect jobs");
                return Accepted::Retry;
            }
        }
        self.note_closed(&key, number, merged).await;
        Accepted::Done
    }

    /// Comments on the open ticket of a closed pull request, if there is one.
    /// Changes nothing else.
    async fn note_closed(&self, key: &str, number: u64, merged: bool) {
        let body = format!("PR #{number} {}", if merged { "merged" } else { "closed" });
        let mut wait = self.config.search_wait;
        for attempt in 1..=CLOSE_ATTEMPTS {
            match self.comment_open(key, &body).await {
                Ok(found) => {
                    tracing::info!(%key, tickets = ?found, "pull request closed");
                    return;
                }
                Err(e) if attempt == CLOSE_ATTEMPTS => {
                    tracing::error!(%key, error = %e, "cannot comment on the closed pull request's ticket");
                }
                Err(e) => {
                    tracing::warn!(%key, error = %e, "cannot comment on the closed pull request's ticket yet");
                    tokio::time::sleep(wait).await;
                    wait *= 4;
                }
            }
        }
    }

    async fn comment_open(&self, key: &str, body: &str) -> Result<Vec<String>, LinearApiError> {
        let marker = prompt::marker_for(key).map_err(LinearApiError::Malformed)?;
        let found = self.linear.tickets(&marker).await?;
        for ticket in &found {
            self.linear.comment(&ticket.id, body).await?;
        }
        Ok(found.into_iter().map(|t| t.identifier).collect())
    }

    /// Runs the queue until shutdown.
    pub async fn run(self: Arc<Self>) {
        for kind in Kind::ALL {
            for outcome in ["created", "commented", "failed", "rate_limited"] {
                count(kind, outcome, 0);
            }
        }
        self.recover().await;
        tokio::spawn(Arc::clone(&self).poll_releases());
        while !self.shutting_down.load(Ordering::SeqCst) {
            self.start_due().await;
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(TICK) => {}
            }
        }
    }

    /// Puts jobs a stopped conductor left running back in the queue; the
    /// attempt stays spent, so a job that takes conductor down cannot loop.
    async fn recover(&self) {
        if let Ok(mut left) = tokio::fs::read_dir(&self.config.jobs_dir).await {
            while let Ok(Some(entry)) = left.next_entry().await {
                let _ = tokio::fs::remove_dir_all(entry.path()).await;
            }
        }
        let jobs = match store::interrupted(&self.pool).await {
            Ok(jobs) => jobs,
            Err(e) => {
                tracing::error!(error = %e, "cannot read the interrupted architect jobs");
                return;
            }
        };
        for job in jobs {
            self.settle(
                &job,
                End::Retry("conductor stopped during the session".into()),
            )
            .await;
        }
    }

    fn paused(&self) -> bool {
        self.paused_until
            .lock()
            .is_ok_and(|until| until.is_some_and(|until| Utc::now() < until))
    }

    /// Starts due jobs while there are free slots.
    async fn start_due(self: &Arc<Self>) {
        while !self.paused() {
            let Ok(slot) = Arc::clone(&self.slots).try_acquire_owned() else {
                break;
            };
            match store::claim(&self.pool, Utc::now()).await {
                Ok(Some(job)) => {
                    let this = Arc::clone(self);
                    tokio::spawn(async move {
                        this.run_job(job).await;
                        drop(slot);
                        this.wake.notify_one();
                    });
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::error!(error = %e, "cannot read the architect queue");
                    break;
                }
            }
        }
        match store::depth(&self.pool).await {
            Ok(depth) => metrics::gauge!("conductor_architect_queue_depth").set(depth as f64),
            Err(e) => tracing::error!(error = %e, "cannot read the architect queue's depth"),
        }
    }

    /// Runs one attempt and records how it ended.
    pub(crate) async fn run_job(&self, job: Job) {
        let started = std::time::Instant::now();
        tracing::info!(job = job.id, key = %job.dedupe_key, kind = job.kind.as_str(), attempt = job.attempts, "architect job started");
        let end = self.attempt(&job).await;
        metrics::histogram!("conductor_architect_job_seconds")
            .record(started.elapsed().as_secs_f64());
        let closed = match job.kind {
            Kind::ReleaseFailed => None,
            _ => match self.github.pull(&job.repo, job.pr_number).await {
                Ok(pull) if !pull.open => Some(pull.merged),
                _ => None,
            },
        };
        let end = match (end, closed) {
            (End::Retry(_) | End::Limited(_), Some(_)) => {
                End::Moot("the pull request was closed".into())
            }
            (end, _) => end,
        };
        self.settle(&job, end).await;
        if let Some(merged) = closed {
            self.note_closed(&job.dedupe_key, job.pr_number, merged)
                .await;
        }
    }

    /// Writes an attempt's end to the queue, the metrics and the log.
    async fn settle(&self, job: &Job, end: End) {
        let now = Utc::now();
        let (kind, key) = (job.kind.as_str(), &job.dedupe_key);
        let done = |issue, note| store::finish(&self.pool, job.id, "done", issue, note, now);
        let stored = match &end {
            End::Created(issue) => {
                count(job.kind, "created", 1);
                tracing::info!(job = job.id, %key, kind, %issue, "architect ticket created");
                done(Some(issue.as_str()), None).await
            }
            End::Commented(issue) => {
                count(job.kind, "commented", 1);
                tracing::info!(job = job.id, %key, kind, %issue, "architect ticket commented on");
                done(Some(issue.as_str()), None).await
            }
            End::Moot(why) => {
                tracing::info!(job = job.id, %key, kind, %why, "architect job no longer needed");
                done(None, Some(why.as_str())).await
            }
            End::Limited(resets_at) => {
                count(job.kind, "rate_limited", 1);
                let until = resets_at
                    .unwrap_or(now + LIMIT_PAUSE)
                    .clamp(now + chrono::Duration::minutes(1), now + LIMIT_PAUSE_MAX);
                if let Ok(mut paused) = self.paused_until.lock() {
                    *paused = Some(until);
                }
                tracing::warn!(job = job.id, %key, kind, %until, "Claude's usage limit; architect jobs wait");
                store::requeue(&self.pool, job.id, until, true, "Claude's usage limit", now).await
            }
            End::Retry(why) if job.attempts < MAX_ATTEMPTS => {
                let wait = chrono::Duration::minutes(if job.attempts <= 1 { 2 } else { 10 });
                tracing::warn!(job = job.id, %key, kind, attempt = job.attempts, error = %why, "architect job failed; it is tried again");
                store::requeue(&self.pool, job.id, now + wait, false, why, now).await
            }
            End::Retry(why) | End::Failed(why) => {
                count(job.kind, "failed", 1);
                tracing::error!(job = job.id, %key, kind, attempts = job.attempts, error = %why, "architect job failed; no ticket was filed or it is not as it should be");
                store::finish(&self.pool, job.id, "failed", None, Some(why), now).await
            }
        };
        if let Err(e) = stored {
            tracing::error!(job = job.id, error = %e, "cannot record the architect job's end");
        }
    }

    /// What the job is about now, or how it ends because that is gone.
    async fn about(&self, job: &Job) -> Result<About, End> {
        if job.kind == Kind::ReleaseFailed {
            let (run, attempt) = release::run_of(job)
                .ok_or_else(|| End::Failed(format!("{} is not a run", job.subject)))?;
            let found = release::releases(self.github.as_ref(), &job.repo, run, attempt, true)
                .await
                .map_err(|e| End::Retry(format!("the release run could not be read: {e}")))?;
            return found
                .into_iter()
                .find(|r| {
                    r.end == ReleaseEnd::Failed && release::release_key(&r.image) == job.dedupe_key
                })
                .map(About::Release)
                .ok_or_else(|| End::Retry("the run does not name the failed release".into()));
        }
        let pull = self
            .github
            .pull(&job.repo, job.pr_number)
            .await
            .map_err(|e| End::Retry(format!("the pull request could not be read: {e}")))?;
        if !pull.open {
            return Err(End::Moot("the pull request was closed".into()));
        }
        if !pull.head_sha.eq_ignore_ascii_case(&job.subject) {
            let why = format!("the pull request moved on to {}", pull.head_sha);
            return Err(End::Moot(why));
        }
        Ok(About::Pull(pull))
    }

    async fn attempt(&self, job: &Job) -> End {
        let about = match self.about(job).await {
            Ok(about) => about,
            Err(end) => return end,
        };
        let marker = match prompt::marker_for(&job.dedupe_key) {
            Ok(marker) => marker,
            Err(e) => return End::Failed(e),
        };
        let mut found = match self.linear.tickets(&marker).await {
            Ok(found) => found,
            Err(e) => return End::Retry(format!("Linear could not be searched: {e}")),
        };
        if found.len() > 1 {
            return End::Failed(several(&marker, &found));
        }
        let setup = match self.linear.setup(job.kind.labels()).await {
            Ok(setup) => setup,
            Err(e) => return End::Retry(format!("Linear is not set up for a ticket: {e}")),
        };
        let open = found.pop();
        if let Some(ticket) = &open {
            if self.is_ours(job, ticket).await {
                return self.finish_created(ticket, &setup).await;
            }
        }
        if let Err(e) = self.session.ready().await {
            return End::Retry(format!("no session can start: {e}"));
        }
        let name = format!("job-{}-{}", job.id, job.attempts);
        let dir = self.config.jobs_dir.join(&name);
        let end = match self
            .prepare(job, &about, &marker, open.as_ref(), &setup, &dir)
            .await
        {
            Ok(()) => match self.session.run(&name).await {
                Ok(outcome) => self.judge(&marker, open.as_ref(), &setup, &outcome).await,
                Err(e) => End::Retry(format!("the session could not start: {e}")),
            },
            Err(e) => End::Retry(e),
        };
        if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
            tracing::warn!(dir = %dir.display(), error = %e, "cannot remove the architect job's folder");
        }
        end
    }

    /// Whether an earlier attempt at this very job created the ticket and
    /// ended before that was recorded.
    async fn is_ours(&self, job: &Job, ticket: &Ticket) -> bool {
        if job.attempts <= 1 || ticket.created_at < job.created_at {
            return false;
        }
        match store::ticket_recorded(&self.pool, &ticket.identifier).await {
            Ok(recorded) => !recorded,
            Err(e) => {
                tracing::error!(error = %e, "cannot read the recorded tickets");
                false
            }
        }
    }

    /// Collects the context and writes the job's folder: `plan.json`,
    /// `prompt.md`, `context/` and `repo/`, readable by everyone and written
    /// by conductor's uid alone.
    async fn prepare(
        &self,
        job: &Job,
        about: &About,
        marker: &str,
        open: Option<&Ticket>,
        setup: &Setup,
        dir: &Path,
    ) -> Result<(), String> {
        let github = self.github.as_ref();
        let blocks = match about {
            About::Pull(pull) => context::collect(github, job, pull)
                .await
                .map_err(|e| format!("the context could not be read from GitHub: {e}"))?,
            About::Release(release) => context::collect_release(github, &job.repo, release).await,
        };
        let plan = Plan {
            kind: job.kind,
            marker: marker.to_string(),
            facts: about.facts(job),
            issue: open.map(|t| IssueRef {
                id: t.id.clone(),
                identifier: t.identifier.clone(),
            }),
            team_id: setup.team_id.clone(),
            state_id: setup.state_id.clone(),
            assignee_id: setup.assignee_id.clone(),
            labels: setup.labels.clone(),
            checkout: dir.join("repo").display().to_string(),
            context: dir.join("context").display().to_string(),
        };
        let written = async {
            let _ = tokio::fs::remove_dir_all(dir).await;
            tokio::fs::create_dir_all(dir.join("context")).await?;
            tokio::fs::create_dir(dir.join("repo")).await?;
            tokio::fs::write(dir.join("plan.json"), serde_json::to_vec(&plan)?).await?;
            let text = prompt::prompt_for(&plan, &about.title(), &blocks);
            tokio::fs::write(dir.join("prompt.md"), text).await?;
            for block in &blocks {
                let name = prompt::safe_name(&block.name).replace(' ', "-");
                let mut text = prompt::neutral(&block.text).into_bytes();
                text.truncate(MAX_CONTEXT_FILE);
                tokio::fs::write(dir.join("context").join(name), text).await?;
            }
            Ok::<_, std::io::Error>(())
        };
        written
            .await
            .map_err(|e| format!("the job's folder could not be written: {e}"))?;
        self.checkout(dir).await
    }

    /// Unpacks the files of `origin/main`, without a `.git`, as the job's
    /// `repo/`.
    async fn checkout(&self, dir: &Path) -> Result<(), String> {
        let root = &self.config.repo_root;
        let fetch = [
            "fetch",
            "--quiet",
            "origin",
            "+refs/heads/main:refs/remotes/origin/main",
        ];
        if let Err(e) = command("git", &fetch, root).await {
            tracing::warn!(error = %e, "cannot fetch main; the architect reads the last one fetched");
        }
        let tar = dir.join("repo.tar").display().to_string();
        let output = format!("--output={tar}");
        let archive = [
            "archive",
            "--format=tar",
            &output,
            "refs/remotes/origin/main",
        ];
        command("git", &archive, root).await?;
        command("tar", &["-xf", &tar, "-C", "repo"], dir).await?;
        let _ = tokio::fs::remove_file(&tar).await;
        command("chmod", &["-R", "a+rX,go-w", "."], dir).await
    }

    /// What the session did, checked in Linear.
    async fn judge(
        &self,
        marker: &str,
        open: Option<&Ticket>,
        setup: &Setup,
        outcome: &Outcome,
    ) -> End {
        for line in outcome.text.lines().filter(|l| !l.trim().is_empty()) {
            tracing::info!(line, "architect session said");
        }
        let how = outcome.describe();
        if outcome.rate_limited && !outcome.written {
            return End::Limited(outcome.resets_at);
        }
        if let Some(ticket) = open {
            if !outcome.written {
                return End::Retry(format!(
                    "the session did not comment on {}; {how}",
                    ticket.identifier
                ));
            }
            return match self.linear.tickets(marker).await {
                Ok(found) if found.len() > 1 => End::Failed(several(marker, &found)),
                Ok(_) => End::Commented(ticket.identifier.clone()),
                Err(e) => {
                    tracing::warn!(error = %e, "the ticket could not be checked after the comment");
                    End::Commented(ticket.identifier.clone())
                }
            };
        }
        let mut last_error = None;
        for search in 0..SEARCHES {
            if search > 0 {
                tokio::time::sleep(self.config.search_wait).await;
            }
            match self.linear.tickets(marker).await {
                Ok(found) if found.is_empty() => last_error = None,
                Ok(found) if found.len() > 1 => return End::Failed(several(marker, &found)),
                Ok(found) => {
                    if !outcome.healthy() {
                        tracing::warn!(issue = %found[0].identifier, "the ticket was written, but {how}");
                    }
                    return self.finish_created(&found[0], setup).await;
                }
                Err(e) => last_error = Some(e),
            }
        }
        End::Retry(match last_error {
            Some(e) => format!("the ticket could not be checked: {e}; {how}"),
            None => format!("no open ticket carries {marker}; {how}"),
        })
    }

    /// Puts a new ticket right where it is not as decided. The guard should
    /// have seen to that already.
    async fn finish_created(&self, ticket: &Ticket, setup: &Setup) -> End {
        let mut fields = Map::new();
        if ticket.state_type != "backlog" {
            fields.insert("stateId".into(), json!(setup.state_id));
        }
        if ticket.assignee_id.as_deref() != Some(&setup.assignee_id) {
            fields.insert("assigneeId".into(), json!(setup.assignee_id));
        }
        let mut wanted: Vec<_> = setup.labels.iter().map(|l| l.id.as_str()).collect();
        let mut has: Vec<_> = ticket.label_ids.iter().map(String::as_str).collect();
        wanted.sort_unstable();
        has.sort_unstable();
        if wanted != has {
            fields.insert("labelIds".into(), json!(wanted));
        }
        if !fields.is_empty() {
            let wrong: Vec<_> = fields.keys().cloned().collect();
            tracing::warn!(issue = %ticket.identifier, ?wrong, state = %ticket.state_name, "the ticket was created with the wrong fields; correcting them");
            if let Err(e) = self.linear.update(&ticket.id, Value::Object(fields)).await {
                return End::Retry(format!(
                    "{} was created with the wrong {} and could not be corrected: {e}",
                    ticket.identifier,
                    wrong.join(", ")
                ));
            }
        }
        End::Created(ticket.identifier.clone())
    }
}

fn several(marker: &str, found: &[Ticket]) -> String {
    let names: Vec<_> = found.iter().map(|t| t.identifier.as_str()).collect();
    format!("several open tickets carry {marker}: {}", names.join(", "))
}

async fn command(program: &str, args: &[&str], dir: &Path) -> Result<(), String> {
    let out = tokio::process::Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .await
        .map_err(|e| format!("{program} cannot run: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "{program} {} failed: {}",
        args.first().copied().unwrap_or_default(),
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;
