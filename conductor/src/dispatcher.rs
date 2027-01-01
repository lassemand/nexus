//! Dispatcher: routes accepted events to Claude Code sessions.
//!
//! Runs serially within a session group and in parallel across groups, up to a
//! global cap. Each group works in its own git worktree, so parallel sessions
//! never share a checkout.
//!
//! Replaces the previous arrangement, where every event resumed one hardcoded
//! session in the background — two events close together produced two
//! concurrent resumes of the same conversation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio::sync::{mpsc, Mutex, Notify};

use crate::github::PrCommentKind;
use crate::review::app::ReviewerApp;

use crate::closing::{close_group, CloseMode, CloseOutcome};
use crate::hooks::HookState;
use crate::linear_api::{IssueSetSource, LinearApiError};
use crate::pr_sets::{PrSetCandidate, PullRequestState};
use crate::recovery::{LostCause, ResumeArgs, ResumeSettings};
use crate::registry::{Group, GroupKey, GroupState, QueuedEvent, Registry, RunResult};
use crate::resolve::{fallback_key, GroupResolver};
use crate::review::{ReviewArgs, ReviewConfig, ReviewDeps, ReviewLinear, Reviews};
use crate::tmux::SessionRuntime;
use crate::{Accepted, EventAcceptor, EventSink, InboundEvent};

/// How long the scheduler waits before re-scanning when nothing wakes it.
///
/// The CLI mutates the registry from another process, so polling is how those
/// changes take effect without inventing an IPC channel.
const DEFAULT_RESCAN_INTERVAL: Duration = Duration::from_secs(5);

/// How long to wait for `Stop` after interrupting a timed-out turn.
const DEFAULT_INTERRUPT_GRACE: Duration = Duration::from_secs(30);

/// How long a set is left alone after its session failed to start.
const DEFAULT_START_BACKOFF: Duration = Duration::from_secs(300);

/// How often to re-send Enter while waiting for a delivery to be confirmed.
///
/// Short enough that a lost first Enter costs a second or two rather than the
/// whole deliver timeout, long enough that a delivery which is simply slow to
/// confirm is not pelted with keystrokes.
const SUBMIT_RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// How often tasks waiting on a hook re-read the registry even without a signal.
const HOOK_POLL: Duration = Duration::from_millis(250);

/// How long a resume waits after Linear could not be read before it is
/// checked again.
const RESUME_CHECK_RETRY: Duration = Duration::from_secs(30);

/// Longest wait between two Linear checks of one resume; the wait doubles per
/// failure from [`RESUME_CHECK_RETRY`] up to this.
const RESUME_CHECK_RETRY_MAX: Duration = Duration::from_secs(300);

/// The wait after `failures` failed checks in a row (at least one).
fn resume_check_backoff(failures: u32) -> Duration {
    RESUME_CHECK_RETRY
        .saturating_mul(1u32 << failures.saturating_sub(1).min(8))
        .min(RESUME_CHECK_RETRY_MAX)
}

/// How long a Linear comment about a lost run is retried before it is dropped.
const NOTICE_MAX_AGE_HOURS: i64 = 24;

/// Linear states a lost turn's issue may be in for its resume to go ahead.
const RESUMABLE_STATES: [&str; 2] = ["In Progress", "Todo"];

/// Settings shared by `conductor serve` and `conductor sessions`.
///
/// Both surfaces need to know where the repository, the worktrees and the state
/// live, and which binary to run. Defining them once means the two cannot
/// disagree about a default and then operate on different directories.
#[derive(Debug, Clone, clap::Args)]
pub struct SessionEnvArgs {
    /// Repository the worktrees are added from. Defaults to the current directory.
    #[arg(long, env = "CONDUCTOR_REPO_ROOT")]
    pub repo_root: Option<PathBuf>,

    /// Directory holding one worktree per group. Defaults to `<state-dir>/worktrees`.
    #[arg(long, env = "CONDUCTOR_WORKTREE_ROOT")]
    pub worktree_root: Option<PathBuf>,

    /// Directory holding per-run logs. Defaults to `~/.local/state/conductor`.
    #[arg(long, env = "CONDUCTOR_STATE_DIR")]
    pub state_dir: Option<PathBuf>,

    /// Binary to execute; overridable so tests need no real Claude.
    #[arg(long, env = "CONDUCTOR_CLAUDE_BIN", default_value = "claude")]
    pub claude_bin: String,

    /// Agent passed through to Claude.
    #[arg(long, env = "CONDUCTOR_AGENT", default_value = "backend")]
    pub agent: String,

    /// Model passed to Claude as `--model`: an alias such as `sonnet`, or a full
    /// model ID. Unset or empty leaves the choice to Claude Code.
    #[arg(long, env = "CONDUCTOR_CLAUDE_MODEL", value_parser = parse_model)]
    pub model: Option<String>,

    /// Agent review sessions run.
    #[arg(long, env = "CONDUCTOR_REVIEW_AGENT", default_value = "reviewer")]
    pub review_agent: String,

    /// Model for review sessions, validated like `CONDUCTOR_CLAUDE_MODEL`.
    #[arg(long, env = "CONDUCTOR_REVIEW_MODEL", default_value = "opus", value_parser = parse_model)]
    pub review_model: String,

    /// How long a new session may take to report `SessionStart`, in seconds.
    #[arg(long, env = "CONDUCTOR_START_TIMEOUT_SECS", default_value_t = 60)]
    pub start_timeout_secs: u64,

    /// `CARGO_TARGET_DIR` shared by every session. Unset gives each worktree
    /// its own `<worktree>/target`.
    ///
    /// Shared saves one full workspace build per worktree, at the cost of
    /// parallel sessions waiting on cargo's build-directory lock.
    #[arg(long, env = "CONDUCTOR_CARGO_TARGET_DIR")]
    pub cargo_target_dir: Option<PathBuf>,

    /// Directory the entrypoint fills with the reviewer's identity: its
    /// GitHub App key and ids, git config, MCP config and Claude settings.
    /// Review sessions run through `review_launcher` with it once it holds a
    /// `ready` file. Until then no review session starts: there is no fallback
    /// to the author's credentials. Unset, reviews stay off.
    #[arg(long, env = "CONDUCTOR_REVIEW_IDENTITY_DIR")]
    pub review_identity_dir: Option<String>,

    /// Wrapper that starts a review session as the reviewer uid, with only the
    /// reviewer's credentials (`conductor/deploy/review-launch.sh`, which
    /// hands over through `conductor-review-switch` to `review-session.sh`).
    #[arg(
        long,
        env = "CONDUCTOR_REVIEW_LAUNCHER",
        default_value = "conductor-review-launch"
    )]
    pub review_launcher: String,

    /// The uid-switch helper that creates and removes review checkouts as the
    /// reviewer uid (`conductor/deploy/review-switch.c`).
    #[arg(
        long,
        env = "CONDUCTOR_REVIEW_SWITCH",
        default_value = "/usr/local/libexec/conductor-review-switch"
    )]
    pub review_switch: PathBuf,

    /// Directory of the review checkouts, owned by the reviewer uid. Defaults
    /// to `checkouts` beside the identity directory; must agree with the path
    /// compiled into the switch.
    #[arg(long, env = "CONDUCTOR_REVIEW_CHECKOUT_ROOT")]
    pub review_checkout_root: Option<PathBuf>,

    /// The reviewer's uid; review files must belong to it.
    #[arg(long, env = "CONDUCTOR_REVIEW_UID", default_value_t = 1001)]
    pub review_uid: u32,

    /// The reviewer app's App ID (or client ID). With the installation id and
    /// the key path, it lets conductor mint the review session's read-only
    /// token and the write token that resolves threads.
    #[arg(long, env = "REVIEW_GITHUB_APP_ID")]
    pub review_app_id: Option<String>,

    /// The reviewer app's installation id.
    #[arg(long, env = "REVIEW_GITHUB_APP_INSTALLATION_ID")]
    pub review_app_installation_id: Option<String>,

    /// The reviewer app's private key, readable by conductor's uid only.
    #[arg(long, env = "CONDUCTOR_REVIEW_APP_KEY_PATH")]
    pub review_app_key_path: Option<PathBuf>,

    /// The GitHub App credential helper that signs for the reviewer app.
    #[arg(
        long,
        env = "GITHUB_APP_CREDENTIAL_HELPER",
        default_value = "/usr/local/bin/github-app-credential-helper"
    )]
    pub review_app_helper: PathBuf,

    /// Pass `--dangerously-skip-permissions` to Claude.
    ///
    /// Governs dispatched runs and `sessions attach` alike. The interactive
    /// path originally omitted it on the reasoning that an attached operator
    /// could answer permission prompts — which does not hold over
    /// `kubectl exec`, where the prompts simply block the session.
    #[arg(long, env = "CONDUCTOR_SKIP_PERMISSIONS", default_value_t = true, action = clap::ArgAction::Set)]
    pub skip_permissions: bool,
}

impl SessionEnvArgs {
    /// Fills in the defaults that depend on other settings.
    pub fn resolve(self) -> SessionEnv {
        let state_dir = self.state_dir.unwrap_or_else(default_state_dir);
        SessionEnv {
            repo_root: self
                .repo_root
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| ".".into())),
            worktree_root: self
                .worktree_root
                .unwrap_or_else(|| state_dir.join("worktrees")),
            state_dir,
            claude_bin: self.claude_bin,
            agent: self.agent,
            model: self.model.filter(|m| !m.is_empty()),
            review_agent: self.review_agent,
            review_model: Some(self.review_model).filter(|m| !m.is_empty()),
            cargo_target_dir: self.cargo_target_dir.filter(|p| !p.as_os_str().is_empty()),
            review_launch: self
                .review_identity_dir
                .filter(|p| !p.is_empty())
                .map(|identity_dir| {
                    let identity_dir = PathBuf::from(identity_dir);
                    let checkout_root = self
                        .review_checkout_root
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| {
                            identity_dir
                                .parent()
                                .unwrap_or(&identity_dir)
                                .join("checkouts")
                        });
                    let app = match (
                        self.review_app_id.filter(|v| !v.is_empty()),
                        self.review_app_installation_id.filter(|v| !v.is_empty()),
                        self.review_app_key_path
                            .filter(|p| !p.as_os_str().is_empty()),
                    ) {
                        (Some(app_id), Some(installation_id), Some(key_path)) => {
                            Some(ReviewerApp {
                                helper: self.review_app_helper,
                                app_id,
                                installation_id,
                                key_path,
                            })
                        }
                        _ => None,
                    };
                    ReviewLaunch {
                        app,
                        launcher: self.review_launcher,
                        identity_dir,
                        switch: self.review_switch,
                        checkout_root,
                        reviewer_uid: self.review_uid,
                    }
                }),
            skip_permissions: self.skip_permissions,
            start_timeout: Duration::from_secs(self.start_timeout_secs),
        }
    }
}

/// Resolved form of [`SessionEnvArgs`].
#[derive(Debug, Clone)]
pub struct SessionEnv {
    /// Repository the worktrees are added from.
    pub repo_root: PathBuf,
    /// Directory holding one worktree per group.
    pub worktree_root: PathBuf,
    /// Directory holding run logs.
    pub state_dir: PathBuf,
    /// Claude binary to execute.
    pub claude_bin: String,
    /// Agent passed through to Claude.
    pub agent: String,
    /// Model passed as `--model`; `None` leaves it to Claude Code.
    pub model: Option<String>,
    /// Agent review sets run.
    pub review_agent: String,
    /// Model of review sets; `None` leaves it to Claude Code.
    pub review_model: Option<String>,
    /// Shared `CARGO_TARGET_DIR`; `None` means one per worktree.
    pub cargo_target_dir: Option<PathBuf>,
    /// How review sessions get the reviewer's own identity. `None`, or an
    /// identity that is not ready, means no review session starts.
    pub review_launch: Option<ReviewLaunch>,
    /// Whether to pass `--dangerously-skip-permissions`.
    pub skip_permissions: bool,
    /// How long a new session may take to report `SessionStart`.
    pub start_timeout: Duration,
}

/// Dispatcher configuration, parsed by `clap` from flags or environment.
///
/// Flattened into `conductor serve`, so every setting is both a documented flag
/// and an environment variable, and a malformed value is reported at startup
/// rather than silently replaced by a default.
#[derive(Debug, Clone, clap::Args)]
pub struct DispatchArgs {
    /// Maximum concurrent runs across all groups.
    #[arg(long, env = "CONDUCTOR_MAX_SESSIONS", default_value_t = 5, value_parser = clap::value_parser!(u16).range(1..))]
    pub max_sessions: u16,

    #[command(flatten)]
    pub env: SessionEnvArgs,

    /// How long a run may take, in minutes.
    #[arg(long, env = "CONDUCTOR_RUN_TIMEOUT_MIN", default_value_t = 120)]
    pub run_timeout_min: u64,

    /// Run timeout in seconds. Takes precedence, so tests need not wait minutes.
    #[arg(long, env = "CONDUCTOR_RUN_TIMEOUT_SECS")]
    pub run_timeout_secs: Option<u64>,

    /// Most tmux sessions (idle ones included) kept alive at once.
    #[arg(long, env = "CONDUCTOR_MAX_LIVE_SESSIONS", default_value_t = 10, value_parser = clap::value_parser!(u16).range(1..))]
    pub max_live_sessions: u16,

    /// How long a pasted prompt may take to report `UserPromptSubmit`, in seconds.
    #[arg(long, env = "CONDUCTOR_DELIVER_TIMEOUT_SECS", default_value_t = 30)]
    pub deliver_timeout_secs: u64,

    /// How long shutdown waits for runs to finish, in seconds.
    #[arg(long, env = "CONDUCTOR_SHUTDOWN_GRACE_SECS", default_value_t = 600)]
    pub shutdown_grace_secs: u64,

    /// How often to re-check every idle group for a completed set, in minutes.
    /// `0` disables the sweep.
    #[arg(long, env = "CONDUCTOR_CLOSE_SWEEP_MINS", default_value_t = 30)]
    pub close_sweep_mins: u64,

    /// How long a per-pull-request set (`gh-*`) must be idle, with its pull
    /// request merged or closed, before the close sweep closes it: `24h`,
    /// `90m`, `3600s`, or plain minutes.
    #[arg(long, env = "CONDUCTOR_PR_SET_CLOSE_GRACE", default_value = "24h", value_parser = crate::review::parse_duration)]
    pub pr_set_close_grace: Duration,

    /// GitHub API base URL. Overridable so tests can point at a mock.
    #[arg(
        long,
        env = "CONDUCTOR_GITHUB_API_URL",
        default_value = "https://api.github.com"
    )]
    pub github_api_url: String,

    /// Token used to look up a pull request's head branch.
    ///
    /// Absent in local development, where the lookup is skipped and comments go
    /// to a per-pull-request group instead.
    #[arg(long, env = "GITHUB_TOKEN")]
    pub github_token: Option<String>,

    #[command(flatten)]
    pub review: ReviewArgs,

    #[command(flatten)]
    pub resume: ResumeArgs,
}

impl DispatchArgs {
    /// Resolves the settings whose defaults depend on other settings.
    pub fn into_config(self) -> DispatchConfig {
        let env = self.env.resolve();
        DispatchConfig {
            max_sessions: usize::from(self.max_sessions),
            repo_root: env.repo_root,
            worktree_root: env.worktree_root,
            state_dir: env.state_dir,
            claude_bin: env.claude_bin,
            agent: env.agent,
            model: env.model,
            cargo_target_dir: env.cargo_target_dir,
            review_launch: env.review_launch,
            skip_permissions: env.skip_permissions,
            // Seconds win when given, so a test can use a timeout far under a minute.
            run_timeout: Duration::from_secs(
                self.run_timeout_secs
                    .unwrap_or_else(|| self.run_timeout_min.saturating_mul(60)),
            ),
            shutdown_grace: Duration::from_secs(self.shutdown_grace_secs),
            max_live_sessions: usize::from(self.max_live_sessions),
            start_timeout: env.start_timeout,
            deliver_timeout: Duration::from_secs(self.deliver_timeout_secs),
            interrupt_grace: DEFAULT_INTERRUPT_GRACE,
            start_backoff: DEFAULT_START_BACKOFF,
            rescan_interval: DEFAULT_RESCAN_INTERVAL,
            close_sweep: (self.close_sweep_mins > 0)
                .then(|| Duration::from_secs(self.close_sweep_mins.saturating_mul(60))),
            pr_set_close_grace: self.pr_set_close_grace,
            review: self.review.into_config(env.review_agent, env.review_model),
            resume: self.resume.settings(),
        }
    }
}

/// Validates a model name against `^[a-z0-9][a-z0-9.-]*(\[1m\])?$`.
///
/// Empty is accepted and means "no `--model` flag". Hand-rolled to avoid a
/// regex dependency for one pattern.
pub fn parse_model(value: &str) -> Result<String, String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let base = value.strip_suffix("[1m]").unwrap_or(value);
    let mut chars = base.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-');
    if valid {
        Ok(value.to_string())
    } else {
        Err(format!(
            "invalid model {value:?}: must match ^[a-z0-9][a-z0-9.-]*(\\[1m\\])?$"
        ))
    }
}

/// The model a set's label description asks for.
///
/// `Ok(None)` means the description defines no model; `Err` carries why a
/// `model:` line was unusable.
pub fn model_from_description(description: &str) -> Result<Option<String>, String> {
    for line in description.lines() {
        let line = line.trim();
        let Some(key) = line.get(..6) else { continue };
        if !key.eq_ignore_ascii_case("model:") {
            continue;
        }
        let value = line[6..].trim();
        if value.is_empty() || value.contains(char::is_whitespace) {
            continue;
        }
        return match parse_model(value) {
            Ok(model) => Ok(Some(model)),
            Err(_) => Err(format!("invalid model {value:?} in the label description")),
        };
    }
    Ok(None)
}

/// Resolves the effective model for a set about to be started or resumed.
///
/// Returns the model and whether it came from the set's `session:` label.
/// Every failure falls back to `global` and is logged; nothing here can block a
/// set. Sets of one and pull-request sets have no label and make no request.
pub async fn resolve_set_model(
    source: Option<&dyn IssueSetSource>,
    key: &GroupKey,
    global: Option<&str>,
) -> (Option<String>, bool) {
    let default = || (global.map(str::to_string), false);
    let GroupKey::Named(name) = key else {
        return default();
    };
    if crate::resolve::is_pr_fallback_name(name) {
        return default();
    }
    let Some(source) = source else {
        return default();
    };
    let descriptions = match source.set_label_descriptions(name).await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(set = %name, error = %e, "cannot read the set's model; using the default");
            return default();
        }
    };
    if descriptions.is_empty() {
        tracing::warn!(set = %name, "session label not found; using the default model");
        return default();
    }
    let mut found: Vec<Option<String>> = Vec::new();
    for description in &descriptions {
        if description.trim().is_empty() {
            tracing::warn!(set = %name, "label description is empty; using the default model");
            return default();
        }
        match model_from_description(description) {
            Ok(model) => found.push(model),
            Err(reason) => {
                tracing::warn!(set = %name, %reason, "using the default model");
                return default();
            }
        }
    }
    if found.iter().any(|m| m != &found[0]) {
        tracing::warn!(set = %name, "labels with this name disagree on the model; using the default");
        return default();
    }
    match found.swap_remove(0) {
        Some(model) => {
            tracing::info!(set = %name, %model, "model taken from the set label");
            (Some(model), true)
        }
        None => {
            tracing::debug!(set = %name, "label description has no model line; using the default");
            default()
        }
    }
}

/// Adds `--model` to a Claude command line when a model is configured.
///
/// Precedence against an agent definition's `model:` frontmatter: see the
/// comment at the call site in `Dispatcher::execute`.
pub fn push_model_arg(command: &mut Command, model: Option<&str>) {
    if let Some(model) = model {
        command.arg("--model").arg(model);
    }
}

/// Where logs and worktrees live when nothing says otherwise.
fn default_state_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
        .join(".local/state/conductor")
}

/// Resolved dispatcher configuration.
#[derive(Debug, Clone)]
pub struct DispatchConfig {
    /// Maximum concurrent runs across all groups.
    pub max_sessions: usize,
    /// Repository the worktrees are added from.
    pub repo_root: PathBuf,
    /// Directory holding one worktree per group.
    pub worktree_root: PathBuf,
    /// Directory holding per-run logs.
    pub state_dir: PathBuf,
    /// Binary to execute.
    pub claude_bin: String,
    /// Agent passed through to Claude.
    pub agent: String,
    /// Model passed as `--model`; `None` leaves it to Claude Code.
    pub model: Option<String>,
    /// Shared `CARGO_TARGET_DIR`; `None` means one per worktree.
    pub cargo_target_dir: Option<PathBuf>,
    /// How review sessions get the reviewer's own identity. `None`, or an
    /// identity that is not ready, means no review session starts.
    pub review_launch: Option<ReviewLaunch>,
    /// Whether to pass `--dangerously-skip-permissions`.
    pub skip_permissions: bool,
    /// How long a run may take before it is stopped.
    pub run_timeout: Duration,
    /// How long shutdown waits for runs to finish.
    pub shutdown_grace: Duration,
    /// Most tmux sessions kept alive at once, idle ones included.
    pub max_live_sessions: usize,
    /// How long a new session may take to report `SessionStart`.
    pub start_timeout: Duration,
    /// How long a pasted prompt may take to report `UserPromptSubmit`.
    pub deliver_timeout: Duration,
    /// How long after an interrupt to wait for `Stop` before killing the session.
    ///
    /// Not a flag: it exists so tests need not wait the production thirty seconds.
    pub interrupt_grace: Duration,
    /// How long a set is left alone after its session failed to start.
    ///
    /// Likewise test-only.
    pub start_backoff: Duration,
    /// How often to re-scan when nothing wakes the scheduler.
    ///
    /// Not exposed as a flag: it exists so tests need not wait the production
    /// five seconds to observe a change made from outside the process.
    pub rescan_interval: Duration,
    /// How often every idle group is checked for a completed set; `None`
    /// disables the sweep.
    pub close_sweep: Option<Duration>,
    /// How long a per-pull-request set must be idle, with its pull request
    /// merged or closed, before the sweep closes it.
    pub pr_set_close_grace: Duration,
    /// Automatic review settings.
    pub review: ReviewConfig,
    /// How lost turns are resumed (NEX-323).
    pub resume: ResumeSettings,
}

/// Stub resolver giving every pull request its own group.
///
/// Kept for tests and local use: it needs no GitHub token and makes no network
/// call. The real resolver lives in [`crate::resolve::BranchResolver`].
pub struct PerPullRequestResolver;

#[async_trait::async_trait]
impl GroupResolver for PerPullRequestResolver {
    async fn resolve(&self, event: &InboundEvent) -> Result<Option<GroupKey>, sqlx::Error> {
        Ok(Some(match event {
            InboundEvent::GithubPrComment { comment, .. } => {
                fallback_key(&comment.repo, comment.pr_number)
            }
            // Linear events already carry their own key.
            other => crate::registry::group_key_for(other),
        }))
    }
}

/// Accepts events from the HTTP layer and hands them to the dispatcher.
///
/// Sending on a channel rather than doing the work inline keeps the webhook
/// response off the critical path.
pub struct DispatchSink {
    tx: mpsc::UnboundedSender<InboundEvent>,
}

impl EventSink for DispatchSink {
    fn submit(&self, event: InboundEvent) {
        if self.tx.send(event).is_err() {
            tracing::error!("dispatcher is gone; dropping event");
        }
    }
}

/// Owns the scheduler, the worktrees and the running children.
pub struct Dispatcher {
    registry: Registry,
    config: DispatchConfig,
    resolver: Arc<dyn GroupResolver>,
    runtime: Arc<dyn SessionRuntime>,
    wake: Arc<Notify>,
    /// Signalled by the hook handler; waiters re-read the registry on wake.
    events: Arc<Notify>,
    /// Sets whose session failed to start, and when they may be tried again.
    backoff: StdMutex<HashMap<String, Instant>>,
    /// Sets with a turn-timeout in progress, so it is handled once.
    timing_out: StdMutex<HashSet<String>>,
    shutting_down: Arc<AtomicBool>,
    /// Lists a set's issues for the completeness check. `None` disables
    /// automatic closing.
    issue_source: Option<Arc<dyn IssueSetSource>>,
    /// Set while a completeness pass runs, so passes never overlap.
    closing: AtomicBool,
    /// Serialises setup against the shared git repository.
    ///
    /// `git fetch` and `git worktree add` both write `.git/config` and take
    /// repository-wide locks, so running them concurrently against one checkout
    /// fails rather than queueing: measured at 17 failures in 40 attempts with
    /// five at a time, reporting `could not lock config file .git/config`. With
    /// the default cap of five groups that is the normal case, not an edge one.
    /// Only setup is serialised — the runs themselves stay parallel.
    repo_lock: Mutex<()>,
    /// Automatic reviews; `None` when they are off or cannot work.
    reviews: Option<Arc<Reviews>>,
    /// Reads an issue before a lost turn is resumed and posts the recovery
    /// comments. Unset without `LINEAR_API_KEY`: resumes go ahead unchecked.
    recovery_linear: std::sync::OnceLock<Arc<dyn ReviewLinear>>,
    /// Queued resumes being checked against Linear, or waiting to be checked
    /// again after an error, by event id: not checked before the instant.
    resume_checks: StdMutex<HashMap<i64, (Instant, u32)>>,
    /// Set while the recovery comments are being posted.
    posting_notices: AtomicBool,
    /// Pull request states for closing per-pull-request sets; unset (no GitHub
    /// client) leaves them to a manual close.
    pr_states: OnceLock<Arc<dyn PullRequestState>>,
}

#[async_trait::async_trait]
impl EventAcceptor for Dispatcher {
    async fn accept(&self, event: InboundEvent) -> Accepted {
        if event.is_for_reviews() {
            return self.accept_review(event).await;
        }
        match &event {
            InboundEvent::LinearIssueClosed { .. } => self.request_close(&event).await,
            InboundEvent::LinearIssueTodo { .. } | InboundEvent::GithubPrComment { .. } => {
                self.queue_event(event).await
            }
            _ => {
                tracing::warn!(
                    event = event_name(&event),
                    "an event only conductor queues arrived from outside; ignored"
                );
                Accepted::Done
            }
        }
    }
}

impl Dispatcher {
    /// Builds a dispatcher and the sink feeding it.
    pub fn new(
        registry: Registry,
        config: DispatchConfig,
        resolver: Arc<dyn GroupResolver>,
        shutting_down: Arc<AtomicBool>,
        issue_source: Option<Arc<dyn IssueSetSource>>,
        runtime: Arc<dyn SessionRuntime>,
    ) -> (
        Arc<Self>,
        DispatchSink,
        mpsc::UnboundedReceiver<InboundEvent>,
    ) {
        Self::new_with_reviews(
            registry,
            config,
            resolver,
            shutting_down,
            issue_source,
            runtime,
            None,
        )
    }

    /// As [`Dispatcher::new`], with automatic reviews when `reviews` is given.
    pub fn new_with_reviews(
        registry: Registry,
        config: DispatchConfig,
        resolver: Arc<dyn GroupResolver>,
        shutting_down: Arc<AtomicBool>,
        issue_source: Option<Arc<dyn IssueSetSource>>,
        runtime: Arc<dyn SessionRuntime>,
        reviews: Option<ReviewDeps>,
    ) -> (
        Arc<Self>,
        DispatchSink,
        mpsc::UnboundedReceiver<InboundEvent>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let wake = Arc::new(Notify::new());
        let reviews = reviews.map(|deps| {
            Arc::new(Reviews::new(
                deps,
                registry.clone(),
                Arc::clone(&runtime),
                config.repo_root.clone(),
                config.worktree_root.clone(),
                Arc::clone(&wake),
                Arc::clone(&shutting_down),
            ))
        });
        let dispatcher = Arc::new(Dispatcher {
            registry,
            config,
            resolver,
            runtime,
            wake,
            events: Arc::new(Notify::new()),
            backoff: StdMutex::new(HashMap::new()),
            timing_out: StdMutex::new(HashSet::new()),
            repo_lock: Mutex::new(()),
            shutting_down,
            issue_source,
            closing: AtomicBool::new(false),
            reviews,
            recovery_linear: std::sync::OnceLock::new(),
            resume_checks: StdMutex::new(HashMap::new()),
            posting_notices: AtomicBool::new(false),
            pr_states: OnceLock::new(),
        });
        (dispatcher, DispatchSink { tx }, rx)
    }

    /// Lets the close sweep close per-pull-request sets whose pull request
    /// `states` reports merged or closed. Only the first call counts.
    pub fn set_pr_states(&self, states: Arc<dyn PullRequestState>) {
        let _ = self.pr_states.set(states);
    }

    /// State for the hook listener, sharing this dispatcher's wake-ups.
    pub fn hook_state(&self) -> HookState {
        HookState {
            registry: self.registry.clone(),
            runtime: Arc::clone(&self.runtime),
            wake: Arc::clone(&self.wake),
            events: Arc::clone(&self.events),
        }
    }

    /// Sets the Linear client lost-turn recovery reads issues and comments
    /// with. Only the first call counts.
    pub fn set_recovery_linear(&self, linear: Arc<dyn ReviewLinear>) {
        let _ = self.recovery_linear.set(linear);
    }

    /// Reconciles tmux-model groups with the tmux server. `cause` is what a
    /// turn found lost is resumed for: [`LostCause::PodRestart`] at startup,
    /// [`LostCause::SessionVanished`] on every scheduler pass.
    pub async fn reconcile_tmux(&self, cause: LostCause) {
        match self
            .registry
            .reconcile_tmux(self.runtime.as_ref(), cause)
            .await
        {
            Ok((0, 0)) => {}
            Ok((reset, killed)) => {
                tracing::warn!(reset, killed, "tmux reconciliation changed state")
            }
            Err(e) => tracing::error!(error = %e, "tmux reconciliation failed"),
        }
    }

    /// Handles an event from the HTTP routes. Review events run on their own
    /// task, so Linear and GitHub calls never hold up the rest.
    async fn ingest(self: &Arc<Self>, event: InboundEvent) {
        let me = Arc::clone(self);
        let for_reviews = event.is_for_reviews();
        let handled = async move {
            let outcome = me.accept(event).await;
            if outcome != Accepted::Done {
                tracing::error!(?outcome, "event dropped; its sender was already answered");
            }
        };
        if for_reviews {
            tokio::spawn(handled);
        } else {
            handled.await;
        }
    }

    /// Hands an event to the review orchestration and waits for it to finish.
    async fn accept_review(&self, event: InboundEvent) -> Accepted {
        let Some(reviews) = &self.reviews else {
            match &event {
                InboundEvent::ReviewCommand { command, .. } => tracing::info!(
                    repo = %command.repo,
                    pr = command.pr_number,
                    "reviews are disabled; /review and the review label ignored"
                ),
                InboundEvent::DependencyReviewLabelled { label, .. } => {
                    crate::review::dependency::record_drop(
                        label,
                        crate::review::dependency::DropReason::Disabled,
                    )
                }
                _ => {}
            }
            return Accepted::Done;
        };
        reviews.handle(event).await
    }

    /// Persists an event and wakes the scheduler.
    ///
    /// Resolution happens before the lock is taken, so a slow lookup never
    /// holds up other writers.
    async fn queue_event(&self, event: InboundEvent) -> Accepted {
        // Routing may need a network call, so it happens before any lock.
        let key = match self.resolver.resolve(&event).await {
            Ok(Some(key)) => key,
            Ok(None) => {
                tracing::info!("routing declined this event; nothing queued");
                return Accepted::Done;
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot read which set owns the event");
                return Accepted::Retry;
            }
        };

        // Also resolved up front: a group created for someone else's pull
        // request must start on that pull request's branch, and finding that out
        // can cost a request. Served from the resolver's cache in practice.
        let base_ref = match &event {
            InboundEvent::GithubPrComment { comment, .. }
                if key == fallback_key(&comment.repo, comment.pr_number) =>
            {
                self.resolver.worktree_ref(&event).await
            }
            _ => None,
        };

        let delivery = delivery_id(&event).map(str::to_string);

        let mut txn = match self.registry.begin().await {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(error = %e, "cannot reach the registry; event not queued");
                return Accepted::Retry;
            }
        };

        let result = async {
            if !txn.mark_delivery_seen(delivery.as_deref()).await? {
                tracing::info!(delivery_id = ?delivery, "duplicate delivery ignored");
                return Ok(false);
            }
            // Creates the group if absent.
            txn.session_for_dispatch(&key).await?;
            if let Some(base) = &base_ref {
                txn.set_worktree_ref_if_absent(&key, base).await?;
            }
            if let InboundEvent::GithubPrComment { comment, .. } = &event {
                if key == fallback_key(&comment.repo, comment.pr_number) {
                    txn.set_pr_ref_if_absent(&key, &comment.repo, comment.pr_number)
                        .await?;
                }
            }
            txn.enqueue(&key, &event).await?;
            Ok::<_, sqlx::Error>(true)
        }
        .await;

        match result {
            Ok(queued) => {
                if let Err(e) = txn.commit().await {
                    tracing::error!(error = %e, "failed to persist event");
                    return Accepted::Retry;
                }
                if queued {
                    tracing::info!(group = %key.slug(), "event queued");
                    self.wake.notify_one();
                }
                Accepted::Done
            }
            Err(e) => {
                tracing::error!(error = %e, "failed to queue event");
                Accepted::after_write_error(&e)
            }
        }
    }

    /// Flags the closed issue's group for a completeness check.
    ///
    /// Never queued as work and never starts `claude`. A set that never ran has
    /// no group, so there is nothing to do.
    async fn request_close(&self, event: &InboundEvent) -> Accepted {
        if self.issue_source.is_none() {
            return Accepted::Done;
        }
        let key = crate::registry::group_key_for(event);
        let delivery = delivery_id(event).map(str::to_string);

        let mut txn = match self.registry.begin().await {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(error = %e, "cannot reach the registry; close not requested");
                return Accepted::Retry;
            }
        };
        let result = async {
            if !txn.mark_delivery_seen(delivery.as_deref()).await? {
                tracing::info!(delivery_id = ?delivery, "duplicate delivery ignored");
                return Ok(false);
            }
            txn.request_close(&key).await
        }
        .await;
        match result {
            Ok(requested) => {
                if let Err(e) = txn.commit().await {
                    tracing::error!(error = %e, "failed to persist close request");
                    return Accepted::Retry;
                }
                if requested {
                    tracing::info!(group = %key.slug(), "close requested; set will be checked");
                    self.wake.notify_one();
                }
                Accepted::Done
            }
            Err(e) => {
                tracing::error!(error = %e, "failed to record close request");
                Accepted::after_write_error(&e)
            }
        }
    }

    /// Receives submitted events until the sink is dropped.
    pub async fn run_ingest(self: Arc<Self>, mut rx: mpsc::UnboundedReceiver<InboundEvent>) {
        while let Some(event) = rx.recv().await {
            self.ingest(event).await;
        }
    }

    /// The scheduler: starts runnable groups, then waits to be woken or rescans.
    pub async fn run_scheduler(self: Arc<Self>) {
        // Anything left Running by a previous process is already reset by the
        // registry's stale-PID recovery; schedule whatever it freed up.
        match self.registry.reconcile_stale_processes().await {
            Ok(n) if n > 0 => tracing::warn!(groups = n, "reset runs lost with a previous process"),
            Ok(_) => {}
            Err(e) => tracing::error!(error = %e, "stale process recovery failed"),
        }

        if self.issue_source.is_none() {
            tracing::info!(
                "LINEAR_API_KEY not set; automatic closing of finished sets is disabled"
            );
        }
        if self.recovery_linear.get().is_none() && self.config.resume.max > 0 {
            tracing::warn!(
                "LINEAR_API_KEY not set; lost turns are resumed without checking the issue in Linear, \
                 and no recovery comments are posted"
            );
        }
        if self.pr_states.get().is_none() {
            tracing::info!(
                "no GitHub client; per-pull-request sets (gh-*) are only closed by hand"
            );
        }
        if let Some(reviews) = &self.reviews {
            tokio::spawn(Arc::clone(reviews).run_ci_poll());
        }
        // `None` makes the first pass sweep, catching sets finished while down.
        let mut last_sweep: Option<Instant> = None;

        loop {
            if self.shutting_down.load(Ordering::SeqCst) {
                tracing::info!("scheduler stopping; no new runs will start");
                return;
            }

            self.reconcile_tmux(LostCause::SessionVanished).await;
            self.spawn_notice_pass();

            if let Err(e) = self.start_runnable().await {
                tracing::error!(error = %e, "scheduling pass failed");
            }

            let sweep = self
                .config
                .close_sweep
                .is_some_and(|every| last_sweep.is_none_or(|t| t.elapsed() >= every));
            if sweep {
                last_sweep = Some(Instant::now());
            }
            self.spawn_close_pass(sweep);
            if let Some(reviews) = &self.reviews {
                reviews.spawn_pass();
            }

            tokio::select! {
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(self.config.rescan_interval) => {}
            }
        }
    }

    /// Runs a completeness pass in the background, unless one is still going.
    ///
    /// Detached because each check calls Linear, which must not hold up
    /// scheduling.
    fn spawn_close_pass(self: &Arc<Self>, sweep: bool) {
        let pr_sets = sweep && self.pr_states.get().is_some();
        if (self.issue_source.is_none() && !pr_sets)
            || self
                .closing
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return;
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            me.close_pass(sweep).await;
            me.closing.store(false, Ordering::SeqCst);
        });
    }

    /// Checks groups for a completed set, one at a time.
    ///
    /// `sweep` widens the scope from groups a webhook flagged to every
    /// eligible group. One group failing never stops the others.
    ///
    /// A sweep also checks the per-pull-request sets ([`Self::pr_close_pass`]).
    pub async fn close_pass(&self, sweep: bool) {
        if self.issue_source.is_some() {
            match self.registry.close_candidates(!sweep).await {
                Ok(keys) => {
                    for key in keys {
                        if self.shutting_down.load(Ordering::SeqCst) {
                            return;
                        }
                        if let Err(e) = self.check_and_close(&key).await {
                            tracing::error!(group = %key.slug(), error = %e, "close check failed");
                        }
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "cannot list groups to check for closing")
                }
            }
        }
        if sweep {
            self.pr_close_pass().await;
        }
    }

    /// Closes per-pull-request sets (`gh-*`) whose pull request is merged or
    /// closed and that have been idle for `pr_set_close_grace`, one GitHub
    /// request per candidate. Nothing happens without a GitHub client.
    pub async fn pr_close_pass(&self) {
        let Some(states) = self.pr_states.get() else {
            return;
        };
        let grace = chrono::Duration::from_std(self.config.pr_set_close_grace)
            .unwrap_or(chrono::Duration::MAX);
        let candidates = match self.registry.pr_set_close_candidates(grace).await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "cannot list pull request sets to check for closing");
                return;
            }
        };
        for candidate in candidates {
            if self.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            if let Err(e) = self.check_and_close_pr(states.as_ref(), &candidate).await {
                tracing::error!(group = %candidate.key.slug(), error = %e, "pull request set close check failed");
            }
        }
    }

    /// Closes one per-pull-request set if GitHub says its pull request is
    /// merged or closed. A GitHub error, an unknown pull request or an attached
    /// client leaves it for the next sweep.
    async fn check_and_close_pr(
        &self,
        states: &dyn PullRequestState,
        candidate: &PrSetCandidate,
    ) -> Result<(), sqlx::Error> {
        let key = &candidate.key;
        let slug = key.slug();
        if !self.runtime.clients(&slug).await.is_empty() {
            tracing::debug!(group = %slug, "pull request set has tmux clients attached; will retry");
            return Ok(());
        }
        let Some((repo, number)) = candidate.pull_request(self.config.review.repo.as_deref())
        else {
            tracing::debug!(group = %slug, "pull request of this set is unknown; left for a manual close");
            return Ok(());
        };
        match states.is_open(&repo, number).await {
            Ok(true) => {
                tracing::debug!(group = %slug, %repo, pr = number, "pull request still open");
                return Ok(());
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(group = %slug, %repo, pr = number, error = %e, "cannot read the pull request from GitHub; not closing");
                metrics::counter!("conductor_set_closes_total", "kind" => "pr", "outcome" => "skipped_github_error")
                    .increment(1);
                return Ok(());
            }
        }
        tracing::info!(group = %slug, %repo, pr = number, "pull request merged or closed; closing its set");
        self.close_finished(key, "pr").await
    }

    /// Closes the group if Linear says every issue in its set is complete.
    ///
    /// Linear is queried first and without any lock; local state is re-verified
    /// under the lock by [`close_group`]. Any uncertainty means not closing, and
    /// the request is withdrawn so the next sweep, not the next 5s scan, retries.
    async fn check_and_close(&self, key: &GroupKey) -> Result<(), sqlx::Error> {
        let Some(source) = &self.issue_source else {
            return Ok(());
        };
        let slug = key.slug();

        // Somebody watching the session is a reason to wait, not to ask Linear.
        // The request stays set, so the next scan looks again.
        if !self.runtime.clients(&slug).await.is_empty() {
            tracing::debug!(group = %slug, "set complete but tmux clients are attached; will retry");
            return Ok(());
        }

        let issues = match source.issues_in_set(key).await {
            Ok(issues) => issues,
            Err(LinearApiError::NotASet) => {
                return self.registry.clear_close_request(key).await;
            }
            Err(e) => {
                tracing::warn!(group = %slug, error = %e, "cannot read the set from Linear; not closing");
                metrics::counter!("conductor_set_closes_total", "kind" => "linear", "outcome" => "skipped_linear_error").increment(1);
                return self.registry.clear_close_request(key).await;
            }
        };

        if issues.is_empty() {
            tracing::warn!(
                group = %slug,
                "Linear returned no issues for this set (label renamed or deleted?); not closing"
            );
            return self.registry.clear_close_request(key).await;
        }
        if let Some(open) = issues
            .iter()
            .find(|i| !matches!(i.state_type.as_str(), "completed" | "canceled"))
        {
            tracing::debug!(group = %slug, open = %open.identifier, "set still has open issues");
            return self.registry.clear_close_request(key).await;
        }

        self.close_finished(key, "linear").await
    }

    /// Closes a finished set through [`close_group`] (automatic, never
    /// forced) and records the outcome; `kind` is `linear` or `pr`.
    async fn close_finished(&self, key: &GroupKey, kind: &'static str) -> Result<(), sqlx::Error> {
        let slug = key.slug();
        match close_group(
            &self.registry,
            &self.config.repo_root,
            key,
            CloseMode::Auto,
            Some(self.runtime.as_ref()),
            self.config.review_launch.as_ref(),
        )
        .await?
        {
            CloseOutcome::Closed { .. } => {
                metrics::counter!("conductor_set_closes_total", "kind" => kind, "outcome" => "closed").increment(1);
            }
            CloseOutcome::Gone => {}
            CloseOutcome::Busy => {
                tracing::info!(group = %slug, reason = "busy", "set complete but group is busy; will retry when idle");
            }
            CloseOutcome::HasPending => {
                tracing::info!(group = %slug, reason = "pending events", "set complete but work is queued; not closing");
            }
            CloseOutcome::WorktreeDirty(reason) => {
                tracing::warn!(group = %slug, reason = %reason, "worktree could not be removed; not closing");
                metrics::counter!("conductor_set_closes_total", "kind" => kind, "outcome" => "blocked_dirty")
                    .increment(1);
                self.registry.block_close(key, &reason).await?;
            }
        }
        Ok(())
    }

    // ── scheduling ───────────────────────────────────────────────────────────
    //
    // Everything here is driven by the registry. A scheduling pass looks at the
    // stored states and, for each set with queued work, advances it one step
    // under the row lock (`NoSession → Starting`, `Ready → Delivering`), then
    // hands the slow part — tmux calls and waiting for hooks — to a task. No
    // lock is held across a tmux call or a wait.
    //
    // Concurrency is counted from the registry too: a set is "active" while it
    // is `Starting`, `Delivering` or `Busy`. That is the permit — held from
    // delivery (or a human turn starting) until `Stop`, never by an idle `Ready`
    // session — and, being derived from stored state, it survives restarts and
    // needs no bookkeeping to release.

    /// Advances every set that has work, up to the concurrency limits.
    async fn start_runnable(self: &Arc<Self>) -> Result<(), sqlx::Error> {
        let groups = self.registry.snapshot().await?;
        // Gauges are recomputed from the snapshot on every pass, never
        // incremented, so they cannot drift. Every state is set so an empty one reads 0.
        for (label, matches_state) in [
            (
                "no_session",
                (|s: &GroupState| matches!(s, GroupState::NoSession)) as fn(&GroupState) -> bool,
            ),
            ("starting", |s| matches!(s, GroupState::Starting { .. })),
            ("ready", |s| matches!(s, GroupState::Ready { .. })),
            ("delivering", |s| matches!(s, GroupState::Delivering { .. })),
            ("busy", |s| matches!(s, GroupState::Busy { .. })),
            ("attached", |s| matches!(s, GroupState::Attached { .. })),
            ("idle", |s| matches!(s, GroupState::Idle)),
            ("running", |s| matches!(s, GroupState::Running { .. })),
        ] {
            let n = groups.iter().filter(|g| matches_state(&g.state)).count();
            metrics::gauge!("conductor_sets", "state" => label).set(n as f64);
        }
        metrics::gauge!("conductor_queued_events")
            .set(groups.iter().map(|g| g.pending.len()).sum::<usize>() as f64);

        let is_active = |s: &GroupState| {
            matches!(
                s,
                GroupState::Starting { .. }
                    | GroupState::Delivering { .. }
                    | GroupState::Busy { .. }
                    | GroupState::Running { .. }
            )
        };
        let mut active = groups
            .iter()
            .filter(|g| !g.key.is_review() && is_active(&g.state))
            .count();
        let mut active_reviews = groups
            .iter()
            .filter(|g| g.key.is_review() && is_active(&g.state))
            .count();
        let mut live = groups
            .iter()
            .filter(|g| !g.key.is_review() && g.state.is_tmux() && g.state != GroupState::NoSession)
            .count();

        for (limit, max, used) in [
            ("sessions", self.config.max_sessions, active),
            ("live", self.config.max_live_sessions, live),
        ] {
            metrics::gauge!("conductor_session_slots", "limit" => limit, "kind" => "max")
                .set(max as f64);
            metrics::gauge!("conductor_session_slots", "limit" => limit, "kind" => "used")
                .set(used as f64);
        }
        metrics::gauge!("conductor_review_sessions", "kind" => "max")
            .set(self.config.review.max_sessions as f64);
        metrics::gauge!("conductor_review_sessions", "kind" => "used").set(active_reviews as f64);

        self.check_timeouts(&groups);

        let mut work: Vec<&Group> = groups.iter().filter(|g| !g.pending.is_empty()).collect();
        work.sort_by_key(|g| g.pending.front().map(|p| p.received_at));

        for g in work {
            if self.shutting_down.load(Ordering::SeqCst) {
                return Ok(());
            }
            let key = &g.key;
            let review = key.is_review();
            if !self.resume_may_go(g) {
                continue;
            }
            let full = if review {
                active_reviews >= self.config.review.max_sessions
            } else {
                active >= self.config.max_sessions
            };
            if full {
                continue;
            }
            match &g.state {
                GroupState::Idle | GroupState::NoSession => {
                    if self.backed_off(&key.slug()) {
                        continue;
                    }
                    if !review && live >= self.config.max_live_sessions {
                        if !self.evict_one(&groups).await {
                            continue;
                        }
                        live -= 1;
                    }
                    let mut txn = self.registry.begin().await?;
                    let started = txn.begin_start(key).await?;
                    txn.commit().await?;
                    if started {
                        if review {
                            active_reviews += 1;
                        } else {
                            active += 1;
                            live += 1;
                        }
                        let me = Arc::clone(self);
                        let key = key.clone();
                        tokio::spawn(async move { me.start_session_task(key).await });
                    }
                }
                GroupState::Ready { .. } if g.delivery_blocked.is_none() => {
                    let mut txn = self.registry.begin().await?;
                    let claimed = txn.begin_delivery(key).await?;
                    txn.commit().await?;
                    if let Some(queued) = claimed {
                        if review {
                            active_reviews += 1;
                        } else {
                            active += 1;
                        }
                        let me = Arc::clone(self);
                        let key = key.clone();
                        tokio::spawn(async move { me.deliver_task(key, queued).await });
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn backed_off(&self, slug: &str) -> bool {
        let mut map = self.backoff.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(slug) {
            Some(until) if Instant::now() < *until => true,
            Some(_) => {
                map.remove(slug);
                false
            }
            None => false,
        }
    }

    /// Whether a set may be started or delivered to, as far as a resume at the
    /// head of its queue goes: not before its delay has passed, and only once
    /// Linear said the issue may still be resumed. Starts that check in the
    /// background when it is due; other sets are never held up by it.
    fn resume_may_go(self: &Arc<Self>, g: &Group) -> bool {
        let Some(head) = g.pending.front() else {
            return true;
        };
        let InboundEvent::ResumeLost {
            not_before,
            checked,
            issue,
            ..
        } = &head.event
        else {
            return true;
        };
        if *checked {
            return true;
        }
        if chrono::Utc::now() < *not_before {
            return false;
        }
        {
            let mut checks = self.resume_checks.lock().unwrap_or_else(|e| e.into_inner());
            let failures = match checks.get(&head.id) {
                Some((until, _)) if Instant::now() < *until => return false,
                Some((_, failures)) => *failures,
                None => 0,
            };
            checks.insert(
                head.id,
                (Instant::now() + Duration::from_secs(3600), failures),
            );
        }
        let me = Arc::clone(self);
        let (key, id, issue) = (g.key.clone(), head.id, issue.clone());
        tokio::spawn(async move {
            let checked = verify_resume(
                &me.registry,
                me.recovery_linear.get().map(|l| l.as_ref()),
                &key,
                id,
                issue.as_deref(),
            )
            .await;
            let mut checks = me.resume_checks.lock().unwrap_or_else(|e| e.into_inner());
            match checked {
                Ok(ResumeCheck::Retry(_)) => {
                    let failures = checks.get(&id).map_or(0, |(_, f)| *f).saturating_add(1);
                    checks.insert(
                        id,
                        (Instant::now() + resume_check_backoff(failures), failures),
                    );
                }
                Ok(_) => {
                    checks.remove(&id);
                }
                Err(e) => {
                    tracing::error!(group = %key.slug(), error = %e, "cannot record the resume check");
                    let failures = checks.get(&id).map_or(0, |(_, f)| *f).saturating_add(1);
                    checks.insert(
                        id,
                        (Instant::now() + resume_check_backoff(failures), failures),
                    );
                }
            }
            drop(checks);
            me.wake.notify_one();
        });
        false
    }

    /// Posts the queued recovery comments in the background, unless a pass is
    /// still going.
    fn spawn_notice_pass(self: &Arc<Self>) {
        if self
            .posting_notices
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let posted =
                post_notices(&me.registry, me.recovery_linear.get().map(|l| l.as_ref())).await;
            match posted {
                Ok(true) => me.posting_notices.store(false, Ordering::SeqCst),
                Ok(false) => {
                    tokio::time::sleep(RESUME_CHECK_RETRY).await;
                    me.posting_notices.store(false, Ordering::SeqCst);
                }
                Err(e) => {
                    tracing::error!(error = %e, "cannot read the recovery comments to post");
                    tokio::time::sleep(RESUME_CHECK_RETRY).await;
                    me.posting_notices.store(false, Ordering::SeqCst);
                }
            }
        });
    }

    /// Frees one live-session slot by ending the least-recently-active `Ready`
    /// session that nobody is attached to. Never touches `Busy`, `Delivering` or
    /// attached sessions, and skips sets with queued work. Returns whether a
    /// slot was freed.
    async fn evict_one(&self, groups: &[Group]) -> bool {
        let mut candidates: Vec<&Group> = groups
            .iter()
            .filter(|g| {
                !g.key.is_review()
                    && matches!(g.state, GroupState::Ready { .. })
                    && g.pending.is_empty()
            })
            .collect();
        candidates.sort_by_key(|g| g.last_active);

        for g in candidates {
            let slug = g.key.slug();
            if !self.runtime.clients(&slug).await.is_empty() {
                continue;
            }
            let ended = async {
                let mut txn = self.registry.begin().await?;
                // Pinned to the state we looked at: if a turn started meanwhile
                // the session is no longer an eviction candidate.
                let ended = txn
                    .end_session(
                        &g.key,
                        RunResult::Lost,
                        Some(&g.state),
                        chrono::Duration::zero(),
                    )
                    .await?;
                txn.commit().await?;
                Ok::<_, sqlx::Error>(ended)
            }
            .await;
            match ended {
                Ok(true) => {
                    tracing::info!(group = %slug, "evicting idle session to stay under the live-session limit");
                    if let Err(e) = self.runtime.kill(&slug).await {
                        tracing::error!(group = %slug, error = %e, "cannot kill evicted session");
                    }
                    return true;
                }
                Ok(false) => {}
                Err(e) => tracing::error!(group = %slug, error = %e, "eviction failed"),
            }
        }
        false
    }

    /// Waits until `done` accepts the group's stored state, or `timeout` passes.
    async fn wait_for_state(
        &self,
        slug: &str,
        timeout: Duration,
        done: impl FnMut(&GroupState) -> bool,
    ) -> Option<GroupState> {
        wait_for_group_state(&self.registry, slug, timeout, Some(&self.events), done).await
    }

    /// Starts a set's tmux session and waits for it to report in.
    async fn start_session_task(self: Arc<Self>, key: GroupKey) {
        let slug = key.slug();
        match self.start_session(&key).await {
            Ok(()) => tracing::info!(group = %slug, "session ready"),
            Err(reason) => {
                tracing::error!(group = %slug, %reason, "session failed to start; backing off");
                if let Err(e) = self.runtime.kill(&slug).await {
                    tracing::error!(group = %slug, error = %e, "cannot kill failed session");
                }
                let recorded = async {
                    let mut txn = self.registry.begin().await?;
                    let changed = txn.fail_start(&key).await?;
                    let fresh = !key.is_review() && txn.fall_back_to_fresh_session(&key).await?;
                    txn.commit().await?;
                    Ok::<_, sqlx::Error>((changed, fresh))
                }
                .await;
                match recorded {
                    Err(e) => {
                        tracing::error!(group = %slug, error = %e, "cannot record the failed start")
                    }
                    Ok((_, true)) => {
                        tracing::warn!(
                            group = %slug,
                            "resuming the lost turn's session failed; starting a fresh session once with the same resume prompt"
                        );
                        self.wake.notify_one();
                        return;
                    }
                    Ok(_) => {}
                }
                // The event stays queued; the set is left alone for a while
                // rather than retried in a loop.
                self.backoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(slug, Instant::now() + self.config.start_backoff);
            }
        }
        self.wake.notify_one();
    }

    async fn start_session(&self, key: &GroupKey) -> Result<(), String> {
        let mut spec = self.config.start_spec();
        if !key.is_review() {
            let (model, from_set) = resolve_set_model(
                self.issue_source.as_deref(),
                key,
                self.config.model.as_deref(),
            )
            .await;
            spec.model = model;
            spec.model_from_set = from_set;
        }
        launch_session(
            &self.registry,
            self.runtime.as_ref(),
            &spec,
            key,
            Some(&self.repo_lock),
            Some(&self.events),
        )
        .await
    }

    /// Pastes one queued event into a `Ready` session and waits for the turn to
    /// begin.
    async fn deliver_task(self: Arc<Self>, key: GroupKey, queued: QueuedEvent) {
        let slug = key.slug();
        let id = queued.id;
        tracing::info!(group = %slug, issue = ?issue_identifier(&queued.event), "delivering");

        let branch = match &queued.event {
            InboundEvent::ResumeLost { .. } => {
                current_branch(&self.config.worktree_root, &slug).await
            }
            _ => None,
        };
        let pasted_at = Instant::now();
        let pasted = self
            .runtime
            .deliver(&slug, &prompt_for(&queued.event, branch.as_deref()))
            .await;
        let failure = match pasted {
            Err(e) => Some(format!("paste failed: {e}")),
            Ok(()) => {
                // Wait in slices, re-sending Enter between them.
                //
                // Claude Code's TUI does not reliably act on an Enter that
                // arrives in the same instant as the bracketed paste it
                // follows, so the first one is often lost and the task sits
                // unsent in the composer. Measured in the pod: a paste that had
                // been stuck for 56s submitted immediately on a second Enter,
                // and the UserPromptSubmit and Stop hooks then fired normally.
                //
                // Only the Enter is repeated, never the text. Re-pasting could
                // run a task twice; re-submitting cannot — it submits the
                // pending composer once, and an empty composer is a no-op.
                let mut confirmed = None;
                let mut spent = Duration::ZERO;
                while spent < self.config.deliver_timeout {
                    let slice = SUBMIT_RETRY_INTERVAL.min(self.config.deliver_timeout - spent);
                    confirmed = self
                        .wait_for_state(&slug, slice, |s| {
                            !matches!(s, GroupState::Delivering { event_id, .. } if *event_id == id)
                        })
                        .await;
                    if confirmed.is_some() {
                        break;
                    }
                    spent += slice;
                    if spent >= self.config.deliver_timeout {
                        break;
                    }
                    if let Err(e) = self.runtime.submit(&slug).await {
                        // Not fatal on its own: the loop keeps waiting, and the
                        // timeout below is what finally decides.
                        tracing::warn!(group = %slug, error = %e, "re-sending Enter failed");
                    } else {
                        tracing::debug!(group = %slug, "delivery unconfirmed; re-sent Enter");
                    }
                }
                if confirmed.is_some() {
                    metrics::histogram!("conductor_delivery_seconds")
                        .record(pasted_at.elapsed().as_secs_f64());
                }
                confirmed.is_none().then(|| {
                    format!(
                        "no UserPromptSubmit within {}s of pasting",
                        self.config.deliver_timeout.as_secs()
                    )
                })
            }
        };

        if let Some(reason) = failure {
            // The text may be sitting unsent in the input box, so pasting again
            // could submit the task twice. Stop delivering and say so loudly.
            let blocked = async {
                let mut txn = self.registry.begin().await?;
                let b = txn.block_delivery(&key, id, &reason).await?;
                txn.commit().await?;
                Ok::<_, sqlx::Error>(b)
            }
            .await;
            match blocked {
                Ok(true) => {
                    metrics::counter!("conductor_delivery_blocked_total").increment(1);
                    tracing::error!(
                        group = %slug, event_id = id, %reason,
                        "delivery not confirmed; delivery to this set is halted until an operator releases it"
                    )
                }
                Ok(false) => {} // The hook arrived in the meantime.
                Err(e) => {
                    tracing::error!(group = %slug, error = %e, "cannot record the blocked delivery")
                }
            }
        }
        self.wake.notify_one();
    }

    /// How long a turn in this set may run: the review timeout for a review
    /// set, the run timeout otherwise.
    fn turn_timeout(&self, key: &GroupKey) -> Duration {
        if key.is_review() {
            self.config.review.timeout
        } else {
            self.config.run_timeout
        }
    }

    /// Starts timeout handling for every turn that has run too long.
    fn check_timeouts(self: &Arc<Self>, groups: &[Group]) {
        let now = chrono::Utc::now();
        for g in groups {
            let GroupState::Busy { since, .. } = &g.state else {
                continue;
            };
            let age = (now - *since).to_std().unwrap_or_default();
            if age <= self.turn_timeout(&g.key) {
                continue;
            }
            let slug = g.key.slug();
            if !self
                .timing_out
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(slug.clone())
            {
                continue;
            }
            let me = Arc::clone(self);
            let (key, since) = (g.key.clone(), *since);
            tokio::spawn(async move {
                me.time_out_turn(&key, since).await;
                me.timing_out
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&slug);
                me.wake.notify_one();
            });
        }
    }

    /// Interrupts an overlong turn and, failing that, ends the session.
    ///
    /// `TimedOut` is recorded before the interrupt, so the result is the same
    /// whether or not Claude fires `Stop` for an interrupted turn (unverified,
    /// see [`crate::hooks`]); if it does not, the session is killed after the
    /// grace period.
    async fn time_out_turn(&self, key: &GroupKey, since: chrono::DateTime<chrono::Utc>) {
        let slug = key.slug();
        let still_busy = async {
            let mut txn = self.registry.begin().await?;
            let b = txn.time_out_turn(key, since).await?;
            txn.commit().await?;
            Ok::<_, sqlx::Error>(b)
        }
        .await;
        match still_busy {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                tracing::error!(group = %slug, error = %e, "cannot record the turn timeout");
                return;
            }
        }
        tracing::warn!(
            group = %slug,
            timeout_secs = self.turn_timeout(key).as_secs(),
            "turn exceeded its timeout; interrupting"
        );
        if let Err(e) = self.runtime.interrupt(&slug).await {
            tracing::error!(group = %slug, error = %e, "cannot interrupt the session");
        }

        let moved_on = self
            .wait_for_state(
                &slug,
                self.config.interrupt_grace,
                |s| !matches!(s, GroupState::Busy { since: s2, .. } if *s2 == since),
            )
            .await;
        if moved_on.is_some() {
            return;
        }

        tracing::warn!(group = %slug, "no Stop after the interrupt; killing the session");
        let current = match self.registry.group_by_slug(&slug).await {
            Ok(Some(g)) => g.state,
            _ => return,
        };
        let ended = async {
            let mut txn = self.registry.begin().await?;
            let e = txn
                .end_session(
                    key,
                    RunResult::TimedOut,
                    Some(&current),
                    chrono::Duration::zero(),
                )
                .await?;
            txn.commit().await?;
            Ok::<_, sqlx::Error>(e)
        }
        .await;
        if let Err(e) = ended {
            tracing::error!(group = %slug, error = %e, "cannot end the timed-out session");
        }
        if let Err(e) = self.runtime.kill(&slug).await {
            tracing::error!(group = %slug, error = %e, "cannot kill the timed-out session");
        }
    }

    /// Stops delivering, lets running turns finish, then ends every session.
    ///
    /// Waits up to the grace period for `Busy` turns to reach `Stop`. Anything
    /// still unfinished is recorded as `Interrupted` and not re-queued:
    /// re-running half-finished work can open a duplicate pull request. Every
    /// tmux session is then killed, idle ones included; after a restart tmux is
    /// gone anyway and every set starts in `NoSession`.
    pub async fn shutdown(self: Arc<Self>) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.wake.notify_waiters();
        tracing::info!(
            grace_secs = self.config.shutdown_grace.as_secs(),
            "shutting down; waiting for turns to finish"
        );

        let deadline = Instant::now() + self.config.shutdown_grace;
        loop {
            let groups = match self.registry.snapshot().await {
                Ok(g) => g,
                Err(e) => {
                    tracing::error!(error = %e, "cannot read the registry during shutdown");
                    break;
                }
            };
            let mid_turn = groups.iter().any(|g| {
                matches!(
                    g.state,
                    GroupState::Starting { .. }
                        | GroupState::Delivering { .. }
                        | GroupState::Busy { .. }
                )
            });
            if !mid_turn {
                tracing::info!("all turns finished");
                break;
            }
            if Instant::now() >= deadline {
                tracing::warn!("grace period over; interrupting unfinished turns");
                break;
            }
            let nap = HOOK_POLL.min(deadline - Instant::now());
            tokio::select! {
                _ = self.events.notified() => {}
                _ = tokio::time::sleep(nap) => {}
            }
        }

        let groups = self.registry.snapshot().await.unwrap_or_default();
        for g in groups
            .iter()
            .filter(|g| g.state.is_tmux() && g.state != GroupState::NoSession)
        {
            let slug = g.key.slug();
            let ended = async {
                let mut txn = self.registry.begin().await?;
                let e = txn
                    .end_session(
                        &g.key,
                        RunResult::Interrupted,
                        None,
                        chrono::Duration::zero(),
                    )
                    .await?;
                txn.commit().await?;
                Ok::<_, sqlx::Error>(e)
            }
            .await;
            if let Err(e) = ended {
                tracing::error!(group = %slug, error = %e, "cannot record shutdown for the session");
            } else if matches!(
                g.state,
                GroupState::Busy { .. } | GroupState::Delivering { .. }
            ) {
                tracing::warn!(group = %slug, "turn interrupted by shutdown");
            }
            if let Err(e) = self.runtime.kill(&slug).await {
                tracing::error!(group = %slug, error = %e, "cannot kill session during shutdown");
            }
        }
    }
}

/// What the Linear check before a resume decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeCheck {
    /// The issue may be resumed; the resume is marked checked.
    Resume,
    /// The issue moved on (or is gone); the resume was dropped.
    Dropped(String),
    /// Linear could not be read; the resume stays queued and is checked again.
    Retry(String),
}

/// Checks a queued resume against Linear and records the result.
///
/// The issue must still be In Progress or Todo: Done, Canceled, In Review or
/// any other state a person moved it to since the loss drops the resume (a log
/// line, no comment), and so does an issue that no longer exists. A failed
/// read keeps the resume queued; it is never delivered unchecked. Without a
/// Linear client, or for a pull request comment (no issue), it goes ahead.
pub async fn verify_resume(
    registry: &Registry,
    linear: Option<&dyn ReviewLinear>,
    key: &GroupKey,
    event_id: i64,
    issue: Option<&str>,
) -> Result<ResumeCheck, sqlx::Error> {
    let slug = key.slug();
    let check = match (linear, issue) {
        (Some(linear), Some(issue)) => match linear.issue(issue).await {
            Ok(Some(found))
                if RESUMABLE_STATES
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(found.state_name.trim())) =>
            {
                ResumeCheck::Resume
            }
            Ok(Some(found)) => ResumeCheck::Dropped(format!("the issue is {}", found.state_name)),
            Ok(None) => ResumeCheck::Dropped("the issue no longer exists".into()),
            Err(e) => ResumeCheck::Retry(e.to_string()),
        },
        _ => ResumeCheck::Resume,
    };
    match &check {
        ResumeCheck::Resume => {
            let mut txn = registry.begin().await?;
            let still = txn.mark_resume_checked(event_id).await?;
            txn.commit().await?;
            if still {
                metrics::counter!("conductor_lost_resume_total", "outcome" => "resumed")
                    .increment(1);
                tracing::info!(group = %slug, issue = ?issue, "resuming the lost turn");
            }
        }
        ResumeCheck::Dropped(reason) => {
            let mut txn = registry.begin().await?;
            let dropped = txn.drop_resume(key, event_id).await?;
            txn.commit().await?;
            if dropped {
                metrics::counter!("conductor_lost_resume_total", "outcome" => "dropped_issue_moved")
                    .increment(1);
                tracing::info!(group = %slug, issue = ?issue, %reason, "lost turn not resumed: the issue moved on");
            }
        }
        ResumeCheck::Retry(error) => {
            metrics::counter!("conductor_lost_resume_total", "outcome" => "linear_error")
                .increment(1);
            tracing::warn!(group = %slug, issue = ?issue, %error, "cannot read the issue in Linear; the resume stays queued");
        }
    }
    Ok(check)
}

/// Posts the queued recovery comments to Linear, oldest first, deleting each
/// once posted. Returns `false` when Linear failed, which stops the pass; the
/// rest are tried on a later one. Without a Linear client the comments are
/// dropped; one older than a day is dropped with a warning.
pub async fn post_notices(
    registry: &Registry,
    linear: Option<&dyn ReviewLinear>,
) -> Result<bool, sqlx::Error> {
    let notices = registry.recovery_notices(20).await?;
    let now = chrono::Utc::now();
    for notice in notices {
        let Some(linear) = linear else {
            registry.delete_recovery_notice(notice.id).await?;
            continue;
        };
        if now - notice.created_at > chrono::Duration::hours(NOTICE_MAX_AGE_HOURS) {
            tracing::warn!(issue = %notice.issue, "recovery comment could not be posted for a day; dropped");
            registry.delete_recovery_notice(notice.id).await?;
            continue;
        }
        let posted = match linear.issue(&notice.issue).await {
            Ok(Some(found)) => linear.comment(&found.id, &notice.body).await.map(|_| true),
            Ok(None) => Ok(false),
            Err(e) => Err(e),
        };
        match posted {
            Ok(true) => {
                tracing::info!(issue = %notice.issue, "recovery comment posted");
                registry.delete_recovery_notice(notice.id).await?;
            }
            Ok(false) => {
                tracing::warn!(issue = %notice.issue, "issue no longer exists; recovery comment dropped");
                registry.delete_recovery_notice(notice.id).await?;
            }
            Err(e) => {
                tracing::warn!(issue = %notice.issue, error = %e, "cannot post the recovery comment; will retry");
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// What starting a set's tmux session needs.
///
/// Shared by the dispatcher and `conductor sessions attach`, so both start a
/// session exactly the same way.
#[derive(Debug, Clone)]
pub struct StartSpec {
    /// Repository the worktrees are added from.
    pub repo_root: PathBuf,
    /// Directory holding one worktree per group.
    pub worktree_root: PathBuf,
    /// Claude binary.
    pub claude_bin: String,
    /// Agent passed to Claude.
    pub agent: String,
    /// Model passed as `--model`; `None` leaves it to Claude Code.
    pub model: Option<String>,
    /// Whether `model` came from the set's label rather than the global default.
    pub model_from_set: bool,
    /// Agent of review sets, in place of `agent`.
    pub review_agent: String,
    /// Model of review sets, in place of `model`.
    pub review_model: Option<String>,
    /// Shared `CARGO_TARGET_DIR`; `None` means one per worktree.
    pub cargo_target_dir: Option<PathBuf>,
    /// How review sessions get the reviewer's own identity. `None`, or an
    /// identity that is not ready, means no review session starts.
    pub review_launch: Option<ReviewLaunch>,
    /// Whether to pass `--dangerously-skip-permissions`.
    pub skip_permissions: bool,
    /// How long to wait for `SessionStart`.
    pub start_timeout: Duration,
}

impl StartSpec {
    /// The spec for one set: a review set runs the review agent and model, any
    /// other set the spec as it stands. [`launch_session`] applies this to
    /// every start, so the dispatcher and `sessions attach` agree.
    pub fn for_key(&self, key: &GroupKey) -> Result<StartSpec, StartRefused> {
        let mut spec = self.clone();
        if key.is_review() {
            spec.agent = self.review_agent.clone();
            spec.model = self.review_model.clone();
            spec.model_from_set = false;
            spec.skip_permissions = false;
            let launch = self
                .review_launch
                .as_ref()
                .ok_or_else(|| StartRefused("no review identity directory is configured".into()))?;
            launch.readiness().map_err(StartRefused)?;
        } else {
            spec.review_launch = None;
        }
        Ok(spec)
    }
}

/// A review session that is not started because the reviewer's identity is
/// not ready. There is no fallback to the author's credentials.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("review identity not ready: {0}")]
pub struct StartRefused(pub String);

/// How a review session is started under the reviewer's own identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewLaunch {
    /// The reviewer app conductor mints tokens for. `None` issues the session
    /// no token, which only a test does: the entrypoint marks the identity not
    /// ready without the app's ids and key.
    pub app: Option<ReviewerApp>,
    /// The wrapper that hands over to the reviewer uid, which drops every
    /// other credential, sets the reviewer app's, and execs Claude.
    pub launcher: String,
    /// What the entrypoint prepared: `settings.json`, `mcp.json`,
    /// `gitconfig`, `token` (the read-only token conductor renews),
    /// `bot-login` and, last, `ready`. The app's private key is not in it.
    pub identity_dir: PathBuf,
    /// The uid-switch helper, which runs the checkout and removal as the
    /// reviewer uid.
    pub switch: PathBuf,
    /// Where review checkouts live, one directory per set, owned by the
    /// reviewer uid.
    pub checkout_root: PathBuf,
    /// The reviewer's uid, which every review checkout and verdict must belong to.
    pub reviewer_uid: u32,
}

impl ReviewLaunch {
    /// The checkout directory of a review set.
    pub fn checkout_path(&self, slug: &str) -> PathBuf {
        self.checkout_root.join(slug)
    }

    /// Whether the entrypoint finished preparing the identity.
    pub fn is_ready(&self) -> bool {
        self.identity_dir.join("ready").is_file()
    }

    /// `Ok` when the identity is ready; otherwise the reason, which is the
    /// one the entrypoint wrote to `not-ready` when it knew it.
    pub fn readiness(&self) -> Result<(), String> {
        if self.is_ready() {
            return Ok(());
        }
        let why = std::fs::read_to_string(self.identity_dir.join("not-ready"))
            .ok()
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| {
                format!(
                    "{} has no `ready` file; see the entrypoint log for `review identity NOT ready`",
                    self.identity_dir.display()
                )
            });
        Err(why)
    }

    /// The review sessions' own `CARGO_TARGET_DIR`, beside the identity
    /// directory (`<review root>/target`). Never the shared one: a build
    /// artifact the reviewer can write must not be one the author builds from.
    pub fn target_dir(&self) -> PathBuf {
        self.identity_dir
            .parent()
            .unwrap_or(&self.identity_dir)
            .join("target")
    }

    /// The reviewer app's bot login, as the entrypoint read it from GitHub
    /// (`GET /app`).
    pub fn bot_login(&self) -> Option<String> {
        std::fs::read_to_string(self.identity_dir.join("bot-login"))
            .ok()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
    }
}

impl SessionEnv {
    /// The start-path settings, for [`launch_session`].
    pub fn start_spec(&self) -> StartSpec {
        StartSpec {
            repo_root: self.repo_root.clone(),
            worktree_root: self.worktree_root.clone(),
            claude_bin: self.claude_bin.clone(),
            agent: self.agent.clone(),
            model: self.model.clone(),
            model_from_set: false,
            review_agent: self.review_agent.clone(),
            review_model: self.review_model.clone(),
            cargo_target_dir: self.cargo_target_dir.clone(),
            review_launch: self.review_launch.clone(),
            skip_permissions: self.skip_permissions,
            start_timeout: self.start_timeout,
        }
    }
}

impl DispatchConfig {
    /// The start-path settings, for [`launch_session`].
    pub fn start_spec(&self) -> StartSpec {
        StartSpec {
            repo_root: self.repo_root.clone(),
            worktree_root: self.worktree_root.clone(),
            claude_bin: self.claude_bin.clone(),
            agent: self.agent.clone(),
            model: self.model.clone(),
            model_from_set: false,
            review_agent: self.review.agent.clone(),
            review_model: self.review.model.clone(),
            cargo_target_dir: self.cargo_target_dir.clone(),
            review_launch: self.review_launch.clone(),
            skip_permissions: self.skip_permissions,
            start_timeout: self.start_timeout,
        }
    }
}

/// Waits until `done` accepts the group's stored state, or `timeout` passes.
///
/// The registry is the source of truth: every wake re-reads it. `events`, when
/// given, makes a hook wake the wait immediately; the poll covers a signal that
/// fired before listening began, and callers in another process (the CLI) that
/// have no signal at all. `None` means the group is gone or the wait timed out.
pub async fn wait_for_group_state(
    registry: &Registry,
    slug: &str,
    timeout: Duration,
    events: Option<&Notify>,
    mut done: impl FnMut(&GroupState) -> bool,
) -> Option<GroupState> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match registry.group_by_slug(slug).await {
            Ok(Some(g)) if done(&g.state) => return Some(g.state),
            Ok(Some(_)) => {}
            Ok(None) => return None,
            Err(e) => {
                tracing::error!(group = %slug, error = %e, "cannot read group while waiting")
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return None;
        }
        let nap = HOOK_POLL.min(deadline - now);
        match events {
            Some(events) => {
                tokio::select! {
                    _ = events.notified() => {}
                    _ = tokio::time::sleep(nap) => {}
                }
            }
            None => tokio::time::sleep(nap).await,
        }
    }
}

/// Starts a set's tmux session and waits for it to report `SessionStart`.
///
/// The caller has already moved the group to `Starting` (see
/// `RegistryTxn::begin_start`). On error nothing is cleaned up: the caller
/// kills the session and records the failed start.
pub async fn launch_session(
    registry: &Registry,
    runtime: &dyn SessionRuntime,
    spec: &StartSpec,
    key: &GroupKey,
    repo_lock: Option<&Mutex<()>>,
    events: Option<&Notify>,
) -> Result<(), String> {
    let spec = &spec.for_key(key).map_err(|e| e.to_string())?;
    let slug = key.slug();
    let base_ref = registry
        .worktree_ref(key)
        .await
        .map_err(|e| e.to_string())?;
    let worktree = if key.is_review() {
        let commit = base_ref
            .as_deref()
            .ok_or_else(|| "review set has no commit to check out".to_string())?;
        let launch = spec
            .review_launch
            .as_ref()
            .ok_or_else(|| "no reviewer identity to check out as".to_string())?;
        issue_session_token(launch).await?;
        ensure_review_checkout(&spec.repo_root, launch, &spec.worktree_root, &slug, commit)
            .await
            .map_err(|e| e.to_string())?
    } else {
        // Repository setup only; never held while waiting on Claude. Serialised
        // in-process by the dispatcher's lock; the CLI has no equivalent and
        // relies on git's own locking.
        let _repo = match repo_lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        ensure_worktree(
            &spec.repo_root,
            &spec.worktree_root,
            &slug,
            base_ref.as_deref(),
        )
        .await
        .map_err(|e| e.to_string())?
    };

    let (session_id, resume) = {
        let mut txn = registry.begin().await.map_err(|e| e.to_string())?;
        txn.set_worktree(key, &worktree)
            .await
            .map_err(|e| e.to_string())?;
        txn.set_model(key, spec.model.as_deref(), spec.model_from_set)
            .await
            .map_err(|e| e.to_string())?;
        // Recorded now as well as after each turn: routing a pull request
        // comment back to this group needs every branch it has worked on.
        if !key.is_review() {
            if let Some(branch) = current_branch(&spec.worktree_root, &slug).await {
                txn.record_branch(key, &branch)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        let r = txn
            .session_for_dispatch(key)
            .await
            .map_err(|e| e.to_string())?;
        txn.commit().await.map_err(|e| e.to_string())?;
        r
    };

    if let (true, Some(launch)) = (key.is_review(), &spec.review_launch) {
        issue_session_token(launch).await?;
    }

    let argv = session_argv(spec, session_id, resume);
    let target = match (key.is_review(), &spec.review_launch) {
        (true, Some(launch)) => launch.target_dir(),
        _ => cargo_target_dir(spec, &worktree),
    };
    let env = vec![(
        "CARGO_TARGET_DIR".to_string(),
        target.to_string_lossy().into_owned(),
    )];

    tracing::info!(group = %slug, resume, "starting session");
    let review_launch = spec.review_launch.clone();
    start_after_refresh(runtime, &slug, &worktree, &argv, &env, move || {
        crate::agents::refresh_agents_from_env(review_launch.as_ref());
    })
    .await
    .map_err(|e| e.to_string())?;

    let reached = wait_for_group_state(registry, &slug, spec.start_timeout, events, |s| {
        !matches!(s, GroupState::Starting { .. })
    })
    .await;
    start_outcome(reached, spec.start_timeout)
}

/// Replaces the review session's read-only token file, failing closed: a token
/// GitHub made more powerful than a session may hold is never written. Called
/// before the checkout, which fetches with it, and again right before the
/// session starts, so the MCP server, which reads its token once, starts with
/// the freshest one.
async fn issue_session_token(launch: &ReviewLaunch) -> Result<(), String> {
    let Some(app) = &launch.app else {
        return Ok(());
    };
    app.write_session_token(&launch.identity_dir)
        .await
        .map_err(|e| format!("review identity not ready: {e}"))
}

/// Runs `refresh` (the agent definitions) on a blocking thread, then starts the session, so the
/// session never reads a definition older than the start.
async fn start_after_refresh(
    runtime: &dyn SessionRuntime,
    slug: &str,
    worktree: &Path,
    argv: &[String],
    env: &[(String, String)],
    refresh: impl FnOnce() + Send + 'static,
) -> Result<(), crate::tmux::TmuxError> {
    if let Err(e) = tokio::task::spawn_blocking(refresh).await {
        tracing::warn!(error = %e, "agent definition refresh did not finish");
    }
    runtime.start(slug, worktree, argv, env).await
}

/// The session's `CARGO_TARGET_DIR`: the shared directory when one is
/// configured, else the worktree's own `target`.
pub fn cargo_target_dir(spec: &StartSpec, worktree: &Path) -> PathBuf {
    spec.cargo_target_dir
        .clone()
        .unwrap_or_else(|| worktree.join("target"))
}

/// The command line that starts or resumes a set's Claude session.
pub fn session_argv(spec: &StartSpec, session_id: uuid::Uuid, resume: bool) -> Vec<String> {
    let mut argv = Vec::new();
    if let Some(launch) = &spec.review_launch {
        argv.push(launch.launcher.clone());
    }
    argv.push(spec.claude_bin.clone());
    argv.push(if resume { "--resume" } else { "--session-id" }.into());
    argv.push(session_id.to_string());
    argv.push(format!("--agent={}", spec.agent));
    // Precedence of `--model` against a `model:` in the agent's frontmatter
    // (Claude Code 2.1.355, `--agent=backend`) is NOT verified: it could not
    // be probed without a logged-in Claude in the dev sandbox. `backend.md`
    // has no `model:`, so `--model` applies today either way. Before adding
    // one, run `claude --agent=<a> --model sonnet --print ...` and read
    // `.message.model` in the transcript (see the NEX-146 PR).
    //
    // Passed on resume as well as on a fresh start, so a model change takes
    // effect for a set's next turn rather than only for a brand-new session.
    if let Some(model) = spec.model.as_deref() {
        argv.push("--model".into());
        argv.push(model.to_string());
    }
    if let Some(launch) = &spec.review_launch {
        let dir = &launch.identity_dir;
        for arg in [
            "--permission-mode".to_string(),
            "dontAsk".to_string(),
            "--settings".to_string(),
            dir.join("settings.json").to_string_lossy().into_owned(),
            "--mcp-config".to_string(),
            dir.join("mcp.json").to_string_lossy().into_owned(),
            "--strict-mcp-config".to_string(),
        ] {
            argv.push(arg);
        }
    } else if spec.skip_permissions {
        argv.push("--dangerously-skip-permissions".into());
    }
    argv
}

/// Whether a session counts as started, given the first state seen once it left
/// `Starting`.
///
/// Anything past `Starting` is success: the scheduler may already have claimed
/// the group for delivery (`Delivering`) or a human may already have typed
/// (`Busy`) by the time this looks. Only a session that has ended is a failure,
/// and `None` means nothing arrived in time.
fn start_outcome(reached: Option<GroupState>, timeout: Duration) -> Result<(), String> {
    match reached {
        Some(GroupState::NoSession | GroupState::Idle) => {
            Err("session ended while starting".into())
        }
        Some(_) => Ok(()),
        None => Err(format!("no SessionStart within {}s", timeout.as_secs())),
    }
}

/// The branch currently checked out in a group's worktree.
async fn current_branch(worktree_root: &Path, slug: &str) -> Option<String> {
    let out = run_git(&worktree_root.join(slug), &["branch", "--show-current"])
        .await
        .ok()?;
    let name = out.trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Prepares the git worktree a group works in, creating it on first use.
///
/// Shared with `conductor sessions attach`, which has to be able to take over a
/// group that has never run and therefore has no checkout yet.
///
/// Never deletes anything: a path that exists but is not a worktree is reported
/// rather than cleared, since whatever is there may be real work.
pub async fn ensure_worktree(
    repo_root: &Path,
    worktree_root: &Path,
    slug: &str,
    base_ref: Option<&str>,
) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    // The slug is validated on the way in, so it cannot escape this root.
    let path = worktree_root.join(slug);

    if path.exists() {
        if path.join(".git").exists() {
            return Ok(path);
        }
        // Deleting whatever this is would risk destroying real work.
        return Err(format!(
            "{} exists but is not a git worktree; refusing to touch it",
            path.display()
        )
        .into());
    }

    std::fs::create_dir_all(worktree_root)?;

    // A group answering comments on an existing pull request works on that
    // pull request's branch; starting a fresh branch from main would have the
    // session editing code the review was not about.
    if let Some(base) = base_ref {
        run_git(repo_root, &["fetch", "origin", base]).await?;
        let path_str = path.to_string_lossy().to_string();
        run_git(repo_root, &["worktree", "add", &path_str, base]).await?;
        tracing::info!(worktree = %path.display(), branch = %base, "worktree ready on pull request branch");
        return Ok(path);
    }

    run_git(repo_root, &["fetch", "origin", "main"]).await?;

    let branch = format!("agent/{slug}");
    let branch_exists = run_git(
        repo_root,
        &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
    )
    .await
    .is_ok();

    let path_str = path.to_string_lossy().to_string();
    let args: Vec<&str> = if branch_exists {
        // Reattaching an existing branch; -b would fail.
        vec!["worktree", "add", &path_str, &branch]
    } else {
        vec!["worktree", "add", &path_str, "-b", &branch, "origin/main"]
    };
    run_git(repo_root, &args).await?;
    tracing::info!(worktree = %path.display(), branch = %branch, "worktree ready");
    Ok(path)
}

/// Prepares a review set's checkout: a standalone clone of the repository,
/// detached at the commit under review, made and owned by the reviewer uid.
///
/// The clone is made by the uid-switch helper (`--checkout`), which runs
/// `review-session.sh` as the reviewer: it clones from GitHub with the
/// reviewer app's read-only credentials and checks the commit out. The
/// directory and every file in it belong to the reviewer and are not writable
/// by anyone else, so nothing running as the author can change what is
/// reviewed or the verdict. Conductor never runs git inside the checkout.
///
/// An existing checkout of the set is removed first, so one a failed close
/// left behind never reviews an older commit than the prompt names.
pub async fn ensure_review_checkout(
    repo_root: &Path,
    launch: &ReviewLaunch,
    legacy_root: &Path,
    slug: &str,
    commit: &str,
) -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    let legacy = legacy_root.join(slug);
    if legacy.exists() {
        remove_review_checkout(repo_root, Some(launch), &legacy).await?;
    }
    let origin = run_git(repo_root, &["config", "--get", "remote.origin.url"]).await?;
    let repo = crate::review::github_repo_from_remote(&origin)
        .ok_or("cannot tell the GitHub repository from `origin`")?;
    run_switch(launch, &["--checkout", slug, &repo, commit]).await?;
    let path = launch.checkout_path(slug);
    if !path.join(".git").is_dir() {
        return Err(format!("{} was not created", path.display()).into());
    }
    check_review_ownership(launch, &path)?;
    tracing::info!(worktree = %path.display(), %commit, "review checkout ready");
    Ok(path)
}

/// Refuses a checkout, or the directory holding it, that the reviewer uid does
/// not own or that others can write: it would not be what the helper made.
fn check_review_ownership(
    launch: &ReviewLaunch,
    path: &Path,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::os::unix::fs::MetadataExt;
    for dir in [launch.checkout_root.as_path(), path] {
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.is_dir() || meta.uid() != launch.reviewer_uid || meta.mode() & 0o022 != 0 {
            return Err(format!(
                "{} is not a directory owned by uid {} and closed to other writers",
                dir.display(),
                launch.reviewer_uid
            )
            .into());
        }
    }
    Ok(())
}

/// Longest conductor waits for a review checkout (a clone from GitHub). The
/// helper runs as another uid, which conductor cannot signal, so the real
/// bounds are the `timeout` calls inside `review-session.sh`; this only stops
/// the wait.
const SWITCH_CHECKOUT_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest a review checkout removal may take.
const SWITCH_REMOVE_TIMEOUT: Duration = Duration::from_secs(60);

/// Runs the uid-switch helper with a fixed mode and returns when it is done.
async fn run_switch(
    launch: &ReviewLaunch,
    args: &[&str],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let limit = if args.first() == Some(&"--checkout") {
        SWITCH_CHECKOUT_TIMEOUT
    } else {
        SWITCH_REMOVE_TIMEOUT
    };
    let child = Command::new(&launch.switch)
        .args(args)
        .env("CONDUCTOR_REVIEW_IDENTITY_DIR", &launch.identity_dir)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(limit, child).await.map_err(|_| {
        format!(
            "{} {} took longer than {}s",
            launch.switch.display(),
            args.first().copied().unwrap_or(""),
            limit.as_secs()
        )
    })??;
    if !out.status.success() {
        return Err(format!(
            "{} {} failed: {}",
            launch.switch.display(),
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(())
}

/// Removes a review checkout without running anything inside it.
///
/// A checkout under the review root belongs to the reviewer uid and is removed
/// through the helper (`--remove`). One from before reviews moved there is the
/// author's: a worktree (`.git` is a file) is removed through the author's
/// repository, a clone is deleted directly.
pub async fn remove_review_checkout(
    repo_root: &Path,
    launch: Option<&ReviewLaunch>,
    path: &Path,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if let Some(launch) = launch {
        if path.parent() == Some(launch.checkout_root.as_path()) {
            let slug = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("the checkout path has no name")?;
            run_switch(launch, &["--remove", slug]).await?;
            return Ok(());
        }
    }
    if path.join(".git").is_file() {
        let path_str = path.to_string_lossy().into_owned();
        run_git(repo_root, &["worktree", "remove", "--force", &path_str]).await?;
        return Ok(());
    }
    std::fs::remove_dir_all(path)?;
    Ok(())
}

/// Runs git, returning stdout or the captured error.
pub(crate) async fn run_git(
    cwd: &Path,
    args: &[&str],
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    // Arguments are passed directly, never through a shell.
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .await?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// The channel event name, matching what CLAUDE.md documents.
fn event_name(event: &InboundEvent) -> &'static str {
    match event {
        InboundEvent::LinearIssueTodo { .. } => "issue_todo",
        InboundEvent::LinearIssueClosed { .. } => "issue_closed",
        InboundEvent::GithubPrComment { kind, .. } => match kind {
            PrCommentKind::Comment => "pr_comment",
            PrCommentKind::ReviewComment => "pr_review_comment",
        },
        InboundEvent::LinearIssueStateChanged { .. } => "issue_state_changed",
        InboundEvent::ReviewCommand { .. } => "review_command",
        InboundEvent::ReviewRequested { .. } => "review_requested",
        InboundEvent::DependencyReviewLabelled { .. } => "dependency_review_labelled",
        InboundEvent::DependencyReviewRequested { .. } => "dependency_review_requested",
        InboundEvent::GithubChecksCompleted { .. } => "checks_completed",
        InboundEvent::GithubMainChecksCompleted { .. } => "main_checks_completed",
        InboundEvent::MainChecksFailed { .. } => "main_checks_failed",
        InboundEvent::GithubPrPushed { .. } => "pr_pushed",
        InboundEvent::GithubPrReady { .. } => "pr_ready",
        InboundEvent::DependabotPrClosed { .. } => "dependabot_pr_closed",
        InboundEvent::WorkflowRunCompleted { .. } => "workflow_run_completed",
        InboundEvent::PrChecksFailed { .. } => "pr_checks_failed",
        InboundEvent::PrChecksPassed { .. } => "pr_checks_passed",
        InboundEvent::ReviewFeedback { .. } => "review_feedback",
        InboundEvent::ResumeLost { .. } => "resume_lost",
    }
}

/// The prompt handed to Claude.
///
/// Event content is placed inside the channel envelope verbatim. It never
/// contributes to the command line, the working directory or the environment.
fn prompt_for(event: &InboundEvent, branch: Option<&str>) -> String {
    let body = match event {
        InboundEvent::ReviewRequested { request } => return request.prompt(),
        InboundEvent::DependencyReviewRequested { request } => return request.prompt(),
        InboundEvent::DependencyReviewLabelled { label, .. } => serde_json::to_string(label),
        InboundEvent::ResumeLost {
            original,
            issue,
            cause,
            attempt,
            max,
            ..
        } => {
            return format!(
                "{}{}",
                crate::recovery::resume_preamble(issue.as_deref(), *cause, *attempt, *max, branch),
                prompt_for(original, branch)
            )
        }
        InboundEvent::LinearIssueTodo { issue, .. } => serde_json::to_string(issue),
        InboundEvent::LinearIssueClosed { issue, .. } => serde_json::to_string(issue),
        InboundEvent::GithubPrComment { comment, .. } => serde_json::to_string(comment),
        InboundEvent::LinearIssueStateChanged { change, .. } => serde_json::to_string(change),
        InboundEvent::ReviewCommand { command, .. } => serde_json::to_string(command),
        InboundEvent::GithubChecksCompleted { repo, head_sha, .. } => {
            serde_json::to_string(&serde_json::json!({ "repo": repo, "head_sha": head_sha }))
        }
        InboundEvent::GithubMainChecksCompleted { repo } => {
            serde_json::to_string(&serde_json::json!({ "repo": repo }))
        }
        InboundEvent::MainChecksFailed {
            repo,
            sha,
            run_url,
            failed,
            prs,
        } => serde_json::to_string(&serde_json::json!({
            "repo": repo,
            "sha": sha,
            "run_url": run_url,
            "failed_runs": failed,
            "prs": prs,
            "handle": "backend.md, section \"Handling `main_checks_failed`\"",
        }))
        .map(|json| json.replace('<', "\\u003c").replace('>', "\\u003e")),
        InboundEvent::GithubPrReady {
            repo,
            pr_number,
            head_sha,
            ..
        } => serde_json::to_string(
            &serde_json::json!({ "repo": repo, "pr_number": pr_number, "head_sha": head_sha }),
        ),
        InboundEvent::DependabotPrClosed {
            repo,
            pr_number,
            merged,
            ..
        } => serde_json::to_string(
            &serde_json::json!({ "repo": repo, "pr_number": pr_number, "merged": merged }),
        ),
        InboundEvent::WorkflowRunCompleted { run, .. } => serde_json::to_string(run),
        InboundEvent::PrChecksFailed {
            repo,
            pr_number,
            head_ref,
            head_sha,
            issue,
            failed,
        } => serde_json::to_string(&serde_json::json!({
            "repo": repo,
            "pr_number": pr_number,
            "head_ref": head_ref,
            "head_sha": head_sha,
            "issue": issue,
            "failed_runs": failed
                .iter()
                .map(|f| serde_json::json!({ "name": f.name, "html_url": f.html_url }))
                .collect::<Vec<_>>(),
            "handle": "backend.md, section \"When CI fails\"",
        })),
        InboundEvent::PrChecksPassed {
            repo,
            pr_number,
            head_ref,
            head_sha,
            issue,
        } => serde_json::to_string(&serde_json::json!({
            "repo": repo,
            "pr_number": pr_number,
            "head_ref": head_ref,
            "head_sha": head_sha,
            "issue": issue,
            "handle": "backend.md, section \"Draft or ready for review\"",
        })),
        InboundEvent::ReviewFeedback {
            repo,
            pr_number,
            head_sha,
            review_id,
            review_url,
            blocking,
            non_blocking,
            verdict,
            issue,
            discarded,
        } => serde_json::to_string(&serde_json::json!({
            "repo": repo,
            "pr_number": pr_number,
            "head_sha": head_sha,
            "review_id": review_id,
            "review_url": review_url,
            "blocking": blocking,
            "non_blocking": non_blocking,
            "verdict": verdict,
            "issue": issue,
            "discarded": discarded.is_some(),
            "discarded_reason": discarded,
            "handle": "backend.md, section \"When Annette approves with comments\"",
        })),
        InboundEvent::GithubPrPushed {
            repo,
            pr_number,
            head_sha,
            ..
        } => serde_json::to_string(
            &serde_json::json!({ "repo": repo, "pr_number": pr_number, "head_sha": head_sha }),
        ),
    }
    .unwrap_or_else(|_| "{}".to_string());

    format!(
        "<channel source=\"webhook\" event=\"{}\">{}</channel>",
        event_name(event),
        body
    )
}

/// The Linear identifier an event refers to, if any.
fn issue_identifier(event: &InboundEvent) -> Option<String> {
    match event {
        InboundEvent::LinearIssueTodo { issue, .. } => Some(issue.identifier.clone()),
        InboundEvent::LinearIssueClosed { issue, .. } => Some(issue.identifier.clone()),
        InboundEvent::LinearIssueStateChanged { change, .. } => Some(change.identifier.clone()),
        InboundEvent::ReviewRequested { request } => Some(request.identifier.clone()),
        InboundEvent::PrChecksFailed { issue, .. }
        | InboundEvent::PrChecksPassed { issue, .. }
        | InboundEvent::ReviewFeedback { issue, .. } => Some(issue.clone()),
        InboundEvent::ResumeLost { issue, .. } => issue.clone(),
        InboundEvent::GithubPrComment { .. }
        | InboundEvent::ReviewCommand { .. }
        | InboundEvent::DependencyReviewLabelled { .. }
        | InboundEvent::DependencyReviewRequested { .. }
        | InboundEvent::GithubChecksCompleted { .. }
        | InboundEvent::GithubMainChecksCompleted { .. }
        | InboundEvent::MainChecksFailed { .. }
        | InboundEvent::GithubPrPushed { .. }
        | InboundEvent::GithubPrReady { .. }
        | InboundEvent::DependabotPrClosed { .. }
        | InboundEvent::WorkflowRunCompleted { .. } => None,
    }
}

/// The provider's delivery identifier, used for idempotency.
fn delivery_id(event: &InboundEvent) -> Option<&str> {
    match event {
        InboundEvent::LinearIssueTodo { delivery_id, .. }
        | InboundEvent::LinearIssueClosed { delivery_id, .. }
        | InboundEvent::GithubPrComment { delivery_id, .. }
        | InboundEvent::LinearIssueStateChanged { delivery_id, .. }
        | InboundEvent::ReviewCommand { delivery_id, .. }
        | InboundEvent::GithubChecksCompleted { delivery_id, .. }
        | InboundEvent::GithubPrPushed { delivery_id, .. }
        | InboundEvent::GithubPrReady { delivery_id, .. }
        | InboundEvent::DependencyReviewLabelled { delivery_id, .. }
        | InboundEvent::WorkflowRunCompleted { delivery_id, .. }
        | InboundEvent::DependabotPrClosed { delivery_id, .. } => delivery_id.as_deref(),
        InboundEvent::ReviewRequested { .. }
        | InboundEvent::GithubMainChecksCompleted { .. }
        | InboundEvent::MainChecksFailed { .. }
        | InboundEvent::DependencyReviewRequested { .. }
        | InboundEvent::PrChecksFailed { .. }
        | InboundEvent::PrChecksPassed { .. }
        | InboundEvent::ReviewFeedback { .. }
        | InboundEvent::ResumeLost { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    struct OrderRuntime(std::sync::Arc<StdMutex<Vec<&'static str>>>);

    #[async_trait::async_trait]
    impl SessionRuntime for OrderRuntime {
        async fn start(
            &self,
            _: &str,
            _: &Path,
            _: &[String],
            _: &[(String, String)],
        ) -> Result<(), crate::tmux::TmuxError> {
            self.0.lock().unwrap().push("start");
            Ok(())
        }
        async fn exists(&self, _: &str) -> bool {
            true
        }
        async fn pane_pid(&self, _: &str) -> Option<u32> {
            None
        }
        async fn clients(&self, _: &str) -> Vec<String> {
            vec![]
        }
        async fn list_sessions(&self) -> Result<Vec<String>, crate::tmux::TmuxError> {
            Ok(vec![])
        }
        async fn deliver(&self, _: &str, _: &str) -> Result<(), crate::tmux::TmuxError> {
            Ok(())
        }
        async fn submit(&self, _: &str) -> Result<(), crate::tmux::TmuxError> {
            Ok(())
        }
        async fn interrupt(&self, _: &str) -> Result<(), crate::tmux::TmuxError> {
            Ok(())
        }
        async fn kill(&self, _: &str) -> Result<(), crate::tmux::TmuxError> {
            Ok(())
        }
        async fn detach_clients(&self, _: &str) -> Result<(), crate::tmux::TmuxError> {
            Ok(())
        }
        fn attach_command(&self, _: &str, _: bool) -> Vec<String> {
            vec![]
        }
    }

    #[tokio::test]
    async fn the_agent_refresh_runs_before_the_session_starts() {
        let order = std::sync::Arc::new(StdMutex::new(Vec::new()));
        let rt = OrderRuntime(order.clone());
        let o2 = order.clone();
        start_after_refresh(&rt, "s", Path::new("/w"), &[], &[], move || {
            o2.lock().unwrap().push("refresh")
        })
        .await
        .unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["refresh", "start"]);
    }

    #[test]
    fn description_model_parsing() {
        let m = |d: &str| model_from_description(d);
        assert_eq!(m("model: opus"), Ok(Some("opus".into())));
        assert_eq!(
            m("Model:  claude-sonnet-5-5"),
            Ok(Some("claude-sonnet-5-5".into()))
        );
        assert_eq!(
            m("  model: claude-opus-5-5[1m]  "),
            Ok(Some("claude-opus-5-5[1m]".into()))
        );
        assert_eq!(
            m("Metrics for signal.\nmodel: opus"),
            Ok(Some("opus".into()))
        );
        assert_eq!(m("model: opus\nmodel: sonnet"), Ok(Some("opus".into())));
        assert_eq!(m("model:"), Ok(None));
        assert_eq!(m("model:   "), Ok(None));
        assert!(m("model: Opus!").is_err());
        assert_eq!(m(""), Ok(None));
        assert_eq!(m("just words\nmodels: opus"), Ok(None));
        assert_eq!(m("é model: opus"), Ok(None));
    }

    struct Labels(Result<Vec<String>, ()>);

    #[async_trait::async_trait]
    impl IssueSetSource for Labels {
        async fn issues_in_set(
            &self,
            _: &GroupKey,
        ) -> Result<Vec<crate::linear_api::SetIssue>, LinearApiError> {
            Err(LinearApiError::NotASet)
        }
        async fn set_label_descriptions(&self, _: &str) -> Result<Vec<String>, LinearApiError> {
            self.0.clone().map_err(|()| LinearApiError::Status(500))
        }
    }

    async fn resolved(labels: Result<Vec<String>, ()>, key: GroupKey) -> (Option<String>, bool) {
        resolve_set_model(Some(&Labels(labels)), &key, Some("sonnet")).await
    }

    fn named() -> GroupKey {
        GroupKey::Named("metrics".into())
    }

    #[tokio::test]
    async fn set_model_resolution_and_fallbacks() {
        let ok = |d: &[&str]| Ok(d.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let set = (Some("opus".to_string()), true);
        let default = (Some("sonnet".to_string()), false);
        assert_eq!(resolved(ok(&["x\nmodel: opus"]), named()).await, set);
        assert_eq!(
            resolved(ok(&["model: opus", "model: opus"]), named()).await,
            set
        );
        for fallback in [
            ok(&["model: Opus!"]),
            ok(&[""]),
            ok(&["no model here"]),
            ok(&[]),
            ok(&["model: opus", "model: haiku"]),
            ok(&["model: opus", "nothing"]),
            Err(()),
        ] {
            assert_eq!(resolved(fallback, named()).await, default);
        }
        let ok_set = ok(&["model: opus"]);
        for key in [
            GroupKey::Issue("NEX-1".into()),
            GroupKey::Named("gh-org-repo-pr-12".into()),
        ] {
            assert_eq!(resolved(ok_set.clone(), key).await, default);
        }
        assert_eq!(resolve_set_model(None, &named(), None).await, (None, false));
    }

    #[test]
    fn a_review_key_starts_the_review_agent_and_model_whoever_launches_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ready"), "").unwrap();
        let spec = StartSpec {
            repo_root: "/r".into(),
            worktree_root: "/w".into(),
            claude_bin: "claude".into(),
            agent: "backend".into(),
            model: Some("sonnet".into()),
            model_from_set: true,
            review_agent: "reviewer".into(),
            review_model: Some("opus".into()),
            cargo_target_dir: None,
            review_launch: Some(ReviewLaunch {
                app: None,
                launcher: "conductor-review-session".into(),
                identity_dir: dir.path().to_path_buf(),
                switch: "/switch".into(),
                checkout_root: "/checkouts".into(),
                reviewer_uid: 1001,
            }),
            skip_permissions: false,
            start_timeout: Duration::from_secs(1),
        };
        let review = spec.for_key(&GroupKey::review("NEX-1").unwrap()).unwrap();
        assert_eq!(review.agent, "reviewer");
        assert_eq!(review.model.as_deref(), Some("opus"));
        assert!(!review.model_from_set);
        let argv = session_argv(&review, uuid::Uuid::nil(), false);
        assert!(argv.contains(&"--agent=reviewer".to_string()));
        assert!(argv.windows(2).any(|w| w == ["--model", "opus"]));
        for key in [
            GroupKey::Named("grp".into()),
            GroupKey::Issue("NEX-1".into()),
        ] {
            let other = spec.for_key(&key).unwrap();
            assert_eq!(other.agent, "backend");
            assert_eq!(other.model.as_deref(), Some("sonnet"));
            assert!(other.model_from_set);
        }
    }

    #[test]
    fn a_review_session_starts_through_the_launcher_once_the_identity_is_ready() {
        let dir = tempfile::tempdir().unwrap();
        let spec = StartSpec {
            repo_root: "/r".into(),
            worktree_root: "/w".into(),
            claude_bin: "claude".into(),
            agent: "backend".into(),
            model: None,
            model_from_set: false,
            review_agent: "reviewer".into(),
            review_model: Some("opus".into()),
            cargo_target_dir: None,
            review_launch: Some(ReviewLaunch {
                app: None,
                launcher: "conductor-review-session".into(),
                identity_dir: dir.path().to_path_buf(),
                switch: "/switch".into(),
                checkout_root: "/checkouts".into(),
                reviewer_uid: 1001,
            }),
            skip_permissions: true,
            start_timeout: Duration::from_secs(1),
        };
        let review_key = GroupKey::review("NEX-1").unwrap();

        let refused = spec.for_key(&review_key).unwrap_err();
        assert!(refused.0.contains("no `ready` file"), "{refused}");

        std::fs::write(dir.path().join("not-ready"), "the key is not usable\n").unwrap();
        assert_eq!(
            spec.for_key(&review_key).unwrap_err().0,
            "the key is not usable"
        );

        std::fs::write(dir.path().join("ready"), "").unwrap();
        let argv = session_argv(
            &spec.for_key(&review_key).unwrap(),
            uuid::Uuid::nil(),
            false,
        );
        assert_eq!(argv[0], "conductor-review-session");
        assert_eq!(argv[1], "claude");
        assert!(argv
            .windows(2)
            .any(|w| w == ["--permission-mode", "dontAsk"]));
        let settings = dir
            .path()
            .join("settings.json")
            .to_string_lossy()
            .into_owned();
        let mcp = dir.path().join("mcp.json").to_string_lossy().into_owned();
        assert!(argv
            .windows(2)
            .any(|w| w[0] == "--settings" && w[1] == settings));
        assert!(argv
            .windows(2)
            .any(|w| w[0] == "--mcp-config" && w[1] == mcp));
        assert!(argv.contains(&"--strict-mcp-config".to_string()));
        assert!(!argv.contains(&"--dangerously-skip-permissions".to_string()));

        let author = session_argv(
            &spec.for_key(&GroupKey::Named("grp".into())).unwrap(),
            uuid::Uuid::nil(),
            false,
        );
        assert_eq!(author[0], "claude", "only review sets use the launcher");
        assert!(author.contains(&"--dangerously-skip-permissions".to_string()));

        std::fs::write(dir.path().join("bot-login"), "annette-review[bot]\n").unwrap();
        assert_eq!(
            spec.review_launch.as_ref().unwrap().bot_login().as_deref(),
            Some("annette-review[bot]")
        );
    }

    #[test]
    fn a_review_session_never_starts_without_a_ready_identity_or_with_skipped_permissions() {
        let ready = tempfile::tempdir().unwrap();
        std::fs::write(ready.path().join("ready"), "").unwrap();
        let unready = tempfile::tempdir().unwrap();
        let launches = [
            None,
            Some(ReviewLaunch {
                app: None,
                launcher: "conductor-review-session".into(),
                identity_dir: unready.path().to_path_buf(),
                switch: "/switch".into(),
                checkout_root: "/checkouts".into(),
                reviewer_uid: 1001,
            }),
            Some(ReviewLaunch {
                app: None,
                launcher: "conductor-review-session".into(),
                identity_dir: "/does/not/exist".into(),
                switch: "/switch".into(),
                checkout_root: "/checkouts".into(),
                reviewer_uid: 1001,
            }),
            Some(ReviewLaunch {
                app: None,
                launcher: "conductor-review-session".into(),
                identity_dir: ready.path().to_path_buf(),
                switch: "/switch".into(),
                checkout_root: "/checkouts".into(),
                reviewer_uid: 1001,
            }),
        ];
        for launch in launches {
            for skip_permissions in [true, false] {
                let spec = StartSpec {
                    repo_root: "/r".into(),
                    worktree_root: "/w".into(),
                    claude_bin: "claude".into(),
                    agent: "backend".into(),
                    model: None,
                    model_from_set: false,
                    review_agent: "reviewer".into(),
                    review_model: None,
                    cargo_target_dir: None,
                    review_launch: launch.clone(),
                    skip_permissions,
                    start_timeout: Duration::from_secs(1),
                };
                match spec.for_key(&GroupKey::review("NEX-1").unwrap()) {
                    Ok(review) => {
                        assert!(!review.skip_permissions);
                        assert!(review.review_launch.as_ref().unwrap().is_ready());
                        let argv = session_argv(&review, uuid::Uuid::nil(), true);
                        assert!(!argv.contains(&"--dangerously-skip-permissions".to_string()));
                        assert_eq!(argv[0], "conductor-review-session");
                    }
                    Err(_) => assert!(launch.as_ref().is_none_or(|l| !l.is_ready())),
                }
            }
        }
    }

    #[test]
    fn argv_carries_set_global_or_no_model() {
        let spec = |model: Option<&str>| StartSpec {
            repo_root: "/r".into(),
            worktree_root: "/w".into(),
            claude_bin: "claude".into(),
            agent: "backend".into(),
            model: model.map(str::to_string),
            model_from_set: false,
            review_agent: "reviewer".into(),
            review_model: Some("opus".into()),
            cargo_target_dir: None,
            review_launch: None,
            skip_permissions: false,
            start_timeout: Duration::from_secs(1),
        };
        let id = uuid::Uuid::nil();
        for resume in [false, true] {
            let flag = if resume { "--resume" } else { "--session-id" };
            let with = session_argv(&spec(Some("opus")), id, resume);
            assert_eq!(with[1], flag);
            assert!(with.windows(2).any(|w| w == ["--model", "opus"]));
            assert!(with.contains(&"--agent=backend".to_string()));
            let global = session_argv(&spec(Some("sonnet")), id, resume);
            assert!(global.windows(2).any(|w| w == ["--model", "sonnet"]));
            assert!(!session_argv(&spec(None), id, resume).contains(&"--model".to_string()));
        }
    }
    use clap::Parser;

    #[derive(Parser)]
    struct Probe {
        #[command(flatten)]
        env: SessionEnvArgs,
    }

    fn model_from(args: &[&str]) -> Result<Option<String>, clap::Error> {
        let argv = std::iter::once("probe").chain(args.iter().copied());
        Probe::try_parse_from(argv).map(|p| p.env.resolve().model)
    }

    #[test]
    fn model_flag_is_parsed_and_unset_or_empty_means_none() {
        assert_eq!(
            model_from(&["--model", "sonnet"]).unwrap().as_deref(),
            Some("sonnet")
        );
        assert_eq!(
            model_from(&["--model", "claude-sonnet-5-5"])
                .unwrap()
                .as_deref(),
            Some("claude-sonnet-5-5")
        );
        assert_eq!(
            model_from(&["--model", "opus[1m]"]).unwrap().as_deref(),
            Some("opus[1m]")
        );
        assert_eq!(model_from(&[]).unwrap(), None);
        assert_eq!(model_from(&["--model", ""]).unwrap(), None);
    }

    #[test]
    fn an_empty_review_identity_dir_means_none_not_a_startup_error() {
        for args in [&["--review-identity-dir", ""][..], &[][..]] {
            let argv = std::iter::once("probe").chain(args.iter().copied());
            let probe = Probe::try_parse_from(argv).expect("an empty value must parse");
            assert!(probe.env.resolve().review_launch.is_none());
        }
        let probe = Probe::try_parse_from(["probe", "--review-identity-dir", "/state/id"]).unwrap();
        assert_eq!(
            probe.env.resolve().review_launch.map(|l| l.identity_dir),
            Some(PathBuf::from("/state/id"))
        );
    }

    #[test]
    fn invalid_models_are_rejected() {
        for bad in [
            "Sonnet",
            "-x",
            ".x",
            "a b",
            "a;b",
            "sonnet[2m]",
            "[1m]",
            "a_b",
            "--x",
        ] {
            assert!(parse_model(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(model_from(&["--model=Sonnet"]).is_err());
    }

    use super::*;
    use crate::github::GithubPrComment;
    use crate::linear::LinearIssue;

    fn linear(identifier: &str) -> InboundEvent {
        InboundEvent::LinearIssueTodo {
            issue: LinearIssue {
                identifier: identifier.into(),
                title: "t".into(),
                description: "d".into(),
                labels: vec![],
                session_labels: vec![],
            },
            delivery_id: Some("lin-1".into()),
        }
    }

    fn comment(repo: &str, pr: u64, kind: PrCommentKind) -> InboundEvent {
        InboundEvent::GithubPrComment {
            comment: GithubPrComment {
                repo: repo.into(),
                pr_number: pr,
                comment_id: 9,
                body: "b".into(),
                file_path: None,
                head_ref: None,
                head_repo: None,
                base_repo: None,
            },
            kind,
            delivery_id: None,
        }
    }

    #[test]
    fn event_names_match_the_documented_channel_names() {
        assert_eq!(event_name(&linear("NEX-1")), "issue_todo");
        assert_eq!(
            event_name(&comment("a/b", 1, PrCommentKind::Comment)),
            "pr_comment"
        );
        assert_eq!(
            event_name(&comment("a/b", 1, PrCommentKind::ReviewComment)),
            "pr_review_comment"
        );
    }

    #[test]
    fn prompt_wraps_the_event_in_the_channel_envelope() {
        let prompt = prompt_for(&linear("NEX-42"), None);
        assert!(prompt.starts_with("<channel source=\"webhook\" event=\"issue_todo\">"));
        assert!(prompt.ends_with("</channel>"));
        assert!(prompt.contains("NEX-42"));
    }

    /// Event content reaches an agent running with permissions skipped, so it
    /// must stay inside the envelope and never become an argument.
    #[test]
    fn prompt_is_one_argument_even_when_content_looks_like_flags() {
        let hostile = InboundEvent::LinearIssueTodo {
            issue: LinearIssue {
                identifier: "NEX-1".into(),
                title: "--dangerously-skip-permissions".into(),
                description: "`rm -rf /` $(whoami) --agent=evil".into(),
                labels: vec![],
                session_labels: vec![],
            },
            delivery_id: None,
        };
        let prompt = prompt_for(&hostile, None);
        // Serialised as JSON inside the envelope, not concatenated as arguments.
        assert!(prompt.contains("\\u002d\\u002ddangerously") || prompt.contains("--dangerously"));
        assert!(prompt.starts_with("<channel "));
        assert!(prompt.ends_with("</channel>"));
        // One string; the spawn path passes it via a single Command::arg.
        assert_eq!(prompt.matches("<channel ").count(), 1);
    }

    #[test]
    fn pull_request_groups_are_named_predictably() {
        let key = fallback_key("lassemand/nexus", 153);
        assert_eq!(key, GroupKey::Named("gh-lassemand-nexus-pr-153".into()));
        // And the name is a legal group key, so it can become a path.
        assert_eq!(key.slug(), "gh-lassemand-nexus-pr-153");
    }

    #[test]
    fn repo_names_are_reduced_to_safe_characters() {
        let key = fallback_key("Weird.Org/Repo_Name", 7);
        let GroupKey::Named(name) = key else {
            panic!("expected a named group");
        };
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "unsafe characters survived: {name}"
        );
    }

    #[tokio::test]
    async fn linear_events_keep_their_own_key() {
        // The stub only invents a key for events that lack one.
        let key = PerPullRequestResolver
            .resolve(&linear("NEX-42"))
            .await
            .expect("resolve");
        assert_eq!(key, Some(GroupKey::Issue("NEX-42".into())));
    }

    #[test]
    fn delivery_ids_are_read_from_either_variant() {
        assert_eq!(delivery_id(&linear("NEX-1")), Some("lin-1"));
        assert_eq!(
            delivery_id(&comment("a/b", 1, PrCommentKind::Comment)),
            None
        );
    }

    #[test]
    fn issue_identifier_is_only_present_for_linear() {
        assert_eq!(issue_identifier(&linear("NEX-7")).as_deref(), Some("NEX-7"));
        assert_eq!(
            issue_identifier(&comment("a/b", 1, PrCommentKind::Comment)),
            None
        );
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;

    /// Args with every optional field unset, as clap would produce from defaults.
    fn args() -> DispatchArgs {
        DispatchArgs {
            max_sessions: 5,
            max_live_sessions: 10,
            deliver_timeout_secs: 30,
            env: SessionEnvArgs {
                repo_root: Some(PathBuf::from("/repo")),
                worktree_root: None,
                state_dir: Some(PathBuf::from("/state")),
                claude_bin: "claude".into(),
                agent: "backend".into(),
                model: None,
                review_agent: "reviewer".into(),
                review_model: "opus".into(),
                start_timeout_secs: 60,
                cargo_target_dir: None,
                review_identity_dir: None,
                review_launcher: "conductor-review-session".into(),
                review_switch: "/switch".into(),
                review_checkout_root: None,
                review_uid: 1001,
                review_app_id: None,
                review_app_installation_id: None,
                review_app_key_path: None,
                review_app_helper: "/helper".into(),
                skip_permissions: true,
            },
            run_timeout_min: 120,
            run_timeout_secs: None,
            shutdown_grace_secs: 600,
            github_api_url: "https://api.github.com".into(),
            close_sweep_mins: 30,
            pr_set_close_grace: Duration::from_secs(24 * 3600),
            github_token: None,
            review: ReviewArgs {
                review_enabled: true,
                review_state: "In Review".into(),
                review_max_iterations: 2,
                max_review_sessions: 1,
                review_timeout: Duration::from_secs(45 * 60),
                review_bot_login: None,
                review_label: "review".into(),
                dependency_review_bots: Vec::new(),
                author_bot_login: None,
                review_repo: None,
                ci_poll_interval: Duration::from_secs(60),
                ci_max_wait: Duration::from_secs(2 * 3600),
            },
            resume: ResumeArgs {
                lost_resume_delay: Duration::from_secs(120),
                lost_resume_max: 2,
            },
        }
    }

    #[derive(clap::Parser)]
    struct ResumeProbe {
        #[command(flatten)]
        resume: ResumeArgs,
    }

    #[test]
    fn resume_settings_default_to_the_ticket_and_reject_bad_values() {
        use clap::Parser;
        let d = ResumeProbe::try_parse_from(["p"])
            .unwrap()
            .resume
            .settings();
        assert_eq!(d, ResumeSettings::default());
        assert_eq!(d.delay, Duration::from_secs(120));
        assert_eq!(d.max, 2);
        let s = ResumeProbe::try_parse_from([
            "p",
            "--lost-resume-delay",
            "30s",
            "--lost-resume-max",
            "0",
        ])
        .unwrap()
        .resume
        .settings();
        assert_eq!(s.delay, Duration::from_secs(30));
        assert_eq!(s.max, 0);
        for bad in [
            ["p", "--lost-resume-delay", "0s"],
            ["p", "--lost-resume-delay", "soon"],
            ["p", "--lost-resume-max", "-1"],
            ["p", "--lost-resume-max", "101"],
        ] {
            assert!(ResumeProbe::try_parse_from(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_session_that_moved_on_before_we_looked_still_counts_as_started() {
        let now = chrono::Utc::now();
        let t = Duration::from_secs(60);
        for state in [
            GroupState::Ready {
                pane_pid: 1,
                since: now,
            },
            // The scheduler can claim the group the instant it is Ready.
            GroupState::Delivering {
                since: now,
                event_id: 1,
            },
            GroupState::Busy {
                since: now,
                delivered_event: None,
            },
        ] {
            assert_eq!(start_outcome(Some(state.clone()), t), Ok(()), "{state:?}");
        }
        assert!(start_outcome(Some(GroupState::NoSession), t).is_err());
        assert!(start_outcome(None, t).unwrap_err().contains("60s"));
    }

    #[test]
    fn tmux_limits_default_from_the_args() {
        let c = args().into_config();
        assert_eq!(c.max_live_sessions, 10);
        assert_eq!(c.start_timeout, Duration::from_secs(60));
        assert_eq!(c.deliver_timeout, Duration::from_secs(30));
    }

    #[test]
    fn cargo_target_dir_is_shared_only_when_configured() {
        let mut spec = args().into_config().start_spec();
        let wt = Path::new("/data/worktrees/set");
        assert_eq!(cargo_target_dir(&spec, wt), wt.join("target"));
        spec.cargo_target_dir = Some("/data/target".into());
        assert_eq!(cargo_target_dir(&spec, wt), PathBuf::from("/data/target"));

        let mut a = args();
        a.env.cargo_target_dir = Some(PathBuf::new());
        assert_eq!(a.into_config().cargo_target_dir, None);
    }

    #[test]
    fn worktree_root_defaults_under_the_state_dir() {
        let config = args().into_config();
        assert_eq!(config.worktree_root, PathBuf::from("/state/worktrees"));
    }

    #[test]
    fn an_explicit_worktree_root_wins() {
        let mut a = args();
        a.env.worktree_root = Some(PathBuf::from("/data/worktrees"));
        assert_eq!(
            a.into_config().worktree_root,
            PathBuf::from("/data/worktrees")
        );
    }

    #[test]
    fn minutes_are_used_unless_seconds_are_given() {
        assert_eq!(
            args().into_config().run_timeout,
            Duration::from_secs(120 * 60)
        );

        // Seconds win, which is what lets a test avoid waiting minutes.
        let mut a = args();
        a.run_timeout_secs = Some(2);
        assert_eq!(a.into_config().run_timeout, Duration::from_secs(2));
    }

    #[test]
    fn an_absurd_timeout_saturates_rather_than_overflowing() {
        let mut a = args();
        a.run_timeout_min = u64::MAX;
        // Would panic in debug on a plain multiply.
        let _ = a.into_config().run_timeout;
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;
    use crate::linear_api::LinearApiError;
    use crate::recovery::LostCause;
    use crate::registry::tests_support::{epoch, linear_event, FakeClock};
    use crate::review::ReviewIssue;
    use sqlx::PgPool;

    /// Linear answering with one state for every issue, or an error.
    struct FakeLinear {
        state: Option<&'static str>,
        comments: StdMutex<Vec<(String, String)>>,
    }

    impl FakeLinear {
        fn new(state: Option<&'static str>) -> Self {
            FakeLinear {
                state,
                comments: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl ReviewLinear for FakeLinear {
        async fn issue(&self, id: &str) -> Result<Option<ReviewIssue>, LinearApiError> {
            let state = self.state.ok_or(LinearApiError::Status(503))?;
            Ok(Some(ReviewIssue {
                id: format!("uuid-{id}"),
                identifier: id.to_string(),
                url: String::new(),
                state_name: state.to_string(),
                team_id: "team".into(),
                attachment_urls: vec![],
                labels: vec![],
                updated_at: None,
                trashed: false,
            }))
        }
        async fn comment(&self, issue_id: &str, body: &str) -> Result<(), LinearApiError> {
            self.comments
                .lock()
                .unwrap()
                .push((issue_id.to_string(), body.to_string()));
            Ok(())
        }
        async fn move_to_todo(&self, _: &ReviewIssue) -> Result<(), LinearApiError> {
            Ok(())
        }
        async fn move_to_state(&self, _: &ReviewIssue, _: &str) -> Result<(), LinearApiError> {
            Ok(())
        }
    }

    /// A set whose task was lost, leaving one queued resume; returns its id.
    async fn lost_set(reg: &Registry, key: &GroupKey) -> i64 {
        let mut txn = reg.begin().await.unwrap();
        txn.session_for_dispatch(key).await.unwrap();
        txn.enqueue(key, &linear_event("NEX-1", &["set"]))
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let task: i64 = sqlx::query_scalar("SELECT MAX(id) FROM pending_events")
            .fetch_one(reg.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE session_groups SET state = $2 WHERE slug = $1")
            .bind(key.slug())
            .bind(sqlx::types::Json(GroupState::Busy {
                since: epoch(),
                delivered_event: Some(task),
            }))
            .execute(reg.pool())
            .await
            .unwrap();
        let mut txn = reg.begin().await.unwrap();
        txn.mark_session_gone(key, LostCause::PodRestart, chrono::Duration::zero())
            .await
            .unwrap();
        txn.commit().await.unwrap();
        let g = reg.group_by_slug(&key.slug()).await.unwrap().unwrap();
        assert_eq!(g.pending.len(), 1);
        g.pending[0].id
    }

    async fn queued(reg: &Registry, key: &GroupKey) -> Vec<QueuedEvent> {
        reg.group_by_slug(&key.slug())
            .await
            .unwrap()
            .unwrap()
            .pending
            .into()
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_issue_that_moved_on_drops_the_resume(pool: PgPool) {
        for state in ["Done", "Canceled", "In Review", "Backlog"] {
            let reg = Registry::new(pool.clone(), FakeClock::new(epoch()), 7);
            let key = GroupKey::Named(format!("set-{}", state.to_lowercase().replace(' ', "-")));
            let id = lost_set(&reg, &key).await;
            let linear = FakeLinear::new(Some(state));
            let check = verify_resume(&reg, Some(&linear), &key, id, Some("NEX-1"))
                .await
                .unwrap();
            assert!(
                matches!(check, ResumeCheck::Dropped(_)),
                "{state}: {check:?}"
            );
            assert!(queued(&reg, &key).await.is_empty(), "{state}");
            assert!(linear.comments.lock().unwrap().is_empty(), "{state}");
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_issue_still_in_progress_or_todo_is_resumed(pool: PgPool) {
        for state in ["In Progress", "Todo"] {
            let reg = Registry::new(pool.clone(), FakeClock::new(epoch()), 7);
            let key = GroupKey::Named(format!("set-{}", state.to_lowercase().replace(' ', "-")));
            let id = lost_set(&reg, &key).await;
            let check = verify_resume(
                &reg,
                Some(&FakeLinear::new(Some(state))),
                &key,
                id,
                Some("NEX-1"),
            )
            .await
            .unwrap();
            assert_eq!(check, ResumeCheck::Resume, "{state}");
            assert!(matches!(
                queued(&reg, &key).await[0].event,
                InboundEvent::ResumeLost { checked: true, .. }
            ));
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_linear_error_keeps_the_resume_queued_and_unchecked(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), 7);
        let key = GroupKey::Named("set".into());
        let id = lost_set(&reg, &key).await;
        let check = verify_resume(&reg, Some(&FakeLinear::new(None)), &key, id, Some("NEX-1"))
            .await
            .unwrap();
        assert!(matches!(check, ResumeCheck::Retry(_)), "{check:?}");
        let q = queued(&reg, &key).await;
        assert_eq!(q.len(), 1);
        assert!(matches!(
            q[0].event,
            InboundEvent::ResumeLost { checked: false, .. }
        ));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn without_linear_the_resume_goes_ahead(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(epoch()), 7);
        let key = GroupKey::Named("set".into());
        let id = lost_set(&reg, &key).await;
        assert_eq!(
            verify_resume(&reg, None, &key, id, Some("NEX-1"))
                .await
                .unwrap(),
            ResumeCheck::Resume
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn recovery_comments_are_posted_once_and_kept_on_failure(pool: PgPool) {
        let reg = Registry::new(pool, FakeClock::new(chrono::Utc::now()), 7);
        lost_set(&reg, &GroupKey::Named("set".into())).await;
        assert!(!post_notices(&reg, Some(&FakeLinear::new(None)))
            .await
            .unwrap());
        assert_eq!(reg.recovery_notices(10).await.unwrap().len(), 1);

        let linear = FakeLinear::new(Some("In Progress"));
        assert!(post_notices(&reg, Some(&linear)).await.unwrap());
        assert!(post_notices(&reg, Some(&linear)).await.unwrap());
        let comments = linear.comments.lock().unwrap().clone();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].0, "uuid-NEX-1");
        assert!(comments[0]
            .1
            .starts_with("Run interrupted (pod restart) at "));
        assert!(reg.recovery_notices(10).await.unwrap().is_empty());
    }

    #[test]
    fn a_failing_linear_check_backs_off_to_a_cap() {
        let waits: Vec<u64> = (1..=8).map(|n| resume_check_backoff(n).as_secs()).collect();
        assert_eq!(waits, [30, 60, 120, 240, 300, 300, 300, 300]);
        assert_eq!(resume_check_backoff(0).as_secs(), 30);
        assert_eq!(resume_check_backoff(u32::MAX).as_secs(), 300);
    }

    #[test]
    fn a_resume_prompt_puts_the_preamble_before_the_original_task() {
        let todo = linear_event("NEX-4", &[]);
        let resume = InboundEvent::ResumeLost {
            original: Box::new(todo.clone()),
            issue: Some("NEX-4".into()),
            cause: LostCause::SessionVanished,
            attempt: 1,
            max: 2,
            lost_at: epoch(),
            not_before: epoch(),
            checked: true,
            fresh_fallback: false,
        };
        let prompt = prompt_for(&resume, Some("feature/NEX-4-x"));
        let original = prompt_for(&todo, None);
        assert!(
            prompt.starts_with("<conductor-resume issue=\"NEX-4\""),
            "{prompt}"
        );
        assert!(prompt.ends_with(&original), "{prompt}");
        assert!(prompt.contains("gh pr list --head feature/NEX-4-x"));
        assert!(original.starts_with("<channel source=\"webhook\" event=\"issue_todo\">"));
    }
}
