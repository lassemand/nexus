//! Webhook receiver for Linear and GitHub events.
//!
//! `conductor` runs as an ordinary long-running service on the cluster. It
//! reads webhooks from Kafka ([`consumer`]), where [`relay`] wrote them, or
//! accepts them over HTTP ([`http`]), reduces them to [`InboundEvent`]s, and
//! hands those to the dispatcher. Unlike the `mcp` crate it replaces, it is not a child of
//! any Claude Code session, so its lifetime is independent of any consumer and it
//! can eventually serve several sessions at once.
//!
//! Events are dispatched by [`dispatcher::Dispatcher`], one Claude Code session
//! per group, each in its own git worktree. [`sessions`] is the operator's view
//! of those sessions.

pub mod agents;
pub mod architect;
pub mod cache_sweep;
pub mod closing;
pub mod consumer;
pub mod credential;
pub mod dispatcher;
pub mod github;
pub mod github_api;
pub mod hooks;
pub mod http;
pub mod intake;
pub mod linear;
pub mod linear_api;
pub mod linear_oauth;
pub mod pr_sets;
pub mod recovery;
pub mod registry;
pub mod relay;
pub mod resolve;
pub mod review;
pub mod sessions;
pub mod tmux;

use serde::{Deserialize, Serialize};

use github::{DependencyReviewLabel, GithubPrComment, PrCommentKind, ReviewCommand};
use linear::{ClosedIssue, IssueStateChange, LinearIssue};
use review::dependency::DependencyReviewRequest;
use review::main_ci::RangePull;
use review::pr_checks::FailedRun;
use review::ReviewRequest;

/// A webhook that was accepted and parsed, ready to be acted on.
///
/// `delivery_id` carries the provider's delivery header, by which redelivered
/// webhooks are deduplicated. It is `None` when the header was absent,
/// which is not treated as an error.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum InboundEvent {
    /// A Linear issue that just transitioned into `Todo`.
    LinearIssueTodo {
        issue: LinearIssue,
        delivery_id: Option<String>,
    },
    /// A Linear issue that became completed, canceled or was removed.
    LinearIssueClosed {
        issue: ClosedIssue,
        delivery_id: Option<String>,
    },
    /// A comment from a watched user on a pull request.
    GithubPrComment {
        comment: GithubPrComment,
        kind: PrCommentKind,
        delivery_id: Option<String>,
    },
    /// Any real state transition of a Linear issue. Drives automatic reviews:
    /// entering the review state starts one, leaving it cancels a running one.
    LinearIssueStateChanged {
        change: IssueStateChange,
        delivery_id: Option<String>,
    },
    /// A `/review` comment from a watched user on a pull request.
    ReviewCommand {
        command: ReviewCommand,
        delivery_id: Option<String>,
    },
    /// A check suite or check run finished on a commit. Drives the CI gate's
    /// re-check of watched issues.
    GithubChecksCompleted {
        repo: String,
        head_sha: String,
        /// Pull requests GitHub names for the commit; may be empty.
        #[serde(default)]
        pr_numbers: Vec<u64>,
        delivery_id: Option<String>,
    },
    /// A check suite finished on `main`: CI on `main` is looked at now rather
    /// than at the next poll.
    GithubMainChecksCompleted { repo: String },
    /// `CI` failed on `main`, also after a re-run. Queued by conductor for the
    /// set of the one pull request in the range that has a live set.
    MainChecksFailed {
        repo: String,
        sha: String,
        run_url: String,
        failed: Vec<FailedRun>,
        /// The pull requests merged since `main` was last green.
        prs: Vec<RangePull>,
    },
    /// A pull request left draft (`ready_for_review`): a new chance to promote
    /// its head.
    GithubPrReady {
        repo: String,
        pr_number: u64,
        head_sha: String,
        delivery_id: Option<String>,
    },
    /// A pull request Dependabot opened was merged or closed: its open
    /// architect ticket is told.
    DependabotPrClosed {
        repo: String,
        pr_number: u64,
        merged: bool,
        delivery_id: Option<String>,
    },
    /// A run of a workflow finished. The architect looks at those that
    /// release images.
    WorkflowRunCompleted {
        repo: String,
        run: github_api::types::WorkflowRun,
        delivery_id: Option<String>,
    },
    /// Every check on a pull request's head finished and at least one failed.
    /// Queued by conductor for the set that owns the branch.
    PrChecksFailed {
        repo: String,
        pr_number: u64,
        head_ref: String,
        head_sha: String,
        issue: String,
        failed: Vec<FailedRun>,
    },
    /// Every check on a draft pull request's head passed. Queued by conductor
    /// for the set that owns the branch.
    PrChecksPassed {
        repo: String,
        pr_number: u64,
        head_ref: String,
        head_sha: String,
        issue: String,
    },
    /// Annette posted a review the author has not answered: an approval with
    /// non-blocking findings, or a discarded verdict. Queued by conductor for
    /// the set that owns the branch; changes no state.
    ReviewFeedback {
        repo: String,
        pr_number: u64,
        head_sha: String,
        review_id: u64,
        review_url: String,
        blocking: u32,
        non_blocking: u32,
        verdict: String,
        issue: String,
        /// Why the verdict was discarded; `None` for a live approval.
        discarded: Option<String>,
    },
    /// A push to a pull request (a new head). Resets a CI watch.
    GithubPrPushed {
        repo: String,
        pr_number: u64,
        head_sha: String,
        delivery_id: Option<String>,
    },
    /// A review to run, queued in a review set. Never comes from a webhook.
    ReviewRequested { request: ReviewRequest },
    /// The review label, added to a pull request by someone who is not a
    /// watched user. Starts a dependency review when it qualifies.
    DependencyReviewLabelled {
        label: DependencyReviewLabel,
        delivery_id: Option<String>,
    },
    /// A dependency review to run, queued in its review set. Never comes from
    /// a webhook.
    DependencyReviewRequested { request: DependencyReviewRequest },
    /// A turn lost to a pod restart or a vanished session, queued again by
    /// conductor at the front of its set's queue (NEX-323). Never comes from a
    /// webhook.
    ResumeLost {
        /// The event the lost turn was working on (never itself a resume).
        original: Box<InboundEvent>,
        /// The Linear issue checked before delivery and commented on; `None`
        /// for a pull request comment.
        issue: Option<String>,
        cause: recovery::LostCause,
        /// Which resume this is, from 1.
        attempt: u32,
        /// The limit when it was queued.
        max: u32,
        lost_at: chrono::DateTime<chrono::Utc>,
        /// Not delivered before this instant.
        not_before: chrono::DateTime<chrono::Utc>,
        /// Whether Linear said the issue may still be resumed.
        #[serde(default)]
        checked: bool,
        /// Whether a fresh session was already tried after `--resume` failed.
        #[serde(default)]
        fresh_fallback: bool,
    },
}

/// What became of an event handed to an [`EventAcceptor`], worst last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Accepted {
    /// The work is done or safely queued, or there is nothing to do.
    Done,
    /// The event can never be handled, so it is given up.
    Dropped,
    /// The database could not be read or written; the event must be handed
    /// over again.
    Retry,
    /// Conductor began shutting down before the work was done; it is the next
    /// process's.
    Deferred,
}

impl Accepted {
    /// What a failed write of an event's own data means. Data the database
    /// refuses (SQLSTATE class 22, such as a NUL character in JSON) is refused
    /// every time, so handing the event over again would only hold up the ones
    /// behind it.
    pub(crate) fn after_write_error(error: &sqlx::Error) -> Self {
        let refused = error
            .as_database_error()
            .and_then(|e| e.code())
            .is_some_and(|code| code.starts_with("22"));
        if refused {
            tracing::error!(%error, "the database refuses this event's data; the event is dropped");
            return Accepted::Dropped;
        }
        Accepted::Retry
    }
}

/// Accepts events one at a time and says when each is safe to forget.
#[async_trait::async_trait]
pub trait EventAcceptor: Send + Sync + 'static {
    /// Handles `event` and reports whether it may be forgotten.
    async fn accept(&self, event: InboundEvent) -> Accepted;
}

/// Destination for accepted events.
///
/// Implementations must not block: the HTTP handler hands events over on a
/// detached task so the webhook sender is never made to wait, and long work here
/// would instead pile up tasks.
pub trait EventSink: Send + Sync + 'static {
    /// Accepts an event. Failures are the sink's own to handle and report.
    fn submit(&self, event: InboundEvent);
}

/// Sink that records one log line per event and does nothing else.
///
/// Placeholder until dispatch exists, and useful on its own for confirming that
/// webhooks arrive and that the transition filter behaves as expected.
pub struct LogSink;

impl InboundEvent {
    /// Whether the review orchestration handles this event. Such an event can
    /// take minutes and is independent of the others, so it never runs in
    /// line with the dispatcher's, which are handled in order.
    pub fn is_for_reviews(&self) -> bool {
        matches!(
            self,
            InboundEvent::LinearIssueStateChanged { .. }
                | InboundEvent::ReviewCommand { .. }
                | InboundEvent::GithubChecksCompleted { .. }
                | InboundEvent::GithubMainChecksCompleted { .. }
                | InboundEvent::GithubPrPushed { .. }
                | InboundEvent::GithubPrReady { .. }
                | InboundEvent::DependabotPrClosed { .. }
                | InboundEvent::WorkflowRunCompleted { .. }
                | InboundEvent::DependencyReviewLabelled { .. }
        )
    }
}

impl EventSink for LogSink {
    fn submit(&self, event: InboundEvent) {
        match event {
            InboundEvent::LinearIssueTodo { issue, delivery_id } => {
                tracing::info!(
                    identifier = %issue.identifier,
                    title = %issue.title,
                    labels = ?issue.labels,
                    session_labels = ?issue.session_labels,
                    delivery_id = ?delivery_id,
                    "linear issue entered Todo"
                );
            }
            InboundEvent::LinearIssueClosed { issue, delivery_id } => {
                tracing::info!(
                    identifier = %issue.identifier,
                    kind = ?issue.kind,
                    session_labels = ?issue.session_labels,
                    delivery_id = ?delivery_id,
                    "linear issue closed"
                );
            }
            InboundEvent::GithubPrComment {
                comment,
                kind,
                delivery_id,
            } => {
                tracing::info!(
                    kind = kind.as_str(),
                    repo = %comment.repo,
                    pr_number = comment.pr_number,
                    comment_id = comment.comment_id,
                    file_path = ?comment.file_path,
                    delivery_id = ?delivery_id,
                    "github pull request comment"
                );
            }
            InboundEvent::LinearIssueStateChanged {
                change,
                delivery_id,
            } => {
                tracing::info!(
                    identifier = %change.identifier,
                    state = %change.state_name,
                    delivery_id = ?delivery_id,
                    "linear issue changed state"
                );
            }
            InboundEvent::ReviewCommand {
                command,
                delivery_id,
            } => {
                tracing::info!(
                    repo = %command.repo,
                    pr_number = command.pr_number,
                    delivery_id = ?delivery_id,
                    "review requested on a pull request"
                );
            }
            InboundEvent::GithubChecksCompleted {
                repo,
                head_sha,
                delivery_id,
                ..
            } => {
                tracing::info!(%repo, %head_sha, delivery_id = ?delivery_id, "github checks completed");
            }
            InboundEvent::GithubMainChecksCompleted { repo } => {
                tracing::info!(%repo, "github checks completed on main");
            }
            InboundEvent::MainChecksFailed { repo, sha, .. } => {
                tracing::info!(%repo, %sha, "CI failed on main");
            }
            InboundEvent::GithubPrReady {
                repo,
                pr_number,
                head_sha,
                delivery_id,
            } => {
                tracing::info!(%repo, pr_number, %head_sha, delivery_id = ?delivery_id, "github pull request ready for review");
            }
            InboundEvent::DependabotPrClosed {
                repo,
                pr_number,
                merged,
                delivery_id,
            } => {
                tracing::info!(%repo, pr_number, merged, delivery_id = ?delivery_id, "dependabot pull request closed");
            }
            InboundEvent::WorkflowRunCompleted {
                repo,
                run,
                delivery_id,
            } => {
                tracing::info!(%repo, run = run.id, path = %run.path, delivery_id = ?delivery_id, "workflow run completed");
            }
            InboundEvent::PrChecksFailed {
                repo, pr_number, ..
            } => {
                tracing::info!(%repo, pr_number, "pull request checks failed");
            }
            InboundEvent::PrChecksPassed {
                repo, pr_number, ..
            } => {
                tracing::info!(%repo, pr_number, "pull request checks passed");
            }
            InboundEvent::ReviewFeedback {
                repo,
                pr_number,
                review_id,
                ..
            } => {
                tracing::info!(%repo, pr_number, review_id, "review feedback");
            }
            InboundEvent::GithubPrPushed {
                repo,
                pr_number,
                head_sha,
                delivery_id,
            } => {
                tracing::info!(%repo, pr_number, %head_sha, delivery_id = ?delivery_id, "github pull request pushed");
            }
            InboundEvent::ReviewRequested { request } => {
                tracing::info!(identifier = %request.identifier, "review queued");
            }
            InboundEvent::DependencyReviewLabelled { label, delivery_id } => {
                tracing::info!(repo = %label.repo, pr_number = label.pr_number, sender = %label.sender, delivery_id = ?delivery_id, "review label added");
            }
            InboundEvent::DependencyReviewRequested { request } => {
                tracing::info!(repo = %request.pr.repo, pr_number = request.pr.number, "dependency review queued");
            }
            InboundEvent::ResumeLost { issue, attempt, .. } => {
                tracing::info!(issue = ?issue, attempt, "lost turn queued to resume");
            }
        }
    }
}

/// Resolves on SIGTERM (how Kubernetes asks a pod to stop) or Ctrl-C.
pub async fn wait_for_termination() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "cannot listen for SIGTERM");
                return std::future::pending().await;
            }
        };
        tokio::select! {
            _ = term.recv() => tracing::info!("SIGTERM received"),
            _ = tokio::signal::ctrl_c() => tracing::info!("interrupt received"),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
