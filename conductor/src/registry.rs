//! Persistent session registry: which Claude session serves which group.
//!
//! Backed by Postgres. Two processes touch it — the long-running
//! `conductor serve` and `conductor sessions ...` invoked through
//! `kubectl exec` — so every mutation runs inside a transaction holding a
//! registry-wide advisory lock.
//!
//! The lock is held only across a read-modify-write, never while a `claude`
//! process runs; a long run is represented by [`GroupState::Running`] instead.

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{postgres::PgRow, types::Json, PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::recovery::{self, LostCause, ResumeSettings};
use crate::tmux::SessionRuntime;
use crate::InboundEvent;

/// Environment variable holding the Postgres connection string.
pub const DATABASE_URL_ENV: &str = "DATABASE_URL";
/// Environment variable overriding the idle expiry window, in days.
pub const IDLE_DAYS_ENV: &str = "CONDUCTOR_IDLE_DAYS";
/// Days a group may sit idle before its session is considered expired.
pub const DEFAULT_IDLE_DAYS: i64 = 7;
/// How long a handled delivery is remembered. Longer than the webhook topic can
/// hold a message (its `retention.ms` plus `segment.ms`), so none is handled
/// twice even if the topic is read from its start again.
pub const SEEN_DELIVERY_DAYS: i64 = 8;
/// Longest a named group key may be.
const MAX_KEY_LEN: usize = 63;
/// How long a `Starting` group may lack its tmux session before reconcile gives
/// up on it; covers the gap between recording the state and tmux coming up.
const STARTING_GRACE_SECS: i64 = 30;
/// Tolerance when matching a recorded process start time against the live one.
#[cfg(target_os = "linux")]
const START_TIME_TOLERANCE: Duration = Duration::from_secs(2);

/// Key for the registry-wide advisory lock ("cond" in hex).
///
/// One lock for the whole registry rather than one per group: the deployment
/// runs a single replica, and coarse locking removes any chance of two
/// operations interleaving on related rows.
const REGISTRY_LOCK_KEY: i64 = 0x636F_6E64;

// ── time ─────────────────────────────────────────────────────────────────────

/// Source of the current time, injectable so tests need not sleep.
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> DateTime<Utc>;
}

/// Wall-clock time.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

// ── keys ─────────────────────────────────────────────────────────────────────

/// Start of every review set's name; no `session:` label may use it.
const REVIEW_SLUG_PREFIX: &str = "review-";

/// Identifies the session group an event belongs to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum GroupKey {
    /// From a single `session:<name>` label; shared by every issue so labelled.
    Named(String),
    /// An unlabelled issue, which gets a session of its own.
    Issue(String),
    /// A GitHub PR comment, whose group needs a branch lookup to resolve
    /// (NEX-130). Never used as a registry key.
    Unresolved,
    /// The automatic review of one Linear issue, keyed by its identifier, or
    /// of one Dependabot pull request, keyed by `dep-<repo>-pr-<n>`. Built only
    /// through [`GroupKey::review`], which validates it, and
    /// [`GroupKey::dependency_review`].
    Review(String),
}

impl GroupKey {
    /// Filesystem- and git-safe name for this group.
    ///
    /// Note two distinct keys can collide here: a named key `linear-nex-42` and
    /// the issue key `NEX-42` both slug to `linear-nex-42`, and would therefore
    /// share a group. Accepted rather than worked around, since the slug format
    /// is prescribed; naming a group `linear-*` is the thing to avoid.
    pub fn slug(&self) -> String {
        match self {
            GroupKey::Named(name) => name.clone(),
            GroupKey::Issue(identifier) => format!("linear-{}", identifier.to_lowercase()),
            GroupKey::Unresolved => "unresolved".to_string(),
            GroupKey::Review(identifier) => {
                format!("{REVIEW_SLUG_PREFIX}{}", identifier.to_lowercase())
            }
        }
    }

    /// The review set for a Linear issue, `review-<identifier>`, or `None` when
    /// the identifier would not make a safe directory and branch name.
    pub fn review(identifier: &str) -> Option<GroupKey> {
        let key = GroupKey::Review(identifier.to_string());
        is_valid_named_key(&key.slug()).then_some(key)
    }

    /// The review set for a dependency update's pull request,
    /// `review-dep-<repo>-pr-<n>`, with the repository cut to fit.
    pub fn dependency_review(repo: &str, number: u64) -> GroupKey {
        const PREFIX: &str = "dep-";
        let suffix = format!("-pr-{number}");
        let room = MAX_KEY_LEN - REVIEW_SLUG_PREFIX.len() - PREFIX.len() - suffix.len();
        let repo: String = repo
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .take(room)
            .collect();
        GroupKey::Review(format!("{PREFIX}{}{suffix}", repo.trim_end_matches('-')))
    }

    /// Whether this is a review set.
    pub fn is_review(&self) -> bool {
        matches!(self, GroupKey::Review(_))
    }
}

/// Whether `key` is usable as a directory name and git branch component.
///
/// Equivalent to `^[a-z0-9][a-z0-9-]{0,62}$`, hand-rolled to avoid a regex
/// dependency. Rejecting anything else is what keeps `..`, `/`, whitespace and
/// case-only collisions out of paths and branch names.
fn is_valid_named_key(key: &str) -> bool {
    if key.is_empty() || key.len() > MAX_KEY_LEN {
        return false;
    }
    let mut chars = key.chars();
    let first = chars.next().expect("non-empty");
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Derives the group key for an event.
///
/// Pure apart from logging: a malformed or ambiguous label is reported and then
/// falls back to a per-issue group, so a mislabelled ticket still gets worked
/// rather than being dropped.
pub fn group_key_for(event: &InboundEvent) -> GroupKey {
    match event {
        InboundEvent::LinearIssueTodo { issue, .. } => {
            linear_group_key(&issue.identifier, &issue.session_labels)
        }
        // Must map to the group its Todo event did, so it shares the rules.
        InboundEvent::LinearIssueClosed { issue, .. } => {
            linear_group_key(&issue.identifier, &issue.session_labels)
        }
        InboundEvent::GithubPrComment { .. }
        | InboundEvent::LinearIssueStateChanged { .. }
        | InboundEvent::ReviewCommand { .. }
        | InboundEvent::GithubChecksCompleted { .. }
        | InboundEvent::GithubMainChecksCompleted { .. }
        | InboundEvent::MainChecksFailed { .. }
        | InboundEvent::GithubPrPushed { .. }
        | InboundEvent::GithubPrReady { .. }
        | InboundEvent::DependabotPrClosed { .. }
        | InboundEvent::WorkflowRunCompleted { .. }
        | InboundEvent::PrChecksFailed { .. }
        | InboundEvent::PrChecksPassed { .. }
        | InboundEvent::ReviewFeedback { .. }
        | InboundEvent::DependencyReviewLabelled { .. }
        | InboundEvent::ResumeLost { .. } => GroupKey::Unresolved,
        InboundEvent::ReviewRequested { request } => GroupKey::Review(request.identifier.clone()),
        InboundEvent::DependencyReviewRequested { request } => {
            GroupKey::dependency_review(&request.pr.repo, request.pr.number)
        }
    }
}

/// The set an issue's Todo dispatch goes to, from its label names (all of
/// them; only `session:` labels count), by the same rules as the webhook.
pub fn issue_group_key(identifier: &str, labels: &[String]) -> GroupKey {
    linear_group_key(identifier, &crate::linear::session_labels(labels))
}

/// Group key for a Linear issue: one valid session label names the group,
/// anything else falls back to a per-issue group.
fn linear_group_key(identifier: &str, session_labels: &[String]) -> GroupKey {
    let fallback = || GroupKey::Issue(identifier.to_string());
    match session_labels {
        [] => fallback(),
        [only] => {
            let lowered = only.to_lowercase();
            if lowered.starts_with(REVIEW_SLUG_PREFIX) {
                tracing::warn!(
                    issue = %identifier,
                    label = %only,
                    "session labels starting with `review-` are reserved for review sets; \
                     falling back to a per-issue session"
                );
                fallback()
            } else if is_valid_named_key(&lowered) {
                GroupKey::Named(lowered)
            } else {
                tracing::warn!(
                    issue = %identifier,
                    label = %only,
                    "session label is not a valid group key \
                     (expected ^[a-z0-9][a-z0-9-]{{0,62}}$); \
                     falling back to a per-issue session"
                );
                fallback()
            }
        }
        many => {
            tracing::warn!(
                issue = %identifier,
                labels = ?many,
                "issue carries several session labels; \
                 falling back to a per-issue session"
            );
            fallback()
        }
    }
}

// ── records ──────────────────────────────────────────────────────────────────

/// What a group is doing right now.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum GroupState {
    /// No process running.
    Idle,
    /// A dispatched `claude` run is in progress.
    Running {
        pid: u32,
        /// Start time *of the process*, used to detect PID reuse.
        started_at: DateTime<Utc>,
    },
    /// An operator has attached to the session.
    Attached { pid: u32, started_at: DateTime<Utc> },

    // ── tmux model ───────────────────────────────────────────────────────────
    //
    // Driven by Claude Code hooks rather than process exit. The variants above
    // stay until the dispatcher moves over to these.
    /// No tmux session; the next dispatch or attach starts one.
    NoSession,
    /// tmux was started; waiting for the `SessionStart` hook.
    Starting { since: DateTime<Utc> },
    /// Claude is idle at its prompt.
    Ready {
        /// PID of the tmux pane's process; `0` when it could not be read.
        pane_pid: u32,
        since: DateTime<Utc>,
    },
    /// A prompt was pasted; waiting for the `UserPromptSubmit` hook.
    Delivering { since: DateTime<Utc>, event_id: i64 },
    /// A turn is running.
    Busy {
        since: DateTime<Utc>,
        /// The queued event being worked on; `None` when a human started the turn.
        delivered_event: Option<i64>,
    },
}

impl GroupState {
    /// Whether this is one of the tmux-model states.
    pub fn is_tmux(&self) -> bool {
        !matches!(
            self,
            GroupState::Idle | GroupState::Running { .. } | GroupState::Attached { .. }
        )
    }

    /// The process backing this state, if any.
    fn process(&self) -> Option<(u32, DateTime<Utc>)> {
        match self {
            GroupState::Idle
            | GroupState::NoSession
            | GroupState::Starting { .. }
            | GroupState::Ready { .. }
            | GroupState::Delivering { .. }
            | GroupState::Busy { .. } => None,
            GroupState::Running { pid, started_at } | GroupState::Attached { pid, started_at } => {
                Some((*pid, *started_at))
            }
        }
    }
}

/// A one-word name for a tmux-model state, for messages to an operator.
fn describe_tmux_state(state: &GroupState) -> &'static str {
    match state {
        GroupState::Starting { .. } => "starting",
        GroupState::Ready { .. } => "ready",
        GroupState::Delivering { .. } => "delivering",
        GroupState::Busy { .. } => "busy",
        _ => "no session",
    }
}

/// A Claude Code hook that moves a tmux-model group between states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    /// `SessionStart`.
    SessionStart,
    /// `UserPromptSubmit`: a turn began.
    UserPromptSubmit,
    /// `Stop`: the main agent finished responding.
    Stop,
    /// `SessionEnd`.
    SessionEnd,
}

/// The state a hook moves a group to, or `None` when the hook is out of order
/// and must be ignored.
///
/// Hooks are only honoured from tmux-model states, so a legacy `--print` run
/// (which fires hooks too once they are registered) is never disturbed.
/// `SessionStart` also fires for `/clear` and compaction, so it is ignored while
/// a turn is in flight.
pub fn state_after_hook(
    current: &GroupState,
    event: HookEvent,
    pane_pid: u32,
    now: DateTime<Utc>,
) -> Option<GroupState> {
    use GroupState::*;
    match (event, current) {
        (HookEvent::SessionStart, NoSession | Starting { .. } | Ready { .. }) => Some(Ready {
            pane_pid,
            since: now,
        }),
        (HookEvent::UserPromptSubmit, Delivering { event_id, .. }) => Some(Busy {
            since: now,
            delivered_event: Some(*event_id),
        }),
        (HookEvent::UserPromptSubmit, Starting { .. } | Ready { .. }) => Some(Busy {
            since: now,
            delivered_event: None,
        }),
        (HookEvent::Stop, Busy { .. }) => Some(Ready {
            pane_pid,
            since: now,
        }),
        (
            HookEvent::SessionEnd,
            Starting { .. } | Ready { .. } | Delivering { .. } | Busy { .. },
        ) => Some(NoSession),
        _ => None,
    }
}

/// How a run ended.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum RunResult {
    Exited {
        code: i32,
    },
    Signaled {
        signal: i32,
    },
    TimedOut,
    /// The interactive session never reported `SessionStart`.
    StartFailed,
    /// The turn finished normally (`Stop` hook).
    Completed,
    Killed {
        by: String,
    },
    Interrupted,
    /// The process vanished without an observed exit — typically a pod restart.
    Lost,
}

/// The outcome of the most recent run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunOutcome {
    #[serde(flatten)]
    pub result: RunResult,
    pub finished_at: DateTime<Utc>,
    pub duration: Duration,
    /// Model the run was started with (`--model`); `None` means Claude Code's
    /// default. Absent in outcomes recorded before this field existed.
    #[serde(default)]
    pub model: Option<String>,
}

/// Counts a finished run and records its duration.
fn record_run(outcome: &RunOutcome) {
    let result = match outcome.result {
        RunResult::Exited { .. } => "exited",
        RunResult::Signaled { .. } => "signaled",
        RunResult::TimedOut => "timed_out",
        RunResult::StartFailed => "start_failed",
        RunResult::Completed => "completed",
        RunResult::Killed { .. } => "killed",
        RunResult::Interrupted => "interrupted",
        RunResult::Lost => "lost",
    };
    metrics::counter!("conductor_runs_total", "result" => result).increment(1);
    metrics::histogram!("conductor_run_duration_seconds").record(outcome.duration.as_secs_f64());
}

/// An accepted event waiting to be dispatched.
///
/// Queued events live in the registry so a webhook that already received `200`
/// survives a pod restart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueuedEvent {
    /// Row id in `pending_events`; doubles as the event id in `Delivering`/`Busy`.
    #[serde(default)]
    pub id: i64,
    pub event: InboundEvent,
    pub received_at: DateTime<Utc>,
}

/// Everything known about one session group.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Group {
    pub key: GroupKey,
    /// Passed to `claude --session-id` on a fresh run, `--resume` thereafter.
    pub session_id: Uuid,
    /// False until a run has actually used `session_id`; resuming before then
    /// would fail, since the session does not exist yet.
    pub session_started: bool,
    pub state: GroupState,
    /// Empty until the dispatcher creates the worktree.
    pub worktree: PathBuf,
    /// Base ref the worktree should be created on.
    ///
    /// `None` means the usual behaviour: a fresh `agent/<slug>` branch from
    /// main. Set when the group exists to answer comments on an existing pull
    /// request, whose head branch the session must work on instead.
    pub worktree_ref: Option<String>,
    pub branches: BTreeSet<String>,
    pub issues: Vec<String>,
    pub pending: VecDeque<QueuedEvent>,
    /// Effective model of the last start or resume; `None` means no `--model`.
    #[serde(default)]
    pub model: Option<String>,
    /// Whether `model` came from the set's label rather than the global default.
    #[serde(default)]
    pub model_from_set: bool,
    pub last_active: DateTime<Utc>,
    pub last_run: Option<RunOutcome>,
    pub created_at: DateTime<Utc>,
    /// Set when a task in the group's set completed and the set should be
    /// checked for completeness.
    #[serde(default)]
    pub close_requested_at: Option<DateTime<Utc>>,
    /// Why the last automatic close was refused; blocks further automatic checks.
    #[serde(default)]
    pub close_blocked: Option<String>,
    /// Why delivery to this group is halted; cleared by an operator.
    #[serde(default)]
    pub delivery_blocked: Option<String>,
}

/// A Linear comment about a lost run, waiting to be posted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryNotice {
    pub id: i64,
    /// The Linear identifier.
    pub issue: String,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

/// How often one issue's turns were lost and resumed in a row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LostResumes {
    /// The set's slug.
    pub group: String,
    /// The Linear identifier, or `<repo>#<pr>` for a pull request comment.
    pub issue: String,
    /// Losses in a row, the last one included.
    pub attempts: u32,
    pub last_cause: LostCause,
    /// Whether the limit was reached and the issue is no longer resumed.
    pub given_up: bool,
}

/// An audit row for a group that has been closed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClosedGroup {
    pub slug: String,
    pub session_id: Uuid,
    pub issues: Vec<String>,
    pub branches: Vec<String>,
    /// `auto` or `manual`.
    pub mode: String,
    pub closed_at: DateTime<Utc>,
}

// ── process liveness ─────────────────────────────────────────────────────────

/// Whether a PID exists at all, ignoring identity.
fn pid_exists(pid: u32) -> bool {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;

    // `kill` treats 0 and negative pids as "a process group", not "a process",
    // so they must never reach it: pid 0 would report a dead run as alive.
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }

    match kill(Pid::from_raw(pid as i32), None) {
        Ok(()) => true,
        // Alive but owned by another user.
        Err(Errno::EPERM) => true,
        Err(_) => false,
    }
}

#[cfg(any(target_os = "linux", test))]
/// Extracts field 22 (`starttime`, in clock ticks since boot) from the contents
/// of `/proc/<pid>/stat`.
///
/// Field 2 is the executable name in parentheses and may itself contain spaces
/// and parentheses, so parsing starts after the *last* `)`.
fn parse_starttime_ticks(stat: &str) -> Option<u64> {
    let after_comm = stat.rsplit_once(')')?.1;
    // The remainder begins at field 3, so field 22 is index 19.
    after_comm.split_whitespace().nth(19)?.parse().ok()
}

/// Seconds since the epoch at which the system booted, from `/proc/stat`.
#[cfg(target_os = "linux")]
fn boot_time_secs() -> Option<i64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    stat.lines()
        .find_map(|l| l.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()
}

/// Wall-clock start time of a running process.
#[cfg(target_os = "linux")]
fn process_start_time(pid: u32) -> Option<DateTime<Utc>> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks = parse_starttime_ticks(&stat)?;
    let hz = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .filter(|v| *v > 0)? as u64;
    let boot = boot_time_secs()?;
    use chrono::TimeZone;
    Utc.timestamp_opt(boot + (ticks / hz) as i64, 0).single()
}

/// Whether the process behind a recorded PID is still the *same* process.
///
/// A bare `kill(pid, 0)` is not enough after a pod restart: every PID from the
/// previous container is gone and the kernel hands the low numbers straight back
/// out, so a stale record can easily point at an unrelated live process. On Linux
/// the recorded start time is therefore compared with the live one.
#[cfg(target_os = "linux")]
fn process_alive(pid: u32, recorded_start: DateTime<Utc>) -> bool {
    if !pid_exists(pid) {
        return false;
    }
    match process_start_time(pid) {
        Some(actual) => (actual - recorded_start)
            .to_std()
            .or_else(|_| (recorded_start - actual).to_std())
            .map(|d| d <= START_TIME_TOLERANCE)
            .unwrap_or(false),
        // Exists but unreadable: treat as alive rather than kill a real run.
        None => true,
    }
}

/// Fallback for local development on macOS.
///
/// `/proc` does not exist here, so PID reuse cannot be detected and a recycled
/// PID will be reported as alive. Acceptable because production is Linux and a
/// developer machine does not restart containers underneath the registry.
#[cfg(not(target_os = "linux"))]
fn process_alive(pid: u32, _recorded_start: DateTime<Utc>) -> bool {
    pid_exists(pid)
}

/// Whether the process recorded for a group is still that same process.
///
/// The public form of the check the registry uses on load, for callers that
/// have to wait on a process they did not spawn and so cannot `wait()` for.
pub fn process_is_alive(pid: u32, recorded_start: DateTime<Utc>) -> bool {
    process_alive(pid, recorded_start)
}

/// The start time to record for a process this program is about to own.
///
/// Must come from the same source the liveness check reads, or the record is
/// indistinguishable from a recycled PID and the next reconcile pass resets the
/// group out from under a live process. On macOS there is nothing to compare
/// against, so the wall clock serves.
pub fn recorded_start_time(pid: u32) -> DateTime<Utc> {
    #[cfg(target_os = "linux")]
    if let Some(start) = process_start_time(pid) {
        return start;
    }
    let _ = pid;
    Utc::now()
}

// ── registry ─────────────────────────────────────────────────────────────────

/// Parses `CONDUCTOR_IDLE_DAYS`, falling back to the default.
///
/// A value that is absent, unparseable or non-positive falls back rather than
/// erroring: a malformed setting should not stop the service starting, and a
/// zero or negative window would expire every session on every dispatch.
fn parse_idle_days(raw: Option<&str>) -> i64 {
    raw.and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|d| *d > 0)
        .unwrap_or(DEFAULT_IDLE_DAYS)
}

/// Resume settings from the environment, each falling back to its default.
fn resume_from_env() -> ResumeSettings {
    let default = ResumeSettings::default();
    ResumeSettings {
        delay: std::env::var("CONDUCTOR_LOST_RESUME_DELAY")
            .ok()
            .and_then(|v| crate::review::parse_duration(&v).ok())
            .unwrap_or(default.delay),
        max: std::env::var("CONDUCTOR_LOST_RESUME_MAX")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(default.max),
    }
}

/// Handle to the Postgres-backed registry.
#[derive(Clone)]
pub struct Registry {
    pool: PgPool,
    clock: Arc<dyn Clock>,
    idle_days: i64,
    resume: ResumeSettings,
}

impl Registry {
    /// Wraps an existing pool.
    pub fn new(pool: PgPool, clock: Arc<dyn Clock>, idle_days: i64) -> Self {
        Registry {
            pool,
            clock,
            idle_days,
            resume: ResumeSettings::default(),
        }
    }

    /// Sets how lost turns are resumed (NEX-323).
    pub fn with_resume(mut self, resume: ResumeSettings) -> Self {
        self.resume = resume;
        self
    }

    /// How lost turns are resumed.
    pub fn resume_settings(&self) -> ResumeSettings {
        self.resume
    }

    /// Connects using `DATABASE_URL`, with the idle window from
    /// `CONDUCTOR_IDLE_DAYS` and the resume settings from
    /// `CONDUCTOR_LOST_RESUME_DELAY`/`_MAX` (a bad value falls back to the
    /// default here; `conductor serve` validates them at startup and sets them
    /// with [`Registry::with_resume`]).
    pub async fn from_env(clock: Arc<dyn Clock>) -> Result<Self, sqlx::Error> {
        let url = std::env::var(DATABASE_URL_ENV).map_err(|_| {
            sqlx::Error::Configuration(format!("{DATABASE_URL_ENV} is not set").into())
        })?;
        let idle_days = parse_idle_days(std::env::var(IDLE_DAYS_ENV).ok().as_deref());
        let pool = PgPool::connect(&url).await?;
        Ok(Registry::new(pool, clock, idle_days).with_resume(resume_from_env()))
    }

    /// The connection pool, for tables that live beside the registry's own.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Applies the embedded migrations.
    pub async fn migrate(&self) -> Result<(), sqlx::migrate::MigrateError> {
        sqlx::migrate!("./migrations").run(&self.pool).await
    }

    /// Begins a transaction holding the registry-wide advisory lock.
    ///
    /// The lock is released when the transaction ends, committed or not, so a
    /// panicking caller cannot wedge the registry.
    pub async fn begin(&self) -> Result<RegistryTxn<'_>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(REGISTRY_LOCK_KEY)
            .execute(&mut *tx)
            .await?;
        Ok(RegistryTxn {
            tx,
            now: self.clock.now(),
            idle_days: self.idle_days,
            resume: self.resume,
        })
    }

    /// Convenience wrapper: one locked transaction around a single dispatch.
    pub async fn session_for_dispatch(&self, key: &GroupKey) -> Result<(Uuid, bool), sqlx::Error> {
        let mut txn = self.begin().await?;
        let out = txn.session_for_dispatch(key).await?;
        txn.commit().await?;
        Ok(out)
    }

    /// Convenience wrapper: one locked transaction around a single dedup check.
    pub async fn mark_delivery_seen(&self, delivery_id: Option<&str>) -> Result<bool, sqlx::Error> {
        let mut txn = self.begin().await?;
        let out = txn.mark_delivery_seen(delivery_id).await?;
        txn.commit().await?;
        Ok(out)
    }

    /// Whether a delivery was recorded, without recording it.
    pub async fn delivery_seen(&self, delivery_id: &str) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM seen_deliveries WHERE delivery_id = $1)")
            .bind(delivery_id)
            .fetch_one(&self.pool)
            .await
    }

    /// Groups eligible for a completeness check: idle, nothing queued, not
    /// blocked, not a GitHub pull request group (`gh-*`), which has no Linear
    /// set (see [`Registry::pr_set_close_candidates`]), and not a review set,
    /// which the review orchestration closes itself.
    ///
    /// With `requested_only`, only groups a webhook flagged; otherwise all of
    /// them, which is what the periodic sweep wants.
    pub async fn close_candidates(
        &self,
        requested_only: bool,
    ) -> Result<Vec<GroupKey>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT g.key AS key FROM session_groups g \
             WHERE g.state->>'state' IN ('idle', 'no_session', 'ready') \
               AND g.close_blocked IS NULL \
               AND g.slug NOT LIKE 'gh-%' \
               AND NOT (g.key ? 'Review') \
               AND ($1 = FALSE OR g.close_requested_at IS NOT NULL) \
               AND NOT EXISTS (SELECT 1 FROM pending_events p WHERE p.group_slug = g.slug) \
             ORDER BY g.slug",
        )
        .bind(requested_only)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| Ok(r.try_get::<Json<GroupKey>, _>("key")?.0))
            .collect()
    }

    /// Per-pull-request sets (`gh-*`) the close sweep may check: idle (no
    /// turn), nothing queued, not blocked, not a review set, and last active
    /// at least `idle_for` ago. Whether the pull request is finished is up to
    /// the caller, which asks GitHub.
    pub async fn pr_set_close_candidates(
        &self,
        idle_for: chrono::Duration,
    ) -> Result<Vec<crate::pr_sets::PrSetCandidate>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT g.key AS key, g.pr_repo, g.pr_number FROM session_groups g \
             WHERE g.state->>'state' IN ('idle', 'no_session', 'ready') \
               AND g.close_blocked IS NULL \
               AND g.slug LIKE 'gh-%' \
               AND NOT (g.key ? 'Review') \
               AND g.last_active <= $1 \
               AND NOT EXISTS (SELECT 1 FROM pending_events p WHERE p.group_slug = g.slug) \
             ORDER BY g.slug",
        )
        .bind(self.clock.now() - idle_for)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(crate::pr_sets::PrSetCandidate {
                    key: r.try_get::<Json<GroupKey>, _>("key")?.0,
                    pr_repo: r.try_get("pr_repo")?,
                    pr_number: r.try_get("pr_number")?,
                })
            })
            .collect()
    }

    /// Withdraws a group's close request.
    pub async fn clear_close_request(&self, key: &GroupKey) -> Result<(), sqlx::Error> {
        let mut txn = self.begin().await?;
        txn.clear_close_request(key).await?;
        txn.commit().await
    }

    /// Records that closing was refused, stopping automatic re-checks.
    pub async fn block_close(&self, key: &GroupKey, reason: &str) -> Result<(), sqlx::Error> {
        let mut txn = self.begin().await?;
        txn.block_close(key, reason).await?;
        txn.commit().await
    }

    /// Most recently closed groups, newest first.
    pub async fn recent_closed(&self, limit: i64) -> Result<Vec<ClosedGroup>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT slug, session_id, issues, branches, mode, closed_at FROM closed_groups \
             ORDER BY closed_at DESC, id DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(ClosedGroup {
                    slug: r.try_get("slug")?,
                    session_id: r.try_get("session_id")?,
                    issues: r.try_get("issues")?,
                    branches: r.try_get("branches")?,
                    mode: r.try_get("mode")?,
                    closed_at: r.try_get("closed_at")?,
                })
            })
            .collect()
    }

    /// Every group, with its pending queue, ordered by slug.
    ///
    /// Read-only and unlocked: callers get a consistent snapshot from the
    /// transaction, not a guarantee that nothing changes afterwards.
    pub async fn snapshot(&self) -> Result<Vec<Group>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query("SELECT * FROM session_groups ORDER BY slug")
            .fetch_all(&mut *tx)
            .await?;

        // One query for every queue rather than one per group: the scheduler
        // snapshots on every pass, and a query per group multiplies that.
        let pending_rows = sqlx::query(
            "SELECT id, group_slug, event, received_at FROM pending_events ORDER BY priority DESC, id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut queues: std::collections::HashMap<String, Vec<&PgRow>> =
            std::collections::HashMap::new();
        for r in &pending_rows {
            queues
                .entry(r.try_get::<String, _>("group_slug")?)
                .or_default()
                .push(r);
        }

        let mut groups = Vec::with_capacity(rows.len());
        for row in &rows {
            let slug: String = row.try_get("slug")?;
            let pending = queues
                .remove(&slug)
                .unwrap_or_default()
                .into_iter()
                .map(|r| {
                    Ok(QueuedEvent {
                        id: r.try_get("id")?,
                        event: r.try_get::<Json<InboundEvent>, _>("event")?.0,
                        received_at: r.try_get("received_at")?,
                    })
                })
                .collect::<Result<VecDeque<_>, sqlx::Error>>()?;
            groups.push(group_from_row(row, pending)?);
        }
        tx.commit().await?;
        Ok(groups)
    }

    /// The base ref a group's worktree should be created on, if one was recorded.
    ///
    /// Read without the advisory lock: the dispatcher needs it before it starts
    /// preparing the worktree, and it never changes once set.
    pub async fn worktree_ref(&self, key: &GroupKey) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar("SELECT worktree_ref FROM session_groups WHERE slug = $1")
            .bind(key.slug())
            .fetch_optional(&self.pool)
            .await
            .map(Option::flatten)
    }

    /// Groups that have seen `branch` checked out, most recently active first.
    ///
    /// Takes no advisory lock: this runs while routing an event, before the
    /// write lock is taken, so it must not block writers or be held across the
    /// network call that may precede it.
    pub async fn groups_with_branch(
        &self,
        branch: &str,
    ) -> Result<Vec<(GroupKey, DateTime<Utc>)>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT key, last_active FROM session_groups \
             WHERE $1 = ANY(branches) ORDER BY last_active DESC",
        )
        .bind(branch)
        .fetch_all(&self.pool)
        .await?;

        rows.iter()
            .map(|r| {
                Ok((
                    r.try_get::<Json<GroupKey>, _>("key")?.0,
                    r.try_get("last_active")?,
                ))
            })
            .collect()
    }

    /// Resets groups whose recorded process is gone, returning how many.
    ///
    /// After a restart this is the normal path, not an edge case: every PID from
    /// the previous container has died.
    pub async fn reconcile_stale_processes(&self) -> Result<usize, sqlx::Error> {
        let mut txn = self.begin().await?;
        let n = txn.reconcile_stale_processes().await?;
        txn.commit().await?;
        Ok(n)
    }

    /// Recovery comments waiting to be posted, oldest first.
    pub async fn recovery_notices(&self, limit: i64) -> Result<Vec<RecoveryNotice>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, issue, body, created_at FROM recovery_notices ORDER BY id LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(RecoveryNotice {
                    id: r.try_get("id")?,
                    issue: r.try_get("issue")?,
                    body: r.try_get("body")?,
                    created_at: r.try_get("created_at")?,
                })
            })
            .collect()
    }

    /// Removes a recovery comment once posted (or given up on).
    pub async fn delete_recovery_notice(&self, id: i64) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM recovery_notices WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The resume count of every issue that has one, for `sessions list`.
    pub async fn lost_resumes(&self) -> Result<Vec<LostResumes>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT group_slug, issue, attempts, last_cause, limit_notified \
             FROM lost_resumes ORDER BY group_slug, issue",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|r| {
                Ok(LostResumes {
                    group: r.try_get("group_slug")?,
                    issue: r.try_get("issue")?,
                    attempts: u32::try_from(r.try_get::<i32, _>("attempts")?).unwrap_or(0),
                    last_cause: LostCause::from_str_lossy(&r.try_get::<String, _>("last_cause")?),
                    given_up: r.try_get("limit_notified")?,
                })
            })
            .collect()
    }

    /// The slug of the group that owns a Claude session id, if any.
    pub async fn slug_for_session(&self, session_id: Uuid) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar("SELECT slug FROM session_groups WHERE session_id = $1")
            .bind(session_id)
            .fetch_optional(&self.pool)
            .await
    }

    /// Applies a Claude Code hook to the group owning `session_id`.
    ///
    /// See [`RegistryTxn::apply_hook`].
    pub async fn apply_hook(
        &self,
        session_id: Uuid,
        event: HookEvent,
        pane_pid: u32,
    ) -> Result<Option<(String, GroupState, GroupState)>, sqlx::Error> {
        let mut txn = self.begin().await?;
        let r = txn.apply_hook(session_id, event, pane_pid).await?;
        txn.commit().await?;
        Ok(r)
    }

    /// Brings the registry in line with the tmux server.
    ///
    /// * A group in a tmux state whose session no longer exists becomes
    ///   `NoSession` (its turn is recorded `Lost` if one was running).
    /// * A tmux session with no group is killed.
    ///
    /// Returns `(groups reset, sessions killed)`. Called at startup, with
    /// [`LostCause::PodRestart`], and on each scheduler pass, with
    /// [`LostCause::SessionVanished`]; a lost turn is queued to resume with
    /// that cause (see [`RegistryTxn::finish_turn`]).
    pub async fn reconcile_tmux(
        &self,
        runtime: &dyn SessionRuntime,
        cause: LostCause,
    ) -> Result<(usize, usize), sqlx::Error> {
        let groups = self.snapshot().await?;

        let mut reset = 0;
        for g in groups.iter().filter(|g| g.state.is_tmux()) {
            if g.state == GroupState::NoSession || runtime.exists(&g.key.slug()).await {
                continue;
            }
            let mut txn = self.begin().await?;
            // Checked again under the lock, in case the session came up meanwhile.
            if runtime.exists(&g.key.slug()).await {
                continue;
            }
            if txn
                .mark_session_gone(
                    &g.key,
                    cause,
                    chrono::Duration::seconds(STARTING_GRACE_SECS),
                )
                .await?
            {
                tracing::warn!(group = %g.key.slug(), state = ?g.state, "tmux session is gone; group reset");
                reset += 1;
            }
            txn.commit().await?;
        }

        let sessions = match runtime.list_sessions().await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(error = %e, "cannot list tmux sessions; skipping orphan cleanup");
                return Ok((reset, 0));
            }
        };
        // Groups are re-read after the sessions: a group created in between
        // must not have its brand-new session mistaken for an orphan.
        let known: BTreeSet<String> = sqlx::query_scalar("SELECT slug FROM session_groups")
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .collect();
        let mut killed = 0;
        for name in sessions.into_iter().filter(|n| !known.contains(n)) {
            tracing::warn!(session = %name, "tmux session has no group; killing it");
            match runtime.kill(&name).await {
                Ok(()) => killed += 1,
                Err(e) => {
                    tracing::error!(session = %name, error = %e, "cannot kill orphan tmux session")
                }
            }
        }
        Ok((reset, killed))
    }

    /// One group by its slug, with its queue.
    ///
    /// Unlocked: the CLI uses it to poll for a state change, where blocking
    /// writers for the duration of a wait would be the opposite of the point.
    pub async fn group_by_slug(&self, slug: &str) -> Result<Option<Group>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("SELECT * FROM session_groups WHERE slug = $1")
            .bind(slug)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let pending = sqlx::query(
            "SELECT id, event, received_at FROM pending_events \
             WHERE group_slug = $1 ORDER BY priority DESC, id",
        )
        .bind(slug)
        .fetch_all(&mut *tx)
        .await?;
        let group = group_from_row(&row, pending_from_rows(&pending)?)?;
        tx.commit().await?;
        Ok(Some(group))
    }
}

/// Rebuilds the queue for one group.
fn pending_from_rows(rows: &[PgRow]) -> Result<VecDeque<QueuedEvent>, sqlx::Error> {
    rows.iter()
        .map(|r| {
            Ok(QueuedEvent {
                id: r.try_get("id")?,
                event: r.try_get::<Json<InboundEvent>, _>("event")?.0,
                received_at: r.try_get("received_at")?,
            })
        })
        .collect()
}

/// Rebuilds a [`Group`] from its row.
fn group_from_row(row: &PgRow, pending: VecDeque<QueuedEvent>) -> Result<Group, sqlx::Error> {
    Ok(Group {
        key: row.try_get::<Json<GroupKey>, _>("key")?.0,
        session_id: row.try_get("session_id")?,
        session_started: row.try_get("session_started")?,
        state: row.try_get::<Json<GroupState>, _>("state")?.0,
        worktree: PathBuf::from(row.try_get::<String, _>("worktree")?),
        worktree_ref: row.try_get("worktree_ref")?,
        branches: row
            .try_get::<Vec<String>, _>("branches")?
            .into_iter()
            .collect(),
        issues: row.try_get("issues")?,
        pending,
        model: row.try_get("model")?,
        model_from_set: row.try_get("model_from_set")?,
        last_active: row.try_get("last_active")?,
        last_run: row
            .try_get::<Option<Json<RunOutcome>>, _>("last_run")?
            .map(|j| j.0),
        created_at: row.try_get("created_at")?,
        close_requested_at: row.try_get("close_requested_at")?,
        close_blocked: row.try_get("close_blocked")?,
        delivery_blocked: row.try_get("delivery_blocked")?,
    })
}

/// A transaction against the registry, holding the advisory lock.
///
/// Carries the current time so callers cannot mix clocks, which is what lets
/// expiry be tested without sleeping. Dropping without [`RegistryTxn::commit`]
/// rolls everything back.
pub struct RegistryTxn<'a> {
    tx: Transaction<'a, Postgres>,
    now: DateTime<Utc>,
    idle_days: i64,
    resume: ResumeSettings,
}

impl RegistryTxn<'_> {
    /// The time this transaction is operating at.
    pub fn now(&self) -> DateTime<Utc> {
        self.now
    }

    /// The model the group's session was last started or resumed with.
    async fn group_model(&mut self, slug: &str) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar("SELECT model FROM session_groups WHERE slug = $1")
            .bind(slug)
            .fetch_one(&mut *self.tx)
            .await
    }

    /// Records the effective model a session is being started or resumed with.
    pub async fn set_model(
        &mut self,
        key: &GroupKey,
        model: Option<&str>,
        from_set: bool,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE session_groups SET model = $2, model_from_set = $3 WHERE slug = $1")
            .bind(key.slug())
            .bind(model)
            .bind(from_set)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// The transaction's connection, for writes to tables beside the
    /// registry's own that must commit atomically with it.
    pub fn conn(&mut self) -> &mut sqlx::PgConnection {
        &mut self.tx
    }

    /// Commits, releasing the advisory lock.
    pub async fn commit(self) -> Result<(), sqlx::Error> {
        self.tx.commit().await
    }

    /// Returns the session to dispatch into, and whether it can be resumed.
    ///
    /// A session is resumable only once a run has actually started it and while
    /// the group has been active inside the idle window. Otherwise a fresh UUID
    /// is minted — but the group itself is kept, along with its worktree,
    /// branches and issue history, so expiry costs the conversation and nothing
    /// else.
    ///
    /// A group whose tmux session is live (starting or beyond) keeps its id
    /// whatever the rules above say. Every incoming event calls this to create
    /// the group, so minting here would swap the id out from under a running
    /// Claude, and the hooks it sends would then name a session nobody owns.
    pub async fn session_for_dispatch(
        &mut self,
        key: &GroupKey,
    ) -> Result<(Uuid, bool), sqlx::Error> {
        let slug = key.slug();
        let existing = sqlx::query(
            "SELECT session_id, session_started, last_active, state \
             FROM session_groups WHERE slug = $1",
        )
        .bind(&slug)
        .fetch_optional(&mut *self.tx)
        .await?;

        let Some(row) = existing else {
            let session_id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO session_groups \
                   (slug, key, session_id, session_started, state, last_active, created_at) \
                 VALUES ($1, $2, $3, FALSE, $4, $5, $5)",
            )
            .bind(&slug)
            .bind(Json(key))
            .bind(session_id)
            .bind(Json(GroupState::Idle))
            .bind(self.now)
            .execute(&mut *self.tx)
            .await?;
            return Ok((session_id, false));
        };

        let session_id: Uuid = row.try_get("session_id")?;
        let session_started: bool = row.try_get("session_started")?;
        let last_active: DateTime<Utc> = row.try_get("last_active")?;
        let live = {
            let state = row.try_get::<Json<GroupState>, _>("state")?.0;
            state.is_tmux() && state != GroupState::NoSession
        };
        if live {
            sqlx::query("UPDATE session_groups SET last_active = $2 WHERE slug = $1")
                .bind(&slug)
                .bind(self.now)
                .execute(&mut *self.tx)
                .await?;
            return Ok((session_id, session_started));
        }

        let idle_for = self.now - last_active;
        let resumable = session_started && idle_for < chrono::Duration::days(self.idle_days);

        if resumable {
            // Touched after the comparison, so dispatching cannot retroactively
            // keep a group alive.
            sqlx::query("UPDATE session_groups SET last_active = $2 WHERE slug = $1")
                .bind(&slug)
                .bind(self.now)
                .execute(&mut *self.tx)
                .await?;
            return Ok((session_id, true));
        }

        if session_started {
            tracing::info!(
                group = %slug,
                idle_days = idle_for.num_days(),
                "session idle past the expiry window; starting a new one"
            );
        }
        let fresh = Uuid::new_v4();
        sqlx::query(
            "UPDATE session_groups \
             SET session_id = $2, session_started = FALSE, last_active = $3 \
             WHERE slug = $1",
        )
        .bind(&slug)
        .bind(fresh)
        .bind(self.now)
        .execute(&mut *self.tx)
        .await?;
        Ok((fresh, false))
    }

    /// Records a delivery ID, returning whether it is new.
    ///
    /// `None` is always new: without an ID there is nothing to deduplicate on,
    /// and dropping such an event would lose work.
    pub async fn mark_delivery_seen(
        &mut self,
        delivery_id: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        let Some(id) = delivery_id else {
            return Ok(true);
        };

        let inserted = sqlx::query(
            "INSERT INTO seen_deliveries (delivery_id, seen_at) VALUES ($1, $2) \
             ON CONFLICT (delivery_id) DO NOTHING \
             RETURNING delivery_id",
        )
        .bind(id)
        .bind(self.now)
        .fetch_optional(&mut *self.tx)
        .await?
        .is_some();

        if inserted {
            sqlx::query("DELETE FROM seen_deliveries WHERE seen_at < $1")
                .bind(self.now - chrono::Duration::days(SEEN_DELIVERY_DAYS))
                .execute(&mut *self.tx)
                .await?;
        }

        Ok(inserted)
    }

    /// Marks this group's session as started, so later dispatches resume it.
    pub async fn mark_session_started(&mut self, key: &GroupKey) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE session_groups SET session_started = TRUE WHERE slug = $1")
            .bind(key.slug())
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Queues an accepted event for later dispatch.
    ///
    /// A new task for an issue (`LinearIssueTodo`, a person or a send-back
    /// moving it to Todo) resets that issue's count of resumed lost turns.
    pub async fn enqueue(
        &mut self,
        key: &GroupKey,
        event: &InboundEvent,
    ) -> Result<(), sqlx::Error> {
        if let InboundEvent::LinearIssueTodo { issue, .. } = event {
            let slug = key.slug();
            self.reset_resumes(&slug, &issue.identifier).await?;
            self.drop_queued_resumes_for(&slug, &issue.identifier)
                .await?;
        }
        sqlx::query(
            "INSERT INTO pending_events (group_slug, event, received_at) VALUES ($1, $2, $3)",
        )
        .bind(key.slug())
        .bind(Json(event))
        .bind(self.now)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// Appends a Linear identifier to the group's history.
    ///
    /// Deliberately a read-modify-write rather than `array_append`: this is the
    /// shape the dispatcher needs, and it is exactly what the advisory lock
    /// protects. Without the lock two transactions would both read the old
    /// array and the second would overwrite the first's entry.
    pub async fn append_issue(&mut self, key: &GroupKey, issue: &str) -> Result<(), sqlx::Error> {
        self.append_issue_to(&key.slug(), issue).await
    }

    async fn append_issue_to(&mut self, slug: &str, issue: &str) -> Result<(), sqlx::Error> {
        let slug = slug.to_string();
        let mut issues: Vec<String> =
            sqlx::query_scalar("SELECT issues FROM session_groups WHERE slug = $1")
                .bind(&slug)
                .fetch_one(&mut *self.tx)
                .await?;
        issues.push(issue.to_string());
        sqlx::query("UPDATE session_groups SET issues = $2 WHERE slug = $1")
            .bind(&slug)
            .bind(&issues)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Replaces the recorded process once the child has spawned.
    pub async fn set_running_process(
        &mut self,
        key: &GroupKey,
        pid: u32,
        started_at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
            .bind(key.slug())
            .bind(Json(GroupState::Running { pid, started_at }))
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Returns a group to `Idle` and records how its run ended.
    pub async fn finish_run(
        &mut self,
        key: &GroupKey,
        outcome: &RunOutcome,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE session_groups \
             SET state = $2, last_run = $3, last_active = $4 \
             WHERE slug = $1",
        )
        .bind(key.slug())
        .bind(Json(GroupState::Idle))
        .bind(Json(outcome))
        .bind(self.now)
        .execute(&mut *self.tx)
        .await?;
        record_run(outcome);
        Ok(())
    }

    /// Records the worktree backing a group.
    pub async fn set_worktree(
        &mut self,
        key: &GroupKey,
        worktree: &std::path::Path,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE session_groups SET worktree = $2 WHERE slug = $1")
            .bind(key.slug())
            .bind(worktree.to_string_lossy().to_string())
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Records the base ref the group's worktree should be created on.
    ///
    /// Only set if absent, so a later comment on the same pull request cannot
    /// repoint a worktree that already exists.
    pub async fn set_worktree_ref_if_absent(
        &mut self,
        key: &GroupKey,
        worktree_ref: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE session_groups SET worktree_ref = $2 \
             WHERE slug = $1 AND worktree_ref IS NULL",
        )
        .bind(key.slug())
        .bind(worktree_ref)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// Records the pull request a per-pull-request set was made for, unless
    /// one is already recorded.
    pub async fn set_pr_ref_if_absent(
        &mut self,
        key: &GroupKey,
        repo: &str,
        number: u64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE session_groups SET pr_repo = $2, pr_number = $3 \
             WHERE slug = $1 AND pr_repo IS NULL",
        )
        .bind(key.slug())
        .bind(repo)
        .bind(i64::try_from(number).unwrap_or(i64::MAX))
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// Notes a branch seen checked out in the group's worktree.
    ///
    /// Every branch is kept, not just the current one: the agent may open a PR
    /// from a branch it created, and routing that PR's comments back here later
    /// depends on having seen it.
    pub async fn record_branch(&mut self, key: &GroupKey, branch: &str) -> Result<(), sqlx::Error> {
        let slug = key.slug();
        let mut branches: Vec<String> =
            sqlx::query_scalar("SELECT branches FROM session_groups WHERE slug = $1")
                .bind(&slug)
                .fetch_one(&mut *self.tx)
                .await?;
        if branches.iter().any(|b| b == branch) {
            return Ok(());
        }
        branches.push(branch.to_string());
        branches.sort();
        sqlx::query("UPDATE session_groups SET branches = $2 WHERE slug = $1")
            .bind(&slug)
            .bind(&branches)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Resets groups whose recorded process is gone, returning how many.
    pub async fn reconcile_stale_processes(&mut self) -> Result<usize, sqlx::Error> {
        let rows = sqlx::query("SELECT slug, state FROM session_groups")
            .fetch_all(&mut *self.tx)
            .await?;

        let mut reset = 0usize;
        for row in rows {
            let slug: String = row.try_get("slug")?;
            let state = row.try_get::<Json<GroupState>, _>("state")?.0;
            let Some((pid, started_at)) = state.process() else {
                continue;
            };
            if process_alive(pid, started_at) {
                continue;
            }

            tracing::warn!(group = %slug, pid, "recorded process is gone; marking the run lost");
            let outcome = RunOutcome {
                result: RunResult::Lost,
                finished_at: self.now,
                duration: (self.now - started_at).to_std().unwrap_or_default(),
                model: sqlx::query_scalar("SELECT model FROM session_groups WHERE slug = $1")
                    .bind(&slug)
                    .fetch_one(&mut *self.tx)
                    .await?,
            };
            sqlx::query("UPDATE session_groups SET state = $2, last_run = $3 WHERE slug = $1")
                .bind(&slug)
                .bind(Json(GroupState::Idle))
                .bind(Json(&outcome))
                .execute(&mut *self.tx)
                .await?;
            record_run(&outcome);
            reset += 1;
        }
        Ok(reset)
    }

    /// Applies a hook to the group owning `session_id`, under its row lock.
    ///
    /// Returns the `(slug, from, to)` of the transition, or `None` when the
    /// session is unknown or the hook is out of order for the current state.
    ///
    /// Turn bookkeeping rides along in the same transaction, so a state change
    /// and its outcome can never be seen apart:
    /// * `UserPromptSubmit` marks the session as started (a conversation now
    ///   exists to resume), consumes nothing yet, and clears `delivery_blocked`
    ///   because the paste was evidently received after all;
    /// * `Stop` and `SessionEnd` finish the turn, see [`Self::finish_turn`].
    pub async fn apply_hook(
        &mut self,
        session_id: Uuid,
        event: HookEvent,
        pane_pid: u32,
    ) -> Result<Option<(String, GroupState, GroupState)>, sqlx::Error> {
        let slug: Option<String> =
            sqlx::query_scalar("SELECT slug FROM session_groups WHERE session_id = $1 FOR UPDATE")
                .bind(session_id)
                .fetch_optional(&mut *self.tx)
                .await?;
        let Some(slug) = slug else {
            return Ok(None);
        };
        let from = self.state_locked(&slug).await?;
        let Some(to) = state_after_hook(&from, event, pane_pid, self.now) else {
            return Ok(None);
        };

        match event {
            HookEvent::UserPromptSubmit => {
                sqlx::query(
                    "UPDATE session_groups \
                     SET session_started = TRUE, delivery_blocked = NULL WHERE slug = $1",
                )
                .bind(&slug)
                .execute(&mut *self.tx)
                .await?;
            }
            HookEvent::Stop => {
                self.finish_turn(&slug, &from, RunResult::Completed, None)
                    .await?;
            }
            HookEvent::SessionEnd => {
                self.finish_turn(&slug, &from, RunResult::Lost, None)
                    .await?;
            }
            HookEvent::SessionStart => {}
        }
        sqlx::query("UPDATE session_groups SET state = $2, last_active = $3 WHERE slug = $1")
            .bind(&slug)
            .bind(Json(&to))
            .bind(self.now)
            .execute(&mut *self.tx)
            .await?;
        Ok(Some((slug, from, to)))
    }

    async fn state_locked(&mut self, slug: &str) -> Result<GroupState, sqlx::Error> {
        Ok(sqlx::query_scalar::<_, Json<GroupState>>(
            "SELECT state FROM session_groups WHERE slug = $1",
        )
        .bind(slug)
        .fetch_one(&mut *self.tx)
        .await?
        .0)
    }

    /// Ends the turn a group is in, if it is in one: records `result`, drops
    /// the delivered event from the queue and appends its issue to the history.
    ///
    /// A turn that already has an outcome recorded (a timeout records `TimedOut`
    /// before interrupting) keeps it: any `last_run` finished at or after the
    /// turn's start means the turn is already accounted for.
    ///
    /// The delivered event is never re-queued as it was: re-running
    /// half-finished work from scratch can open a duplicate pull request.
    /// Instead, a turn lost to a pod restart or a vanished session (`lost` is
    /// its cause) is **resumed** (NEX-323): when the event was a task or an
    /// author follow-up, a [`InboundEvent::ResumeLost`] wrapping it is queued at
    /// the front of the set, in this same transaction, not before the resume
    /// delay, and the agent is told to continue the work it already has. Review
    /// sets are never resumed. A `Lost` turn without a cause (`SessionEnd`, an
    /// operator's release) is dropped as before. A turn that completes resets
    /// its issue's resume count.
    async fn finish_turn(
        &mut self,
        slug: &str,
        state: &GroupState,
        result: RunResult,
        lost: Option<LostCause>,
    ) -> Result<(), sqlx::Error> {
        let (since, event_id) = match state {
            GroupState::Busy {
                since,
                delivered_event,
            } => (*since, *delivered_event),
            GroupState::Delivering { since, event_id } => (*since, Some(*event_id)),
            _ => return Ok(()),
        };
        if let Some(cause) = lost {
            metrics::counter!("conductor_lost_turns_total", "path" => cause.path()).increment(1);
        }

        if let Some(id) = event_id {
            let row = sqlx::query(
                "DELETE FROM pending_events WHERE id = $1 AND group_slug = $2 RETURNING event",
            )
            .bind(id)
            .bind(slug)
            .fetch_optional(&mut *self.tx)
            .await?;
            if let Some(row) = row {
                let event = row.try_get::<Json<InboundEvent>, _>("event")?.0;
                let issue = match recovery::original_event(&event) {
                    InboundEvent::LinearIssueTodo { issue, .. } => Some(issue.identifier.clone()),
                    InboundEvent::LinearIssueClosed { issue, .. } => Some(issue.identifier.clone()),
                    InboundEvent::ReviewRequested { request } => Some(request.identifier.clone()),
                    InboundEvent::GithubPrComment { .. }
                    | InboundEvent::LinearIssueStateChanged { .. }
                    | InboundEvent::ReviewCommand { .. }
                    | InboundEvent::GithubChecksCompleted { .. }
                    | InboundEvent::GithubMainChecksCompleted { .. }
                    | InboundEvent::MainChecksFailed { .. }
                    | InboundEvent::GithubPrPushed { .. }
                    | InboundEvent::GithubPrReady { .. }
                    | InboundEvent::DependabotPrClosed { .. }
                    | InboundEvent::WorkflowRunCompleted { .. }
                    | InboundEvent::PrChecksFailed { .. }
                    | InboundEvent::PrChecksPassed { .. }
                    | InboundEvent::ReviewFeedback { .. }
                    | InboundEvent::DependencyReviewLabelled { .. }
                    | InboundEvent::DependencyReviewRequested { .. }
                    | InboundEvent::ResumeLost { .. } => None,
                };
                if let Some(issue) = issue {
                    self.append_issue_to(slug, &issue).await?;
                }
                match (lost, &result) {
                    (Some(cause), _) => self.queue_resume(slug, &event, cause).await?,
                    (None, RunResult::Completed) => {
                        if let Some(target) = recovery::resume_target(&event) {
                            self.reset_resumes(slug, &target.key).await?;
                        }
                    }
                    _ => {}
                }
            }
        }

        let last: Option<Json<RunOutcome>> =
            sqlx::query_scalar("SELECT last_run FROM session_groups WHERE slug = $1")
                .bind(slug)
                .fetch_one(&mut *self.tx)
                .await?;
        if last.is_some_and(|l| l.0.finished_at >= since) {
            return Ok(());
        }
        let outcome = RunOutcome {
            result,
            finished_at: self.now,
            duration: (self.now - since).to_std().unwrap_or_default(),
            model: self.group_model(slug).await?,
        };
        sqlx::query("UPDATE session_groups SET last_run = $2 WHERE slug = $1")
            .bind(slug)
            .bind(Json(&outcome))
            .execute(&mut *self.tx)
            .await?;
        record_run(&outcome);
        Ok(())
    }

    /// Queues the resume of a lost turn's event, counting the attempt, or,
    /// past the limit, records that the issue is given up on. Writes the
    /// Linear comment to the notice outbox in the same transaction.
    async fn queue_resume(
        &mut self,
        slug: &str,
        event: &InboundEvent,
        cause: LostCause,
    ) -> Result<(), sqlx::Error> {
        let key = sqlx::query_scalar::<_, Json<GroupKey>>(
            "SELECT key FROM session_groups WHERE slug = $1",
        )
        .bind(slug)
        .fetch_one(&mut *self.tx)
        .await?
        .0;
        if key.is_review() || self.resume.max == 0 {
            return Ok(());
        }
        let Some(target) = recovery::resume_target(event) else {
            return Ok(());
        };
        let queued: Vec<Json<InboundEvent>> = sqlx::query_scalar(
            "SELECT event FROM pending_events WHERE group_slug = $1 AND event ? 'ResumeLost'",
        )
        .bind(slug)
        .fetch_all(&mut *self.tx)
        .await?;
        if queued
            .iter()
            .any(|e| recovery::resume_target(&e.0).is_some_and(|t| t.key == target.key))
        {
            tracing::info!(group = %slug, issue = %target.key, "a resume is already queued for this issue");
            return Ok(());
        }

        let row = sqlx::query(
            "SELECT attempts, limit_notified FROM lost_resumes \
             WHERE group_slug = $1 AND issue = $2 FOR UPDATE",
        )
        .bind(slug)
        .bind(&target.key)
        .fetch_optional(&mut *self.tx)
        .await?;
        let (previous, notified) = match &row {
            Some(r) => (
                r.try_get::<i32, _>("attempts")?,
                r.try_get::<bool, _>("limit_notified")?,
            ),
            None => (0, false),
        };
        let attempt = u32::try_from(previous).unwrap_or(0).saturating_add(1);
        let over = attempt > self.resume.max;
        sqlx::query(
            "INSERT INTO lost_resumes \
               (group_slug, issue, attempts, last_cause, limit_notified, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (group_slug, issue) DO UPDATE SET \
               attempts = EXCLUDED.attempts, last_cause = EXCLUDED.last_cause, \
               limit_notified = EXCLUDED.limit_notified, updated_at = EXCLUDED.updated_at",
        )
        .bind(slug)
        .bind(&target.key)
        .bind(i32::try_from(attempt).unwrap_or(i32::MAX))
        .bind(cause.as_str())
        .bind(notified || over)
        .bind(self.now)
        .execute(&mut *self.tx)
        .await?;

        if over {
            tracing::warn!(
                group = %slug, issue = %target.key, lost = attempt, cause = cause.as_str(),
                "turn lost too many times in a row; not resuming it"
            );
            if !notified {
                metrics::counter!("conductor_lost_resume_total", "outcome" => "limit").increment(1);
                if let Some(issue) = &target.issue {
                    self.add_notice(issue, &recovery::limit_comment(attempt, cause))
                        .await?;
                }
            }
            return Ok(());
        }

        let delay = chrono::Duration::from_std(self.resume.delay)
            .unwrap_or_else(|_| chrono::Duration::seconds(120));
        let resume = InboundEvent::ResumeLost {
            original: Box::new(recovery::original_event(event).clone()),
            issue: target.issue.clone(),
            cause,
            attempt,
            max: self.resume.max,
            lost_at: self.now,
            not_before: self.now + delay,
            checked: false,
            fresh_fallback: false,
        };
        sqlx::query(
            "INSERT INTO pending_events (group_slug, event, received_at, priority) \
             VALUES ($1, $2, $3, 1)",
        )
        .bind(slug)
        .bind(Json(&resume))
        .bind(self.now)
        .execute(&mut *self.tx)
        .await?;
        tracing::warn!(
            group = %slug, issue = %target.key, attempt, max = self.resume.max,
            cause = cause.as_str(), delay_secs = self.resume.delay.as_secs(),
            "turn lost; queued to resume"
        );
        if let Some(issue) = &target.issue {
            let body = recovery::interrupted_comment(
                cause,
                self.now,
                self.resume.delay,
                attempt,
                self.resume.max,
            );
            self.add_notice(issue, &body).await?;
        }
        Ok(())
    }

    /// Removes the undelivered resumes of one issue: a new task for it makes
    /// them a duplicate. One a turn is already working on stays.
    async fn drop_queued_resumes_for(
        &mut self,
        slug: &str,
        issue: &str,
    ) -> Result<(), sqlx::Error> {
        let working = match self.state_locked_opt(slug).await? {
            Some(GroupState::Delivering { event_id, .. }) => Some(event_id),
            Some(GroupState::Busy {
                delivered_event, ..
            }) => delivered_event,
            _ => None,
        };
        let rows = sqlx::query(
            "SELECT id, event FROM pending_events WHERE group_slug = $1 AND event ? 'ResumeLost'",
        )
        .bind(slug)
        .fetch_all(&mut *self.tx)
        .await?;
        for row in rows {
            let id: i64 = row.try_get("id")?;
            let event = row.try_get::<Json<InboundEvent>, _>("event")?.0;
            let same = recovery::resume_target(&event).is_some_and(|t| t.key == issue);
            if same && working != Some(id) {
                sqlx::query("DELETE FROM pending_events WHERE id = $1")
                    .bind(id)
                    .execute(&mut *self.tx)
                    .await?;
                tracing::info!(group = %slug, %issue, "a new task replaces the queued resume");
            }
        }
        Ok(())
    }

    async fn state_locked_opt(&mut self, slug: &str) -> Result<Option<GroupState>, sqlx::Error> {
        Ok(sqlx::query_scalar::<_, Json<GroupState>>(
            "SELECT state FROM session_groups WHERE slug = $1",
        )
        .bind(slug)
        .fetch_optional(&mut *self.tx)
        .await?
        .map(|j| j.0))
    }

    /// Forgets the resume count of one issue in a set.
    async fn reset_resumes(&mut self, slug: &str, key: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM lost_resumes WHERE group_slug = $1 AND issue = $2")
            .bind(slug)
            .bind(key)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Writes a Linear comment to the outbox; the dispatcher posts it.
    async fn add_notice(&mut self, issue: &str, body: &str) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO recovery_notices (issue, body, created_at) VALUES ($1, $2, $3)")
            .bind(issue)
            .bind(body)
            .bind(self.now)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Marks a queued resume as checked against Linear, so it may be delivered.
    /// Returns whether the resume was still queued.
    pub async fn mark_resume_checked(&mut self, event_id: i64) -> Result<bool, sqlx::Error> {
        let done = sqlx::query(
            "UPDATE pending_events \
             SET event = jsonb_set(event, '{ResumeLost,checked}', 'true'::jsonb) \
             WHERE id = $1 AND event ? 'ResumeLost'",
        )
        .bind(event_id)
        .execute(&mut *self.tx)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Drops a queued resume that was never delivered. Returns whether it was
    /// removed; one that a turn is already working on is left alone.
    pub async fn drop_resume(
        &mut self,
        key: &GroupKey,
        event_id: i64,
    ) -> Result<bool, sqlx::Error> {
        let slug = key.slug();
        match self.state_for_update(&slug).await? {
            Some(GroupState::Delivering { event_id: id, .. })
            | Some(GroupState::Busy {
                delivered_event: Some(id),
                ..
            }) if id == event_id => return Ok(false),
            _ => {}
        }
        let done = sqlx::query(
            "DELETE FROM pending_events WHERE id = $1 AND group_slug = $2 AND event ? 'ResumeLost'",
        )
        .bind(event_id)
        .bind(&slug)
        .execute(&mut *self.tx)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// After `--resume` failed to start a set whose next event is a resume
    /// that has not tried a fresh session yet: mints a fresh session for the
    /// set and marks the resume, so the next start is a fresh session with the
    /// same resume prompt. Returns whether it did.
    pub async fn fall_back_to_fresh_session(
        &mut self,
        key: &GroupKey,
    ) -> Result<bool, sqlx::Error> {
        let slug = key.slug();
        let head = sqlx::query(
            "SELECT id, event FROM pending_events WHERE group_slug = $1 \
             ORDER BY priority DESC, id LIMIT 1",
        )
        .bind(&slug)
        .fetch_optional(&mut *self.tx)
        .await?;
        let Some(head) = head else {
            return Ok(false);
        };
        let id: i64 = head.try_get("id")?;
        let event = head.try_get::<Json<InboundEvent>, _>("event")?.0;
        if !matches!(
            event,
            InboundEvent::ResumeLost {
                fresh_fallback: false,
                ..
            }
        ) {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE pending_events \
             SET event = jsonb_set(event, '{ResumeLost,fresh_fallback}', 'true'::jsonb) \
             WHERE id = $1",
        )
        .bind(id)
        .execute(&mut *self.tx)
        .await?;
        self.reset_session(key).await?;
        Ok(true)
    }

    /// Records a turn's outcome without ending the session or the turn's state.
    ///
    /// Used by the turn timeout, which records `TimedOut` first and only then
    /// interrupts, so the result is the same whether or not `Stop` follows.
    /// Returns whether the group is still in the `Busy` turn that began at `since`.
    pub async fn time_out_turn(
        &mut self,
        key: &GroupKey,
        since: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let slug = key.slug();
        let Some(state) = self.state_for_update(&slug).await? else {
            return Ok(false);
        };
        match &state {
            GroupState::Busy { since: s, .. } if *s == since => {
                self.finish_turn(&slug, &state, RunResult::TimedOut, None)
                    .await?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn state_for_update(&mut self, slug: &str) -> Result<Option<GroupState>, sqlx::Error> {
        Ok(sqlx::query_scalar::<_, Json<GroupState>>(
            "SELECT state FROM session_groups WHERE slug = $1 FOR UPDATE",
        )
        .bind(slug)
        .fetch_optional(&mut *self.tx)
        .await?
        .map(|j| j.0))
    }

    /// Moves a group whose tmux session is going or gone to `NoSession`.
    ///
    /// A turn in progress is finished with `turn_result` and not re-queued
    /// (only [`Self::mark_session_gone`] resumes a lost turn).
    /// `only_if` narrows the change to one state (compared as-is), so a
    /// concurrent transition is never overwritten; `None` accepts any tmux
    /// state. A `Starting` group younger than `starting_grace` is left alone,
    /// since tmux may simply not be up yet. Returns whether anything changed.
    pub async fn end_session(
        &mut self,
        key: &GroupKey,
        turn_result: RunResult,
        only_if: Option<&GroupState>,
        starting_grace: chrono::Duration,
    ) -> Result<bool, sqlx::Error> {
        self.end_session_with(key, turn_result, None, only_if, starting_grace)
            .await
    }

    async fn end_session_with(
        &mut self,
        key: &GroupKey,
        turn_result: RunResult,
        lost: Option<LostCause>,
        only_if: Option<&GroupState>,
        starting_grace: chrono::Duration,
    ) -> Result<bool, sqlx::Error> {
        let slug = key.slug();
        let Some(state) = self.state_for_update(&slug).await? else {
            return Ok(false);
        };
        if !state.is_tmux() || state == GroupState::NoSession {
            return Ok(false);
        }
        if only_if.is_some_and(|expected| *expected != state) {
            return Ok(false);
        }
        if let GroupState::Starting { since } = &state {
            if self.now - *since < starting_grace {
                return Ok(false);
            }
        }
        self.finish_turn(&slug, &state, turn_result, lost).await?;
        sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
            .bind(&slug)
            .bind(Json(GroupState::NoSession))
            .execute(&mut *self.tx)
            .await?;
        Ok(true)
    }

    /// Moves a group whose tmux session has vanished to `NoSession`.
    ///
    /// Re-checks the state under the row lock, since it may have changed since
    /// the caller looked. Returns whether anything changed.
    ///
    /// A turn in progress is recorded `Lost` and, when it was a task or an
    /// author follow-up, queued to resume with `cause`.
    pub async fn mark_session_gone(
        &mut self,
        key: &GroupKey,
        cause: LostCause,
        starting_grace: chrono::Duration,
    ) -> Result<bool, sqlx::Error> {
        self.end_session_with(key, RunResult::Lost, Some(cause), None, starting_grace)
            .await
    }

    /// Records that a freshly started session never came up, and resets the
    /// group to `NoSession`. Only acts on a group still `Starting`.
    pub async fn fail_start(&mut self, key: &GroupKey) -> Result<bool, sqlx::Error> {
        let slug = key.slug();
        let Some(GroupState::Starting { since }) = self.state_for_update(&slug).await? else {
            return Ok(false);
        };
        let outcome = RunOutcome {
            result: RunResult::StartFailed,
            finished_at: self.now,
            duration: (self.now - since).to_std().unwrap_or_default(),
            model: self.group_model(&slug).await?,
        };
        sqlx::query("UPDATE session_groups SET state = $2, last_run = $3 WHERE slug = $1")
            .bind(&slug)
            .bind(Json(GroupState::NoSession))
            .bind(Json(&outcome))
            .execute(&mut *self.tx)
            .await?;
        record_run(&outcome);
        Ok(true)
    }

    /// `NoSession` (or legacy `Idle`) → `Starting`. Returns whether it changed.
    pub async fn begin_start(&mut self, key: &GroupKey) -> Result<bool, sqlx::Error> {
        let slug = key.slug();
        match self.state_for_update(&slug).await? {
            Some(GroupState::NoSession | GroupState::Idle) => {}
            _ => return Ok(false),
        }
        sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
            .bind(&slug)
            .bind(Json(GroupState::Starting { since: self.now }))
            .execute(&mut *self.tx)
            .await?;
        Ok(true)
    }

    /// `Ready` → `Delivering` for the oldest pending event, which stays queued
    /// until the turn ends. `None` when the group is not `Ready`, delivery is
    /// blocked, or nothing is queued.
    pub async fn begin_delivery(
        &mut self,
        key: &GroupKey,
    ) -> Result<Option<QueuedEvent>, sqlx::Error> {
        let slug = key.slug();
        let blocked: Option<Option<String>> =
            sqlx::query_scalar("SELECT delivery_blocked FROM session_groups WHERE slug = $1")
                .bind(&slug)
                .fetch_optional(&mut *self.tx)
                .await?;
        if blocked.flatten().is_some() {
            return Ok(None);
        }
        match self.state_for_update(&slug).await? {
            Some(GroupState::Ready { .. }) => {}
            _ => return Ok(None),
        }
        let row = sqlx::query(
            "SELECT id, event, received_at FROM pending_events \
             WHERE group_slug = $1 ORDER BY priority DESC, id LIMIT 1",
        )
        .bind(&slug)
        .fetch_optional(&mut *self.tx)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let queued = QueuedEvent {
            id: row.try_get("id")?,
            event: row.try_get::<Json<InboundEvent>, _>("event")?.0,
            received_at: row.try_get("received_at")?,
        };
        sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
            .bind(&slug)
            .bind(Json(GroupState::Delivering {
                since: self.now,
                event_id: queued.id,
            }))
            .execute(&mut *self.tx)
            .await?;
        Ok(Some(queued))
    }

    /// Clears `delivery_blocked` and unsticks a tmux-model state that no longer
    /// matches reality, for `conductor sessions release`. `alive` says whether
    /// the group's tmux session exists. Returns what changed, in words.
    ///
    /// * `Starting`/`Delivering`/`Busy` with no session → `NoSession`
    /// * `Starting`/`Delivering`/`Busy` with a live session → `Ready`
    ///
    /// A `Busy` turn is recorded `Lost` (the operator is saying it is over; how
    /// it ended is unknown). A `Delivering` event stays queued: its paste was
    /// never confirmed, and the operator has just checked the input box.
    pub async fn release_session(
        &mut self,
        key: &GroupKey,
        alive: bool,
        pane_pid: u32,
    ) -> Result<Vec<String>, sqlx::Error> {
        let slug = key.slug();
        let mut changes = Vec::new();
        let Some(state) = self.state_for_update(&slug).await? else {
            return Ok(changes);
        };

        let blocked: Option<String> =
            sqlx::query_scalar("SELECT delivery_blocked FROM session_groups WHERE slug = $1")
                .bind(&slug)
                .fetch_one(&mut *self.tx)
                .await?;
        if let Some(reason) = blocked {
            sqlx::query("UPDATE session_groups SET delivery_blocked = NULL WHERE slug = $1")
                .bind(&slug)
                .execute(&mut *self.tx)
                .await?;
            changes.push(format!("cleared the delivery block ({reason})"));
        }

        if !matches!(
            state,
            GroupState::Starting { .. } | GroupState::Delivering { .. } | GroupState::Busy { .. }
        ) {
            return Ok(changes);
        }
        if matches!(state, GroupState::Busy { .. }) {
            self.finish_turn(&slug, &state, RunResult::Lost, None)
                .await?;
        }
        let (to, word) = if alive {
            (
                GroupState::Ready {
                    pane_pid,
                    since: self.now,
                },
                "ready",
            )
        } else {
            (GroupState::NoSession, "no session")
        };
        sqlx::query("UPDATE session_groups SET state = $2, last_active = $3 WHERE slug = $1")
            .bind(&slug)
            .bind(Json(&to))
            .bind(self.now)
            .execute(&mut *self.tx)
            .await?;
        changes.push(format!("{} → {word}", describe_tmux_state(&state)));
        Ok(changes)
    }

    /// Halts delivery to a group whose paste was not confirmed, if it is still
    /// waiting on that paste. The event stays queued.
    pub async fn block_delivery(
        &mut self,
        key: &GroupKey,
        event_id: i64,
        reason: &str,
    ) -> Result<bool, sqlx::Error> {
        let slug = key.slug();
        match self.state_for_update(&slug).await? {
            Some(GroupState::Delivering { event_id: id, .. }) if id == event_id => {}
            _ => return Ok(false),
        }
        sqlx::query("UPDATE session_groups SET delivery_blocked = $2 WHERE slug = $1")
            .bind(&slug)
            .bind(reason)
            .execute(&mut *self.tx)
            .await?;
        Ok(true)
    }

    // ── operator controls (`conductor sessions`) ─────────────────────────────

    /// One group by slug, read inside this transaction.
    ///
    /// Use this rather than [`Registry::group_by_slug`] when the read is part of
    /// a decision that then writes: the row is locked for the rest of the
    /// transaction, so the state it reports cannot change underneath.
    pub async fn group_by_slug(&mut self, slug: &str) -> Result<Option<Group>, sqlx::Error> {
        let row = sqlx::query("SELECT * FROM session_groups WHERE slug = $1 FOR UPDATE")
            .bind(slug)
            .fetch_optional(&mut *self.tx)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let pending = sqlx::query(
            "SELECT id, event, received_at FROM pending_events \
             WHERE group_slug = $1 ORDER BY priority DESC, id",
        )
        .bind(slug)
        .fetch_all(&mut *self.tx)
        .await?;
        group_from_row(&row, pending_from_rows(&pending)?).map(Some)
    }

    /// Takes a group over for an interactive session.
    ///
    /// Returns `false` when the group is absent or busy, having changed nothing:
    /// the read and the write share this transaction's row lock, so a run cannot
    /// start between them.
    pub async fn attach(
        &mut self,
        key: &GroupKey,
        pid: u32,
        started_at: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let slug = key.slug();
        let state = sqlx::query_scalar::<_, Json<GroupState>>(
            "SELECT state FROM session_groups WHERE slug = $1 FOR UPDATE",
        )
        .bind(&slug)
        .fetch_optional(&mut *self.tx)
        .await?;

        match state {
            Some(Json(GroupState::Idle | GroupState::NoSession)) => {}
            _ => return Ok(false),
        }

        sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
            .bind(&slug)
            .bind(Json(GroupState::Attached { pid, started_at }))
            .execute(&mut *self.tx)
            .await?;
        Ok(true)
    }

    /// Returns a group to `Idle` without recording a run.
    ///
    /// Used when an interactive attach ends: the operator's session is not a
    /// dispatched run, so overwriting `last_run` would discard the real history.
    pub async fn release(&mut self, key: &GroupKey) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE session_groups SET state = $2, last_active = $3 WHERE slug = $1")
            .bind(key.slug())
            .bind(Json(GroupState::Idle))
            .bind(self.now)
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Mints a fresh session for a group, keeping its worktree and history.
    ///
    /// Returns the new session id. The next dispatch starts a new Claude
    /// conversation with `--session-id` rather than resuming the old one.
    pub async fn reset_session(&mut self, key: &GroupKey) -> Result<Uuid, sqlx::Error> {
        let session_id = Uuid::new_v4();
        sqlx::query(
            "UPDATE session_groups \
             SET session_id = $2, session_started = FALSE, last_active = $3 \
             WHERE slug = $1",
        )
        .bind(key.slug())
        .bind(session_id)
        .bind(self.now)
        .execute(&mut *self.tx)
        .await?;
        Ok(session_id)
    }

    /// Discards a group's queue, returning what was dropped.
    ///
    /// The events are returned rather than merely counted so the caller can show
    /// the operator which work is being thrown away.
    pub async fn drain_pending(&mut self, key: &GroupKey) -> Result<Vec<QueuedEvent>, sqlx::Error> {
        let rows = sqlx::query(
            "DELETE FROM pending_events WHERE group_slug = $1 \
             RETURNING id, event, received_at",
        )
        .bind(key.slug())
        .fetch_all(&mut *self.tx)
        .await?;
        Ok(pending_from_rows(&rows)?.into())
    }

    /// Flags a group for a completeness check and returns whether it existed.
    ///
    /// A blocked group is left alone: it is not re-checked automatically.
    pub async fn request_close(&mut self, key: &GroupKey) -> Result<bool, sqlx::Error> {
        let done = sqlx::query(
            "UPDATE session_groups SET close_requested_at = $2 \
             WHERE slug = $1 AND close_blocked IS NULL",
        )
        .bind(key.slug())
        .bind(self.now)
        .execute(&mut *self.tx)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Withdraws a group's close request.
    pub async fn clear_close_request(&mut self, key: &GroupKey) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE session_groups SET close_requested_at = NULL WHERE slug = $1")
            .bind(key.slug())
            .execute(&mut *self.tx)
            .await?;
        Ok(())
    }

    /// Marks a group as refusing automatic close, and clears its request.
    pub async fn block_close(&mut self, key: &GroupKey, reason: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE session_groups SET close_blocked = $2, close_requested_at = NULL \
             WHERE slug = $1",
        )
        .bind(key.slug())
        .bind(reason)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// Writes the audit row for a group being closed.
    pub async fn record_closed(&mut self, group: &Group, mode: &str) -> Result<(), sqlx::Error> {
        let branches: Vec<String> = group.branches.iter().cloned().collect();
        sqlx::query(
            "INSERT INTO closed_groups (slug, session_id, issues, branches, mode, closed_at) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(group.key.slug())
        .bind(group.session_id)
        .bind(&group.issues)
        .bind(&branches)
        .bind(mode)
        .bind(self.now)
        .execute(&mut *self.tx)
        .await?;
        Ok(())
    }

    /// Forgets a group entirely. Its queue goes with it, by cascade.
    ///
    /// Returns whether a row was removed. A later event for the same key builds
    /// the group again from scratch.
    pub async fn delete_group(&mut self, key: &GroupKey) -> Result<bool, sqlx::Error> {
        let done = sqlx::query("DELETE FROM session_groups WHERE slug = $1")
            .bind(key.slug())
            .execute(&mut *self.tx)
            .await?;
        Ok(done.rows_affected() > 0)
    }
}

/// Helpers shared by the test modules, including other modules' tests.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;
    use crate::linear::LinearIssue;
    use std::sync::Mutex;

    /// Clock the tests advance by hand, so expiry needs no sleeping.
    pub struct FakeClock(Mutex<DateTime<Utc>>);

    impl FakeClock {
        pub fn new(at: DateTime<Utc>) -> Arc<Self> {
            Arc::new(FakeClock(Mutex::new(at)))
        }
        pub fn advance(&self, by: chrono::Duration) {
            *self.0.lock().expect("clock") += by;
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> DateTime<Utc> {
            *self.0.lock().expect("clock")
        }
    }

    /// Fixed instant the tests measure from.
    pub fn epoch() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("valid")
            .with_timezone(&Utc)
    }

    /// A Linear event carrying the given session labels.
    pub fn linear_event(identifier: &str, session_labels: &[&str]) -> InboundEvent {
        InboundEvent::LinearIssueTodo {
            issue: LinearIssue {
                identifier: identifier.to_string(),
                title: "t".into(),
                description: "d".into(),
                labels: session_labels.iter().map(|s| s.to_string()).collect(),
                session_labels: session_labels.iter().map(|s| s.to_string()).collect(),
            },
            delivery_id: None,
        }
    }

    /// Runs a trivial child to completion and returns its now-dead pid.
    pub fn reaped_pid() -> u32 {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawn");
        let pid = child.id();
        child.wait().expect("wait");
        pid
    }

    /// This process's real start time.
    ///
    /// On Linux it must match `/proc` exactly or liveness checks reject it. On
    /// macOS there is no start time to compare, so any value serves.
    pub fn own_start_time() -> DateTime<Utc> {
        #[cfg(target_os = "linux")]
        {
            process_start_time(std::process::id()).expect("own start time from /proc")
        }
        #[cfg(not(target_os = "linux"))]
        {
            epoch()
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn closed_event_maps_to_same_group_as_todo() {
        use crate::linear::{ClosedIssue, ClosedKind};
        for labels in [&[][..], &["Grp"][..], &["a", "b"][..], &["Bad_Key"][..]] {
            let todo = tests_support::linear_event("NEX-1", labels);
            let closed = InboundEvent::LinearIssueClosed {
                issue: ClosedIssue {
                    identifier: "NEX-1".into(),
                    session_labels: labels.iter().map(|s| s.to_string()).collect(),
                    kind: ClosedKind::Completed,
                },
                delivery_id: None,
            };
            assert_eq!(group_key_for(&todo), group_key_for(&closed));
        }
    }

    use super::tests_support::*;
    use super::*;
    use crate::github::{GithubPrComment, PrCommentKind};

    // ── key derivation (no database) ─────────────────────────────────────────

    #[test]
    fn single_session_label_names_the_group() {
        assert_eq!(
            group_key_for(&linear_event("NEX-42", &["conductor-core"])),
            GroupKey::Named("conductor-core".into())
        );
    }

    #[test]
    fn a_dependency_review_has_a_valid_review_set_of_its_own() {
        let key = GroupKey::dependency_review("Lassemand/nexus.rs", 480);
        assert_eq!(key.slug(), "review-dep-lassemand-nexus-rs-pr-480");
        assert!(key.is_review());
        let long = GroupKey::dependency_review(&format!("o/{}", "é_x".repeat(60)), u64::MAX).slug();
        assert!(is_valid_named_key(&long), "{long}");
        assert!(long.ends_with(&format!("-pr-{}", u64::MAX)));
    }

    #[test]
    fn a_review_label_never_names_a_group() {
        for label in ["review-nex-12", "Review-anything"] {
            assert_eq!(
                linear_group_key("NEX-12", &[label.to_string()]),
                GroupKey::Issue("NEX-12".into()),
                "{label}"
            );
        }
        assert_eq!(
            linear_group_key("NEX-12", &["reviews".to_string()]),
            GroupKey::Named("reviews".into())
        );
    }

    #[test]
    fn an_issues_set_comes_from_its_session_label_among_all_its_labels() {
        let labels = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            issue_group_key("NEX-9", &labels(&["Bug", "session:Pr-Owner"])),
            GroupKey::Named("pr-owner".into())
        );
        assert_eq!(
            issue_group_key("NEX-9", &labels(&["Bug"])).slug(),
            "linear-nex-9"
        );
        assert_eq!(
            issue_group_key("NEX-9", &labels(&["session:a", "session:b"])),
            GroupKey::Issue("NEX-9".into())
        );
    }

    #[test]
    fn no_session_label_gives_the_issue_its_own_group() {
        assert_eq!(
            group_key_for(&linear_event("NEX-42", &[])),
            GroupKey::Issue("NEX-42".into())
        );
    }

    #[test]
    fn several_session_labels_fall_back_to_the_issue() {
        assert_eq!(
            group_key_for(&linear_event("NEX-42", &["one", "two"])),
            GroupKey::Issue("NEX-42".into())
        );
    }

    #[test]
    fn invalid_named_key_falls_back_to_the_issue() {
        for bad in [
            "../escape",
            "has space",
            "has/slash",
            "-leading",
            &"x".repeat(64),
        ] {
            assert_eq!(
                group_key_for(&linear_event("NEX-42", &[bad])),
                GroupKey::Issue("NEX-42".into()),
                "{bad:?} should have been rejected"
            );
        }
    }

    #[test]
    fn named_keys_are_lowercased_so_case_cannot_collide() {
        assert_eq!(
            group_key_for(&linear_event("NEX-42", &["Conductor-Core"])),
            GroupKey::Named("conductor-core".into())
        );
    }

    #[test]
    fn github_comments_are_unresolved() {
        let event = InboundEvent::GithubPrComment {
            comment: GithubPrComment {
                repo: "lassemand/nexus".into(),
                pr_number: 1,
                comment_id: 2,
                body: "b".into(),
                file_path: None,
                head_ref: None,
                head_repo: None,
                base_repo: None,
            },
            kind: PrCommentKind::Comment,
            delivery_id: None,
        };
        assert_eq!(group_key_for(&event), GroupKey::Unresolved);
    }

    #[test]
    fn slugs_are_path_safe() {
        assert_eq!(
            GroupKey::Named("conductor-core".into()).slug(),
            "conductor-core"
        );
        assert_eq!(GroupKey::Issue("NEX-42".into()).slug(), "linear-nex-42");
    }

    #[test]
    fn key_validation_boundaries() {
        assert!(is_valid_named_key("a"));
        assert!(is_valid_named_key("0"));
        assert!(is_valid_named_key(&"a".repeat(MAX_KEY_LEN)));
        assert!(!is_valid_named_key(&"a".repeat(MAX_KEY_LEN + 1)));
        assert!(!is_valid_named_key(""));
        assert!(!is_valid_named_key("-lead"));
        assert!(!is_valid_named_key("UPPER"));
        assert!(!is_valid_named_key("under_score"));
        assert!(!is_valid_named_key(".."));
    }

    // ── process liveness (no database) ───────────────────────────────────────

    #[test]
    fn starttime_is_parsed_past_a_comm_containing_spaces_and_parens() {
        // Field 2 is "(weird )name)" here — parsing must start after the LAST ')'.
        // Values are numbered to match their field position: field 3 holds "3".
        let fields: Vec<String> = (3..=52).map(|i| i.to_string()).collect();
        let stat = format!("1234 (weird )name) {}", fields.join(" "));
        assert_eq!(parse_starttime_ticks(&stat), Some(22));
        assert_eq!(parse_starttime_ticks("garbage"), None);
    }

    #[test]
    fn a_dead_pid_is_not_alive() {
        assert!(!process_alive(reaped_pid(), epoch()));
    }

    #[test]
    fn pid_zero_is_never_treated_as_alive() {
        // kill(0, 0) addresses the caller's process group and succeeds, so the
        // guard in pid_exists is what stops a dead run looking alive forever.
        assert!(!process_alive(0, epoch()));
    }

    // ── storage (needs Postgres; CI provides DATABASE_URL) ───────────────────

    fn registry(pool: PgPool, clock: Arc<FakeClock>) -> Registry {
        Registry::new(pool, clock, DEFAULT_IDLE_DAYS)
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn first_dispatch_starts_a_session_and_later_ones_resume_it(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = registry(pool, clock.clone());
        let key = GroupKey::Named("grp".into());

        let mut txn = reg.begin().await.expect("begin");
        let (first, resume) = txn.session_for_dispatch(&key).await.expect("dispatch");
        assert!(!resume, "a brand new session cannot be resumed");
        // The dispatcher marks this once a run has really used the id.
        txn.mark_session_started(&key).await.expect("started");
        txn.commit().await.expect("commit");

        clock.advance(chrono::Duration::days(DEFAULT_IDLE_DAYS - 1));
        let (second, resume) = reg.session_for_dispatch(&key).await.expect("dispatch");
        assert!(resume, "still inside the idle window");
        assert_eq!(first, second, "the same session is reused");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn session_expires_after_the_idle_window_but_the_group_survives(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = registry(pool.clone(), clock.clone());
        let key = GroupKey::Named("grp".into());

        let mut txn = reg.begin().await.expect("begin");
        let (first, _) = txn.session_for_dispatch(&key).await.expect("dispatch");
        txn.mark_session_started(&key).await.expect("started");
        txn.commit().await.expect("commit");

        // History the group accumulates and must not lose on expiry.
        sqlx::query(
            "UPDATE session_groups SET worktree = $2, branches = $3, issues = $4 WHERE slug = $1",
        )
        .bind(key.slug())
        .bind("/data/worktrees/grp")
        .bind(vec!["feature/NEX-1".to_string()])
        .bind(vec!["NEX-1".to_string()])
        .execute(&pool)
        .await
        .expect("seed history");

        clock.advance(chrono::Duration::days(DEFAULT_IDLE_DAYS + 1));
        let (second, resume) = reg.session_for_dispatch(&key).await.expect("dispatch");
        assert!(!resume, "past the window the session is not resumable");
        assert_ne!(first, second, "a fresh session id is minted");

        let groups = reg.snapshot().await.expect("snapshot");
        let group = groups.first().expect("group survived");
        assert!(!group.session_started);
        assert_eq!(group.worktree, PathBuf::from("/data/worktrees/grp"));
        assert!(group.branches.contains("feature/NEX-1"));
        assert_eq!(group.issues, vec!["NEX-1".to_string()]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn unstarted_session_is_never_resumed_however_recent(pool: PgPool) {
        let reg = registry(pool, FakeClock::new(epoch()));
        let key = GroupKey::Named("grp".into());

        reg.session_for_dispatch(&key).await.expect("dispatch");
        // No run has used the id, so resuming it would fail.
        let (_, resume) = reg.session_for_dispatch(&key).await.expect("dispatch");
        assert!(!resume);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn delivery_ids_are_deduplicated_and_survive_restart(pool: PgPool) {
        let reg = registry(pool, FakeClock::new(epoch()));

        assert!(reg.mark_delivery_seen(Some("a")).await.expect("mark"));
        assert!(!reg.mark_delivery_seen(Some("a")).await.expect("mark"));
        // Without an ID there is nothing to dedup on.
        assert!(reg.mark_delivery_seen(None).await.expect("mark"));
        assert!(reg.mark_delivery_seen(None).await.expect("mark"));
        // Still remembered by a separate handle, i.e. across a restart.
        assert!(!reg.mark_delivery_seen(Some("a")).await.expect("mark"));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn seen_deliveries_are_pruned_by_age_not_by_count(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = registry(pool.clone(), clock.clone());

        let mut txn = reg.begin().await.expect("begin");
        for i in 0..1500 {
            txn.mark_delivery_seen(Some(&format!("id-{i}")))
                .await
                .expect("mark");
        }
        txn.commit().await.expect("commit");
        assert!(reg.delivery_seen("id-0").await.expect("seen"));

        clock.advance(chrono::Duration::days(SEEN_DELIVERY_DAYS));
        assert!(reg.mark_delivery_seen(Some("later")).await.expect("mark"));
        assert!(reg.delivery_seen("id-0").await.expect("seen"));

        clock.advance(chrono::Duration::seconds(1));
        assert!(reg.mark_delivery_seen(Some("latest")).await.expect("mark"));
        let left: Vec<String> =
            sqlx::query_scalar("SELECT delivery_id FROM seen_deliveries ORDER BY seq")
                .fetch_all(&pool)
                .await
                .expect("deliveries");
        assert_eq!(left, ["later", "latest"]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn queued_events_round_trip(pool: PgPool) {
        let reg = registry(pool, FakeClock::new(epoch()));
        let key = GroupKey::Issue("NEX-7".into());
        let event = linear_event("NEX-7", &[]);

        let mut txn = reg.begin().await.expect("begin");
        txn.session_for_dispatch(&key).await.expect("dispatch");
        txn.enqueue(&key, &event).await.expect("enqueue");
        txn.commit().await.expect("commit");

        let groups = reg.snapshot().await.expect("snapshot");
        let group = groups.first().expect("group");
        assert_eq!(group.key, key);
        assert_eq!(group.pending.len(), 1);
        assert_eq!(
            group.pending[0].event, event,
            "the event survives serialisation"
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn stale_running_group_is_reset_to_lost(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = registry(pool.clone(), clock.clone());
        let key = GroupKey::Named("grp".into());
        let dead = reaped_pid();

        reg.session_for_dispatch(&key).await.expect("dispatch");
        sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
            .bind(key.slug())
            .bind(Json(GroupState::Running {
                pid: dead,
                started_at: epoch(),
            }))
            .execute(&pool)
            .await
            .expect("seed state");

        clock.advance(chrono::Duration::seconds(30));
        assert_eq!(reg.reconcile_stale_processes().await.expect("reconcile"), 1);

        let groups = reg.snapshot().await.expect("snapshot");
        let group = groups.first().expect("group");
        assert_eq!(
            group.state,
            GroupState::Idle,
            "reset because the pid is gone"
        );
        let outcome = group.last_run.as_ref().expect("an outcome was recorded");
        assert_eq!(outcome.result, RunResult::Lost);
        assert_eq!(outcome.duration, Duration::from_secs(30));
    }
}

/// Additional coverage required by NEX-127.
///
/// Kept in a second module so the tests NEX-126 needed while developing stay
/// distinguishable from the verification matrix added afterwards.
#[cfg(test)]
mod verification {
    use super::tests_support::*;
    use super::*;
    use tracing_test::traced_test;

    // ── key derivation ───────────────────────────────────────────────────────

    #[test]
    #[traced_test]
    fn two_session_labels_warn_before_falling_back() {
        let key = group_key_for(&linear_event("NEX-42", &["alpha", "beta"]));
        assert_eq!(key, GroupKey::Issue("NEX-42".into()));
        assert!(
            logs_contain("several session labels"),
            "the ambiguity should be reported, not silently resolved"
        );
    }

    #[test]
    #[traced_test]
    fn invalid_label_warns_before_falling_back() {
        let key = group_key_for(&linear_event("NEX-42", &["a/b"]));
        assert_eq!(key, GroupKey::Issue("NEX-42".into()));
        assert!(logs_contain("not a valid group key"));
    }

    #[test]
    fn case_variants_resolve_to_one_key() {
        let upper = group_key_for(&linear_event("NEX-1", &["Foo"]));
        let lower = group_key_for(&linear_event("NEX-2", &["foo"]));
        assert_eq!(upper, lower, "case must not create a second group");
        assert_eq!(upper.slug(), lower.slug());
    }

    // ── expiry ───────────────────────────────────────────────────────────────

    #[sqlx::test(migrations = "./migrations")]
    async fn just_inside_the_window_resumes(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = Registry::new(pool, clock.clone(), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("grp".into());

        let mut txn = reg.begin().await.expect("begin");
        let (first, _) = txn.session_for_dispatch(&key).await.expect("dispatch");
        txn.mark_session_started(&key).await.expect("started");
        txn.commit().await.expect("commit");

        // 6d23h — one hour short of expiry.
        clock.advance(chrono::Duration::days(6) + chrono::Duration::hours(23));
        let (second, resume) = reg.session_for_dispatch(&key).await.expect("dispatch");
        assert!(resume, "6d23h idle is still inside a 7 day window");
        assert_eq!(first, second);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn exactly_at_the_window_expires(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = Registry::new(pool, clock.clone(), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("grp".into());

        let mut txn = reg.begin().await.expect("begin");
        let (first, _) = txn.session_for_dispatch(&key).await.expect("dispatch");
        txn.mark_session_started(&key).await.expect("started");
        txn.commit().await.expect("commit");

        // Exactly 7d: the comparison is strict, so this is expired.
        clock.advance(chrono::Duration::days(DEFAULT_IDLE_DAYS));
        let (second, resume) = reg.session_for_dispatch(&key).await.expect("dispatch");
        assert!(!resume);
        assert_ne!(first, second);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_shorter_idle_window_moves_the_boundary(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        // What CONDUCTOR_IDLE_DAYS=1 configures.
        let reg = Registry::new(pool, clock.clone(), 1);
        let key = GroupKey::Named("grp".into());

        let mut txn = reg.begin().await.expect("begin");
        txn.session_for_dispatch(&key).await.expect("dispatch");
        txn.mark_session_started(&key).await.expect("started");
        txn.commit().await.expect("commit");

        clock.advance(chrono::Duration::hours(23));
        let (_, resume) = reg.session_for_dispatch(&key).await.expect("dispatch");
        assert!(resume, "23h is inside a 1 day window");

        clock.advance(chrono::Duration::days(1));
        let (_, resume) = reg.session_for_dispatch(&key).await.expect("dispatch");
        assert!(!resume, "past 1 day the session expires");
    }

    #[test]
    fn idle_days_parsing_falls_back_rather_than_failing() {
        assert_eq!(parse_idle_days(Some("1")), 1);
        assert_eq!(parse_idle_days(Some(" 3 ")), 3);
        assert_eq!(parse_idle_days(None), DEFAULT_IDLE_DAYS);
        assert_eq!(parse_idle_days(Some("")), DEFAULT_IDLE_DAYS);
        assert_eq!(parse_idle_days(Some("not-a-number")), DEFAULT_IDLE_DAYS);
        // Zero or negative would expire every session on every dispatch.
        assert_eq!(parse_idle_days(Some("0")), DEFAULT_IDLE_DAYS);
        assert_eq!(parse_idle_days(Some("-5")), DEFAULT_IDLE_DAYS);
    }

    // ── locking ──────────────────────────────────────────────────────────────

    #[sqlx::test(migrations = "./migrations")]
    async fn concurrent_writers_do_not_lose_updates(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = Registry::new(pool, clock, DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("grp".into());
        reg.session_for_dispatch(&key).await.expect("create group");

        // Two writers on separate connections. append_issue is a
        // read-modify-write, so without the advisory lock the two would
        // interleave and lose entries.
        const PER_WRITER: usize = 200;
        let mut writers = Vec::new();
        for writer in 0..2 {
            let reg = reg.clone();
            let key = key.clone();
            writers.push(tokio::spawn(async move {
                for i in 0..PER_WRITER {
                    let mut txn = reg.begin().await.expect("begin");
                    txn.append_issue(&key, &format!("W{writer}-{i}"))
                        .await
                        .expect("append");
                    txn.commit().await.expect("commit");
                }
            }));
        }
        for w in writers {
            w.await.expect("writer finished");
        }

        let groups = reg.snapshot().await.expect("snapshot");
        let issues = &groups.first().expect("group").issues;
        assert_eq!(
            issues.len(),
            PER_WRITER * 2,
            "every append must survive; a short count means updates were lost"
        );
        // And no entry was duplicated or corrupted.
        let unique: std::collections::BTreeSet<_> = issues.iter().collect();
        assert_eq!(unique.len(), PER_WRITER * 2);
    }

    // ── unreadable stored data ───────────────────────────────────────────────

    #[sqlx::test(migrations = "./migrations")]
    async fn unparseable_stored_json_errors_rather_than_panicking(pool: PgPool) {
        let reg = Registry::new(pool.clone(), FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("grp".into());
        reg.session_for_dispatch(&key).await.expect("create group");

        // A state object that is valid JSON but not a GroupState — the closest
        // analogue to the corrupt-file case now that there is no file.
        sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
            .bind(key.slug())
            .bind(serde_json::json!({"state": "nonsense"}))
            .execute(&pool)
            .await
            .expect("seed bad state");

        // Must surface as an error, not unwind.
        assert!(
            reg.snapshot().await.is_err(),
            "unreadable stored data should be reported, not panic or be silently dropped"
        );
    }

    // ── stale PID recovery ───────────────────────────────────────────────────

    #[sqlx::test(migrations = "./migrations")]
    async fn a_live_process_with_matching_start_time_keeps_running(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = Registry::new(pool.clone(), clock, DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("grp".into());
        reg.session_for_dispatch(&key).await.expect("create group");

        let running = GroupState::Running {
            pid: std::process::id(),
            started_at: own_start_time(),
        };
        sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
            .bind(key.slug())
            .bind(Json(&running))
            .execute(&pool)
            .await
            .expect("seed state");

        assert_eq!(
            reg.reconcile_stale_processes().await.expect("reconcile"),
            0,
            "this process is alive, so its run must not be reaped"
        );
        let groups = reg.snapshot().await.expect("snapshot");
        assert_eq!(groups.first().expect("group").state, running);
    }

    /// PID reuse is only detectable where `/proc` exposes a start time.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_reused_pid_is_treated_as_dead() {
        let pid = std::process::id();
        let actual = process_start_time(pid).expect("own start time");

        assert!(process_alive(pid, actual), "the real start time matches");
        // Same live PID, start time from before a restart: a different process.
        assert!(
            !process_alive(pid, actual - chrono::Duration::seconds(60)),
            "a mismatched start time means the PID was recycled"
        );
    }
}

#[cfg(test)]
mod tmux_model {
    use super::tests_support::*;
    use super::*;
    use crate::tmux::TmuxError;
    use std::collections::BTreeSet as Set;
    use std::path::Path;
    use std::sync::Mutex;

    fn at(secs: i64) -> DateTime<Utc> {
        epoch() + chrono::Duration::seconds(secs)
    }

    // ── transition table (no database) ───────────────────────────────────────

    #[test]
    fn hooks_walk_the_happy_path() {
        let mut s = GroupState::Starting { since: at(0) };
        s = state_after_hook(&s, HookEvent::SessionStart, 7, at(1)).unwrap();
        assert_eq!(
            s,
            GroupState::Ready {
                pane_pid: 7,
                since: at(1)
            }
        );
        s = state_after_hook(&s, HookEvent::UserPromptSubmit, 7, at(2)).unwrap();
        assert_eq!(
            s,
            GroupState::Busy {
                since: at(2),
                delivered_event: None
            }
        );
        s = state_after_hook(&s, HookEvent::Stop, 7, at(3)).unwrap();
        assert_eq!(
            s,
            GroupState::Ready {
                pane_pid: 7,
                since: at(3)
            }
        );
        s = state_after_hook(&s, HookEvent::SessionEnd, 7, at(4)).unwrap();
        assert_eq!(s, GroupState::NoSession);
    }

    #[test]
    fn a_delivered_prompt_keeps_its_event_id() {
        let s = GroupState::Delivering {
            since: at(0),
            event_id: 42,
        };
        assert_eq!(
            state_after_hook(&s, HookEvent::UserPromptSubmit, 0, at(1)),
            Some(GroupState::Busy {
                since: at(1),
                delivered_event: Some(42)
            })
        );
    }

    #[test]
    fn out_of_order_hooks_are_ignored() {
        let busy = GroupState::Busy {
            since: at(0),
            delivered_event: Some(1),
        };
        let delivering = GroupState::Delivering {
            since: at(0),
            event_id: 1,
        };
        for ev in [
            HookEvent::Stop,
            HookEvent::UserPromptSubmit,
            HookEvent::SessionEnd,
        ] {
            if ev != HookEvent::SessionEnd {
                assert_eq!(
                    state_after_hook(&GroupState::NoSession, ev, 0, at(1)),
                    None,
                    "{ev:?}"
                );
            }
        }
        assert_eq!(
            state_after_hook(&GroupState::NoSession, HookEvent::SessionEnd, 0, at(1)),
            None
        );
        // A late Stop from the previous turn while the next is being pasted.
        assert_eq!(
            state_after_hook(&delivering, HookEvent::Stop, 0, at(1)),
            None
        );
        // /clear or compaction mid-turn.
        assert_eq!(
            state_after_hook(&busy, HookEvent::SessionStart, 0, at(1)),
            None
        );
        // Legacy states are never touched by hooks.
        for legacy in [
            GroupState::Idle,
            GroupState::Running {
                pid: 1,
                started_at: at(0),
            },
        ] {
            for ev in [
                HookEvent::SessionStart,
                HookEvent::UserPromptSubmit,
                HookEvent::Stop,
                HookEvent::SessionEnd,
            ] {
                assert_eq!(state_after_hook(&legacy, ev, 0, at(1)), None);
            }
        }
    }

    #[test]
    fn new_states_round_trip_through_json() {
        for s in [
            GroupState::NoSession,
            GroupState::Starting { since: at(0) },
            GroupState::Ready {
                pane_pid: 3,
                since: at(0),
            },
            GroupState::Delivering {
                since: at(0),
                event_id: 9,
            },
            GroupState::Busy {
                since: at(0),
                delivered_event: None,
            },
        ] {
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(serde_json::from_str::<GroupState>(&json).unwrap(), s);
            assert!(s.is_tmux());
        }
    }

    // ── against the database ─────────────────────────────────────────────────

    async fn seed(reg: &Registry, key: &GroupKey, state: &GroupState) -> Uuid {
        let mut txn = reg.begin().await.expect("begin");
        let (id, _) = txn.session_for_dispatch(key).await.expect("group");
        txn.commit().await.expect("commit");
        set_state(reg, key, state).await;
        id
    }

    async fn set_state(reg: &Registry, key: &GroupKey, state: &GroupState) {
        sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
            .bind(key.slug())
            .bind(Json(state))
            .execute(&reg.pool)
            .await
            .expect("set state");
    }

    async fn state_of(reg: &Registry, key: &GroupKey) -> Group {
        reg.group_by_slug(&key.slug())
            .await
            .unwrap()
            .expect("group")
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn hooks_for_unknown_sessions_change_nothing(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("g".into());
        seed(&reg, &key, &GroupState::NoSession).await;
        let r = reg
            .apply_hook(Uuid::new_v4(), HookEvent::SessionStart, 1)
            .await
            .unwrap();
        assert_eq!(r, None);
        assert_eq!(state_of(&reg, &key).await.state, GroupState::NoSession);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn stop_for_a_group_without_a_session_is_ignored(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("g".into());
        let id = seed(&reg, &key, &GroupState::NoSession).await;
        assert_eq!(reg.apply_hook(id, HookEvent::Stop, 1).await.unwrap(), None);
        assert_eq!(state_of(&reg, &key).await.state, GroupState::NoSession);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn session_end_under_a_turn_records_it_lost(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = Registry::new(pool, clock.clone(), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("g".into());
        let id = seed(
            &reg,
            &key,
            &GroupState::Busy {
                since: epoch(),
                delivered_event: None,
            },
        )
        .await;
        clock.advance(chrono::Duration::seconds(30));
        reg.apply_hook(id, HookEvent::SessionEnd, 0)
            .await
            .unwrap()
            .expect("applied");
        let g = state_of(&reg, &key).await;
        assert_eq!(g.state, GroupState::NoSession);
        assert_eq!(g.last_run.expect("outcome").result, RunResult::Lost);
    }

    #[derive(Default)]
    struct FakeRuntime {
        live: Mutex<Set<String>>,
        killed: Mutex<Vec<String>>,
    }

    impl FakeRuntime {
        fn with(names: &[&str]) -> Self {
            Self {
                live: Mutex::new(names.iter().map(|s| s.to_string()).collect()),
                killed: Mutex::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl SessionRuntime for FakeRuntime {
        async fn start(
            &self,
            slug: &str,
            _: &Path,
            _: &[String],
            _: &[(String, String)],
        ) -> Result<(), TmuxError> {
            self.live.lock().unwrap().insert(slug.into());
            Ok(())
        }
        async fn exists(&self, slug: &str) -> bool {
            self.live.lock().unwrap().contains(slug)
        }
        async fn pane_pid(&self, _: &str) -> Option<u32> {
            Some(1)
        }
        async fn clients(&self, _: &str) -> Vec<String> {
            vec![]
        }
        async fn list_sessions(&self) -> Result<Vec<String>, TmuxError> {
            Ok(self.live.lock().unwrap().iter().cloned().collect())
        }
        async fn deliver(&self, _: &str, _: &str) -> Result<(), TmuxError> {
            Ok(())
        }
        async fn submit(&self, _: &str) -> Result<(), TmuxError> {
            Ok(())
        }
        async fn interrupt(&self, _: &str) -> Result<(), TmuxError> {
            Ok(())
        }
        async fn kill(&self, slug: &str) -> Result<(), TmuxError> {
            self.live.lock().unwrap().remove(slug);
            self.killed.lock().unwrap().push(slug.into());
            Ok(())
        }
        async fn detach_clients(&self, _: &str) -> Result<(), TmuxError> {
            Ok(())
        }
        fn attach_command(&self, _: &str, _: bool) -> Vec<String> {
            vec![]
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn reconcile_resets_groups_whose_session_vanished(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = Registry::new(pool, clock.clone(), DEFAULT_IDLE_DAYS);
        let (busy, ready, alive, legacy) = (
            GroupKey::Named("busy".into()),
            GroupKey::Named("ready".into()),
            GroupKey::Named("alive".into()),
            GroupKey::Named("legacy".into()),
        );
        seed(
            &reg,
            &busy,
            &GroupState::Busy {
                since: epoch(),
                delivered_event: Some(1),
            },
        )
        .await;
        seed(
            &reg,
            &ready,
            &GroupState::Ready {
                pane_pid: 1,
                since: epoch(),
            },
        )
        .await;
        seed(
            &reg,
            &alive,
            &GroupState::Ready {
                pane_pid: 1,
                since: epoch(),
            },
        )
        .await;
        seed(&reg, &legacy, &GroupState::Idle).await;
        clock.advance(chrono::Duration::seconds(60));

        let rt = FakeRuntime::with(&["alive"]);
        assert_eq!(
            reg.reconcile_tmux(&rt, LostCause::SessionVanished)
                .await
                .unwrap(),
            (2, 0)
        );

        let g = state_of(&reg, &busy).await;
        assert_eq!(g.state, GroupState::NoSession);
        assert_eq!(g.last_run.expect("outcome").result, RunResult::Lost);
        let g = state_of(&reg, &ready).await;
        assert_eq!(g.state, GroupState::NoSession);
        assert!(g.last_run.is_none(), "an idle group lost no turn");
        assert!(matches!(
            state_of(&reg, &alive).await.state,
            GroupState::Ready { .. }
        ));
        assert_eq!(state_of(&reg, &legacy).await.state, GroupState::Idle);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn events_arriving_during_a_start_do_not_change_the_session_id(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = Registry::new(pool, clock.clone(), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("g".into());
        let launched = seed(&reg, &key, &GroupState::Starting { since: epoch() }).await;

        // Every webhook calls this to create the group; none may re-mint the id
        // of a session that is launching, or its hooks are ignored.
        for state in [
            GroupState::Starting { since: epoch() },
            GroupState::Ready {
                pane_pid: 1,
                since: epoch(),
            },
        ] {
            set_state(&reg, &key, &state).await;
            // Even idle for longer than the expiry window.
            clock.advance(chrono::Duration::days(DEFAULT_IDLE_DAYS + 1));
            let mut txn = reg.begin().await.expect("begin");
            let (id, _) = txn.session_for_dispatch(&key).await.expect("dispatch");
            txn.commit().await.expect("commit");
            assert_eq!(id, launched, "{state:?}");
        }
        assert_eq!(state_of(&reg, &key).await.session_id, launched);

        // With no live session the usual expiry applies again.
        set_state(&reg, &key, &GroupState::NoSession).await;
        let mut txn = reg.begin().await.expect("begin");
        txn.mark_session_started(&key).await.expect("started");
        txn.commit().await.expect("commit");
        // A transaction fixes its clock when it begins, so advance first.
        clock.advance(chrono::Duration::days(DEFAULT_IDLE_DAYS + 1));
        let mut txn = reg.begin().await.expect("begin");
        let (fresh, resumable) = txn.session_for_dispatch(&key).await.expect("dispatch");
        txn.commit().await.expect("commit");
        assert!(!resumable);
        assert_ne!(fresh, launched);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn reconcile_gives_a_fresh_starting_group_time(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("new".into());
        seed(&reg, &key, &GroupState::Starting { since: epoch() }).await;
        assert_eq!(
            reg.reconcile_tmux(&FakeRuntime::default(), LostCause::SessionVanished)
                .await
                .unwrap(),
            (0, 0)
        );
        assert!(matches!(
            state_of(&reg, &key).await.state,
            GroupState::Starting { .. }
        ));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn reconcile_kills_sessions_with_no_group(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("known".into());
        seed(
            &reg,
            &key,
            &GroupState::Ready {
                pane_pid: 1,
                since: epoch(),
            },
        )
        .await;
        let rt = FakeRuntime::with(&["known", "stray"]);
        assert_eq!(
            reg.reconcile_tmux(&rt, LostCause::SessionVanished)
                .await
                .unwrap(),
            (0, 1)
        );
        assert_eq!(*rt.killed.lock().unwrap(), vec!["stray".to_string()]);
    }

    async fn enqueue_event(reg: &Registry, key: &GroupKey, event: &InboundEvent) -> i64 {
        let mut txn = reg.begin().await.expect("begin");
        txn.session_for_dispatch(key).await.expect("group");
        txn.enqueue(key, event).await.expect("enqueue");
        txn.commit().await.expect("commit");
        sqlx::query_scalar("SELECT MAX(id) FROM pending_events WHERE group_slug = $1")
            .bind(key.slug())
            .fetch_one(&reg.pool)
            .await
            .expect("id")
    }

    fn busy(event_id: i64) -> GroupState {
        GroupState::Busy {
            since: epoch(),
            delivered_event: Some(event_id),
        }
    }

    fn checks_failed(issue: &str) -> InboundEvent {
        InboundEvent::PrChecksFailed {
            repo: "o/r".into(),
            pr_number: 7,
            head_ref: "feature/x".into(),
            head_sha: "abc".into(),
            issue: issue.into(),
            failed: vec![],
        }
    }

    async fn notices(reg: &Registry) -> Vec<String> {
        reg.recovery_notices(100)
            .await
            .unwrap()
            .into_iter()
            .map(|n| format!("{}: {}", n.issue, n.body))
            .collect()
    }

    async fn attempts(reg: &Registry, key: &GroupKey, issue: &str) -> Option<u32> {
        reg.lost_resumes()
            .await
            .unwrap()
            .into_iter()
            .find(|l| l.group == key.slug() && l.issue == issue)
            .map(|l| l.attempts)
    }

    fn resumes(g: &Group) -> Vec<&QueuedEvent> {
        g.pending
            .iter()
            .filter(|q| matches!(q.event, InboundEvent::ResumeLost { .. }))
            .collect()
    }

    /// Loses whatever turn the group is in, the way the tmux path does.
    async fn lose(reg: &Registry, key: &GroupKey, cause: LostCause) -> bool {
        let mut txn = reg.begin().await.expect("begin");
        let changed = txn
            .mark_session_gone(key, cause, chrono::Duration::zero())
            .await
            .expect("gone");
        txn.commit().await.expect("commit");
        changed
    }

    async fn check_startup_or_tmux_loss(pool: PgPool, cause: LostCause) {
        let clock = FakeClock::new(epoch());
        let reg = Registry::new(pool, clock.clone(), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("set".into());
        let todo = linear_event("NEX-1", &["set"]);
        let task = enqueue_event(&reg, &key, &todo).await;
        let later = linear_event("NEX-2", &["set"]);
        enqueue_event(&reg, &key, &later).await;
        set_state(&reg, &key, &busy(task)).await;
        clock.advance(chrono::Duration::seconds(60));

        assert_eq!(
            reg.reconcile_tmux(&FakeRuntime::default(), cause)
                .await
                .unwrap(),
            (1, 0)
        );

        let g = state_of(&reg, &key).await;
        assert_eq!(g.state, GroupState::NoSession);
        assert_eq!(
            g.last_run.as_ref().expect("outcome").result,
            RunResult::Lost
        );
        assert_eq!(g.pending.len(), 2, "{:?}", g.pending);
        match &g.pending[0].event {
            InboundEvent::ResumeLost {
                original,
                issue,
                cause: c,
                attempt,
                max,
                not_before,
                checked,
                ..
            } => {
                assert_eq!(**original, todo);
                assert_eq!(issue.as_deref(), Some("NEX-1"));
                assert_eq!(*c, cause);
                assert_eq!((*attempt, *max), (1, 2));
                assert_eq!(*not_before, epoch() + chrono::Duration::seconds(180));
                assert!(!checked);
            }
            other => panic!("the resume must be first, got {other:?}"),
        }
        assert_eq!(g.pending[1].event, later);
        assert_eq!(attempts(&reg, &key, "NEX-1").await, Some(1));
        assert_eq!(
            notices(&reg).await,
            vec![format!(
                "NEX-1: Run interrupted ({}) at 2026-01-01T00:01:00Z; resuming in 2 minutes (attempt 1 of 2).",
                cause.as_str()
            )]
        );

        set_state(
            &reg,
            &key,
            &GroupState::Ready {
                pane_pid: 1,
                since: epoch(),
            },
        )
        .await;
        let mut txn = reg.begin().await.unwrap();
        let next = txn.begin_delivery(&key).await.unwrap().expect("claimed");
        txn.commit().await.unwrap();
        assert!(
            matches!(next.event, InboundEvent::ResumeLost { .. }),
            "delivery takes the resume before older work"
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_busy_group_found_at_startup_queues_one_resume_at_the_front(pool: PgPool) {
        check_startup_or_tmux_loss(pool, LostCause::PodRestart).await;
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_vanished_tmux_session_queues_one_resume_at_the_front(pool: PgPool) {
        check_startup_or_tmux_loss(pool, LostCause::SessionVanished).await;
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_crash_before_delivery_still_leaves_exactly_one_resume(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = Registry::new(pool.clone(), clock.clone(), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("set".into());
        let task = enqueue_event(&reg, &key, &linear_event("NEX-1", &["set"])).await;
        set_state(&reg, &key, &busy(task)).await;

        {
            let mut txn = reg.begin().await.unwrap();
            assert!(txn
                .mark_session_gone(&key, LostCause::PodRestart, chrono::Duration::zero())
                .await
                .unwrap());
        }
        let g = state_of(&reg, &key).await;
        assert_eq!(g.state, busy(task), "an uncommitted loss changes nothing");
        assert!(resumes(&g).is_empty());
        assert!(notices(&reg).await.is_empty());

        assert!(lose(&reg, &key, LostCause::PodRestart).await);
        let restarted = Registry::new(pool, clock.clone(), DEFAULT_IDLE_DAYS);
        clock.advance(chrono::Duration::minutes(5));
        restarted
            .reconcile_tmux(&FakeRuntime::default(), LostCause::PodRestart)
            .await
            .unwrap();
        assert!(!lose(&restarted, &key, LostCause::PodRestart).await);
        let g = state_of(&restarted, &key).await;
        assert_eq!(resumes(&g).len(), 1, "{:?}", g.pending);
        assert_eq!(g.pending.len(), 1, "the lost task itself is gone");
        assert_eq!(notices(&restarted).await.len(), 1);
        assert_eq!(attempts(&restarted, &key, "NEX-1").await, Some(1));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_attempt_limit_comments_once_and_queues_nothing_more(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Issue("NEX-5".into());
        let mut delivered = enqueue_event(&reg, &key, &linear_event("NEX-5", &[])).await;
        for attempt in 1..=2 {
            set_state(&reg, &key, &busy(delivered)).await;
            assert!(lose(&reg, &key, LostCause::SessionVanished).await);
            let g = state_of(&reg, &key).await;
            let queued = resumes(&g);
            assert_eq!(queued.len(), 1, "attempt {attempt}");
            assert!(
                matches!(&queued[0].event, InboundEvent::ResumeLost { attempt: a, .. } if *a == attempt)
            );
            delivered = queued[0].id;
        }
        set_state(&reg, &key, &busy(delivered)).await;
        assert!(lose(&reg, &key, LostCause::SessionVanished).await);
        let g = state_of(&reg, &key).await;
        assert!(g.pending.is_empty(), "nothing is queued past the limit");
        assert_eq!(attempts(&reg, &key, "NEX-5").await, Some(3));

        let follow_up = enqueue_event(&reg, &key, &checks_failed("NEX-5")).await;
        set_state(&reg, &key, &busy(follow_up)).await;
        assert!(lose(&reg, &key, LostCause::PodRestart).await);
        assert!(state_of(&reg, &key).await.pending.is_empty());

        let all = notices(&reg).await;
        assert_eq!(all.len(), 3, "{all:?}");
        assert!(all[1].contains("attempt 2 of 2"), "{all:?}");
        assert_eq!(
            all[2],
            "NEX-5: Run lost 3 times in a row (last cause: session vanished); not restarted \
             automatically. Likely out of memory — move the issue to Todo to retry."
        );
        let given_up = reg.lost_resumes().await.unwrap();
        assert!(given_up[0].given_up);

        enqueue_event(&reg, &key, &linear_event("NEX-5", &[])).await;
        assert_eq!(
            attempts(&reg, &key, "NEX-5").await,
            None,
            "moving the issue to Todo again starts a fresh count"
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_new_todo_replaces_the_queued_resume_for_its_issue(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("set".into());
        let task = enqueue_event(&reg, &key, &linear_event("NEX-1", &["set"])).await;
        let other = enqueue_event(&reg, &key, &linear_event("NEX-2", &["set"])).await;
        set_state(&reg, &key, &busy(task)).await;
        assert!(lose(&reg, &key, LostCause::PodRestart).await);
        assert_eq!(resumes(&state_of(&reg, &key).await).len(), 1);

        let todo = linear_event("NEX-1", &["set"]);
        enqueue_event(&reg, &key, &todo).await;
        let g = state_of(&reg, &key).await;
        assert!(resumes(&g).is_empty(), "{:?}", g.pending);
        let ids: Vec<_> = g.pending.iter().map(|q| q.event.clone()).collect();
        assert_eq!(ids.len(), 2);
        assert!(g.pending.iter().any(|q| q.id == other));
        assert_eq!(attempts(&reg, &key, "NEX-1").await, None);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_new_todo_leaves_a_resume_being_worked_on(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("set".into());
        let task = enqueue_event(&reg, &key, &linear_event("NEX-1", &["set"])).await;
        set_state(&reg, &key, &busy(task)).await;
        assert!(lose(&reg, &key, LostCause::PodRestart).await);
        let resume = resumes(&state_of(&reg, &key).await)[0].id;
        set_state(&reg, &key, &busy(resume)).await;

        enqueue_event(&reg, &key, &linear_event("NEX-1", &["set"])).await;
        let g = state_of(&reg, &key).await;
        assert_eq!(resumes(&g).len(), 1, "the running resume is not deleted");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_turn_that_completes_resets_the_count(pool: PgPool) {
        let clock = FakeClock::new(epoch());
        let reg = Registry::new(pool, clock.clone(), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("set".into());
        let task = enqueue_event(&reg, &key, &linear_event("NEX-1", &["set"])).await;
        set_state(&reg, &key, &busy(task)).await;
        assert!(lose(&reg, &key, LostCause::PodRestart).await);
        assert_eq!(attempts(&reg, &key, "NEX-1").await, Some(1));

        let resume = resumes(&state_of(&reg, &key).await)[0].id;
        clock.advance(chrono::Duration::minutes(3));
        set_state(
            &reg,
            &key,
            &GroupState::Busy {
                since: epoch() + chrono::Duration::minutes(3),
                delivered_event: Some(resume),
            },
        )
        .await;
        clock.advance(chrono::Duration::minutes(1));
        let session = state_of(&reg, &key).await.session_id;
        reg.apply_hook(session, HookEvent::Stop, 1)
            .await
            .unwrap()
            .expect("applied");
        let g = state_of(&reg, &key).await;
        assert!(g.pending.is_empty());
        assert_eq!(g.last_run.expect("outcome").result, RunResult::Completed);
        assert_eq!(attempts(&reg, &key, "NEX-1").await, None);
        assert_eq!(g.issues, vec!["NEX-1".to_string(), "NEX-1".to_string()]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_delivering_loss_also_resumes(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("set".into());
        let feedback = InboundEvent::ReviewFeedback {
            repo: "o/r".into(),
            pr_number: 3,
            head_sha: "abc".into(),
            review_id: 9,
            review_url: "u".into(),
            blocking: 0,
            non_blocking: 1,
            verdict: "approve".into(),
            issue: "NEX-3".into(),
            discarded: None,
        };
        let id = enqueue_event(&reg, &key, &feedback).await;
        set_state(
            &reg,
            &key,
            &GroupState::Delivering {
                since: epoch(),
                event_id: id,
            },
        )
        .await;
        assert!(lose(&reg, &key, LostCause::SessionVanished).await);
        let g = state_of(&reg, &key).await;
        let queued = resumes(&g);
        assert_eq!(queued.len(), 1);
        assert!(
            matches!(&queued[0].event, InboundEvent::ResumeLost { original, issue, .. }
                if **original == feedback && issue.as_deref() == Some("NEX-3"))
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn two_losses_in_a_row_never_queue_two_resumes_for_one_issue(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("set".into());
        let task = enqueue_event(&reg, &key, &linear_event("NEX-1", &["set"])).await;
        set_state(&reg, &key, &busy(task)).await;
        assert!(lose(&reg, &key, LostCause::PodRestart).await);

        let follow_up = enqueue_event(&reg, &key, &checks_failed("NEX-1")).await;
        set_state(&reg, &key, &busy(follow_up)).await;
        assert!(lose(&reg, &key, LostCause::SessionVanished).await);

        let g = state_of(&reg, &key).await;
        assert_eq!(resumes(&g).len(), 1, "{:?}", g.pending);
        assert_eq!(attempts(&reg, &key, "NEX-1").await, Some(1));
        assert_eq!(notices(&reg).await.len(), 1);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn review_sets_and_a_session_end_are_not_resumed(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let review = GroupKey::review("NEX-8").expect("key");
        let id = enqueue_event(&reg, &review, &linear_event("NEX-8", &[])).await;
        set_state(&reg, &review, &busy(id)).await;
        assert!(lose(&reg, &review, LostCause::PodRestart).await);
        assert!(state_of(&reg, &review).await.pending.is_empty());

        let key = GroupKey::Named("set".into());
        let id = enqueue_event(&reg, &key, &linear_event("NEX-1", &["set"])).await;
        set_state(&reg, &key, &busy(id)).await;
        let session = state_of(&reg, &key).await.session_id;
        reg.apply_hook(session, HookEvent::SessionEnd, 0)
            .await
            .unwrap()
            .expect("applied");
        assert!(state_of(&reg, &key).await.pending.is_empty());
        assert!(notices(&reg).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn resuming_can_be_turned_off(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS).with_resume(
            ResumeSettings {
                delay: Duration::from_secs(60),
                max: 0,
            },
        );
        let key = GroupKey::Named("set".into());
        let id = enqueue_event(&reg, &key, &linear_event("NEX-1", &["set"])).await;
        set_state(&reg, &key, &busy(id)).await;
        assert!(lose(&reg, &key, LostCause::PodRestart).await);
        assert!(state_of(&reg, &key).await.pending.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_failed_resume_start_falls_back_to_one_fresh_session(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("set".into());
        let id = enqueue_event(&reg, &key, &linear_event("NEX-1", &["set"])).await;
        set_state(&reg, &key, &busy(id)).await;
        assert!(lose(&reg, &key, LostCause::PodRestart).await);
        let before = state_of(&reg, &key).await.session_id;

        let mut txn = reg.begin().await.unwrap();
        assert!(txn.fall_back_to_fresh_session(&key).await.unwrap());
        txn.commit().await.unwrap();
        let g = state_of(&reg, &key).await;
        assert_ne!(g.session_id, before);
        assert!(!g.session_started);
        assert!(matches!(
            &g.pending[0].event,
            InboundEvent::ResumeLost {
                fresh_fallback: true,
                ..
            }
        ));

        let mut txn = reg.begin().await.unwrap();
        assert!(
            !txn.fall_back_to_fresh_session(&key).await.unwrap(),
            "only once"
        );
        txn.commit().await.unwrap();
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_checked_resume_is_marked_and_a_dropped_one_removed(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), DEFAULT_IDLE_DAYS);
        let key = GroupKey::Named("set".into());
        let id = enqueue_event(&reg, &key, &linear_event("NEX-1", &["set"])).await;
        set_state(&reg, &key, &busy(id)).await;
        assert!(lose(&reg, &key, LostCause::PodRestart).await);
        let resume = resumes(&state_of(&reg, &key).await)[0].id;

        let mut txn = reg.begin().await.unwrap();
        assert!(txn.mark_resume_checked(resume).await.unwrap());
        txn.commit().await.unwrap();
        assert!(matches!(
            &state_of(&reg, &key).await.pending[0].event,
            InboundEvent::ResumeLost { checked: true, .. }
        ));

        set_state(&reg, &key, &busy(resume)).await;
        let mut txn = reg.begin().await.unwrap();
        assert!(
            !txn.drop_resume(&key, resume).await.unwrap(),
            "a resume being worked on stays"
        );
        txn.commit().await.unwrap();
        set_state(&reg, &key, &GroupState::NoSession).await;
        let mut txn = reg.begin().await.unwrap();
        assert!(txn.drop_resume(&key, resume).await.unwrap());
        txn.commit().await.unwrap();
        assert!(state_of(&reg, &key).await.pending.is_empty());
    }
}
