//! Acting on finished CI of a pull request.
//!
//! When every check run on the head of an open pull request has completed,
//! conductor, not the agent, decides what happens next. On a ready pull
//! request, green moves the issue to In Review (the move goes through the CI
//! gate and starts the automatic review) and red wakes the set that owns the
//! branch with `pr_checks_failed`. On a draft, both outcomes wake the set
//! (`pr_checks_passed` or `pr_checks_failed`) and nothing is moved.
//!
//! # An issue in In Review
//!
//! Its pull request still gets new heads. Only a head whose checks completed
//! after the issue entered In Review is acted on; an older one belongs to the
//! CI gate. Red, ready or draft, moves the issue to In Progress with a Linear
//! comment and wakes the set with `pr_checks_failed`. An `ignored` record of the
//! head is forgotten first, then the move is made, then the event is queued: a
//! Linear error queues and records nothing, and a failure after the move leaves
//! an unrecorded red head on an In Progress issue, which the next poll wakes
//! for.
//! It is not a send-back, and a review still running is discarded because the
//! issue left review. Green on a draft wakes the set with `pr_checks_passed`
//! and moves nothing. Green on a ready pull request is `ignored`.
//!
//! # Once per head
//!
//! At most one action is taken per `(repo, pr_number, head_sha)`: the action
//! is recorded in `pr_checks_actions`, in the same transaction that queues a
//! wake-up. A head recorded `woken_passed` or `woken_failed` may still be
//! promoted later, by `ready_for_review`, by a check event or by the poll when
//! its pull request is ready and green (a move, never a second wake-up); the
//! poll re-reads such a head every interval until it is promoted, retargeted
//! `not_promotable`, or replaced by a new head. A head recorded `ignored` was
//! never woken for: it is read again too, and acted on once it qualifies under
//! "An issue in In Review" above, for example when a late check turns it red.
//!
//! A promotion is recorded as `promoting` before the Linear move and as
//! `promoted` after it. A pass that finds `promoting` outside another pass was
//! preceded by one that a crash cut short: it makes the move if the issue still
//! qualifies, and otherwise (the move was made, or someone moved the issue)
//! only records `promoted`.
//!
//! A head is promoted only when no review has sent it back and its checks
//! completed after the issue entered its current state; see
//! [`Reviews::promotable`]. The issue's other open pull requests must be ready
//! and green too; until then nothing is recorded, so every poll looks again.
//!
//! Nothing is done once the pod shuts down: the webhook of a move would be
//! lost, so the next pod acts.
//!
//! # The owning set
//!
//! The owner is the set that recorded the pull request's head branch. When no
//! set has, the owner is found through the pull request's Linear issue (the
//! `NEX-<n>` in its branch or body, else the issue that has the pull request
//! as an attachment): the set that issue is dispatched to, by its `session:`
//! label or `linear-<key>`, if that set exists. The branch is then recorded
//! on the set, so the next lookup is direct. A pull request with finished
//! checks and no owner is counted `no_owner` and logged once per head, and
//! after [`UNOWNED_NOTICE_AFTER`] its open issue gets one Linear comment, once
//! per pull request. An unowned head is looked up through Linear again only
//! every [`UNOWNED_RECHECK`]; the branch lookup runs at every poll.
//!
//! A pull request by Dependabot has no issue and usually no set. Without an
//! owning set its finished checks go to [`crate::architect`], which files a
//! ticket when one is needed; it is never counted `no_owner`. Once a set works
//! on its branch, that set is woken like any other owner.

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::ci_gate::{
    classify, closed_state, red_in_review_comment, CheckRun, CommitChecks, IN_PROGRESS_STATE,
};
use super::{issue_key_from_pr, store, PullRequest, ReviewIssue, Reviews};
use crate::architect::{is_dependabot, Noted};
use crate::linear_api::LinearApiError;
use crate::registry::{issue_group_key, GroupKey};
use crate::resolve::owning_set;
use crate::{Accepted, InboundEvent};

/// Linear state a send-back or a hand move leaves an issue in.
pub const TODO_STATE: &str = "Todo";

/// How long a pull request with finished checks stays without an owner
/// before its issue gets the one Linear comment about it.
pub const UNOWNED_NOTICE_AFTER: chrono::Duration = chrono::Duration::minutes(30);

/// How often a head found unowned is looked up through Linear again. A branch
/// a set records in the meantime is still found at the next poll.
pub const UNOWNED_RECHECK: chrono::Duration = chrono::Duration::minutes(10);

/// Why a pull request's owning set and issue were not found.
enum OwnerMiss {
    /// No set owns the pull request; the issue, when one was found.
    NoSet(Option<Box<ReviewIssue>>),
    /// A set owns the branch, but no issue owns the pull request.
    NoIssue,
    /// This head was found unowned through Linear less than
    /// [`UNOWNED_RECHECK`] ago; not looked up again yet.
    Recent,
    /// Linear could not be read.
    Linear,
    /// The database could not be read or written.
    Database,
}

/// One failed check run, as the `pr_checks_failed` event carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedRun {
    /// Name of the check run.
    pub name: String,
    /// Link to the run's page and log.
    pub html_url: String,
}

/// What looking at one pull request's checks led to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrChecksOutcome {
    /// The issue was moved to In Review.
    Promoted,
    /// The owning set was woken with `pr_checks_failed`.
    WokenFailed,
    /// The owning set was woken with `pr_checks_passed`.
    WokenPassed,
    /// Green, but the head was sent back, or its checks completed before the
    /// issue entered its current state, or the issue is in another state.
    NotPromotable,
    /// The issue is in the CI gate's watch; the gate acts.
    GateWatching,
    /// The head already has a recorded action.
    Duplicate,
    /// The head is no longer the pull request's head.
    Stale,
    /// No set owns the branch, or no issue owns the pull request.
    NoOwner,
    /// GitHub could not be read.
    GithubError,
    /// The pull request or its issue is not one conductor acts on: closed, a
    /// fork, or a head of an issue in review that is green and ready or whose
    /// checks completed before the issue entered review.
    Ignored,
    /// Linear could not be read or written; the poll tries again.
    LinearError,
    /// A Dependabot pull request without an owning set got an architect job.
    ArchitectQueued,
    /// Green, but another pull request of the issue is a draft, is not green
    /// or cannot be read. Nothing is recorded, so the poll tries again.
    Waiting,
    /// The pod is shutting down; the next one acts.
    ShuttingDown,
    /// The database could not be read or written; the poll tries again.
    DatabaseError,
    /// Nothing to do yet: checks unfinished.
    Idle,
}

impl PrChecksOutcome {
    fn label(self) -> Option<&'static str> {
        Some(match self {
            PrChecksOutcome::Promoted => "promoted",
            PrChecksOutcome::WokenFailed => "woken_failed",
            PrChecksOutcome::WokenPassed => "woken_passed",
            PrChecksOutcome::NotPromotable => "not_promotable",
            PrChecksOutcome::GateWatching => "gate_watching",
            PrChecksOutcome::Duplicate => "duplicate",
            PrChecksOutcome::Stale => "stale",
            PrChecksOutcome::NoOwner => "no_owner",
            PrChecksOutcome::GithubError => "github_error",
            PrChecksOutcome::Ignored => "ignored",
            PrChecksOutcome::LinearError => "linear_error",
            PrChecksOutcome::ArchitectQueued => "architect_queued",
            PrChecksOutcome::Waiting
            | PrChecksOutcome::ShuttingDown
            | PrChecksOutcome::DatabaseError
            | PrChecksOutcome::Idle => return None,
        })
    }

    /// Whether the webhook that led here may be forgotten.
    pub(super) fn accepted(self) -> Accepted {
        match self {
            PrChecksOutcome::DatabaseError => Accepted::Retry,
            PrChecksOutcome::ShuttingDown => Accepted::Deferred,
            _ => Accepted::Done,
        }
    }
}

/// Counts an outcome. `no_owner` is not counted here: it is counted once per
/// head, where it is logged.
fn count(outcome: PrChecksOutcome) -> PrChecksOutcome {
    if outcome == PrChecksOutcome::NoOwner {
        return outcome;
    }
    if let Some(label) = outcome.label() {
        metrics::counter!("conductor_pr_checks_total", "outcome" => label).increment(1);
    }
    outcome
}

/// Counts a wake-up for a head whose issue was in review.
fn count_in_review(outcome: PrChecksOutcome) {
    if let (PrChecksOutcome::WokenFailed | PrChecksOutcome::WokenPassed, Some(label)) =
        (outcome, outcome.label())
    {
        metrics::counter!("conductor_pr_checks_in_review_total", "outcome" => label).increment(1);
    }
}

/// Recorded before a promotion's Linear move; `promoted` replaces it after.
const PROMOTING: &str = "promoting";

fn may_promote(action: &str) -> bool {
    matches!(action, "woken_passed" | "woken_failed" | "not_promotable")
}

/// Whether a head with this recorded action was left alone without waking
/// anyone, so it may still be acted on while its issue is in review.
fn may_wake(action: &str) -> bool {
    action == "ignored"
}

impl Reviews {
    /// A pull request left draft: a new chance to promote its head.
    pub(super) async fn on_pr_ready(&self, repo: &str, pr_number: u64, head_sha: &str) -> Accepted {
        if self.stopping() {
            return Accepted::Deferred;
        }
        let outcome = self.check_pr(repo, pr_number, Some(head_sha), true).await;
        tracing::info!(%repo, pr = pr_number, ?outcome, "pull request ready for review handled");
        outcome.accepted()
    }

    /// Looks at one pull request's checks and acts. `head_hint` is the head
    /// the triggering event named, which must still be the head. `ready_event`
    /// is set for `ready_for_review`, which may promote a head already woken
    /// for.
    pub(super) async fn check_pr(
        &self,
        repo: &str,
        number: u64,
        head_hint: Option<&str>,
        ready_event: bool,
    ) -> PrChecksOutcome {
        if self
            .config
            .repo
            .as_deref()
            .is_some_and(|ours| !ours.eq_ignore_ascii_case(repo))
        {
            return count(PrChecksOutcome::Ignored);
        }
        let _guard = self.pr_checks_lock.lock().await;
        if let (Some(head), false) = (head_hint, ready_event) {
            if matches!(
                store::head_action(self.registry.pool(), repo, number, head).await,
                Ok(Some(a)) if !may_promote(&a) && !may_wake(&a) && a != PROMOTING
            ) {
                return count(PrChecksOutcome::Duplicate);
            }
        }
        let pr = match self.github.pull_request(repo, number).await {
            Ok(pr) => pr,
            Err(e) => {
                tracing::warn!(%repo, pr = number, error = %e, "cannot read the pull request for its checks");
                return count(PrChecksOutcome::GithubError);
            }
        };
        count(self.check_loaded_pr(&pr, head_hint, ready_event).await)
    }

    /// Checks every open pull request of the reviewed repository whose head
    /// has no recorded action, or is recorded `ignored` or `promoting`, or is not a draft and
    /// is recorded `woken_passed` or `woken_failed`: the fallback for a lost
    /// webhook, and the retry of an owner lookup that found none or failed on
    /// Linear. One list call per hundred open pull requests, then one check
    /// run read per such pull request, and Linear reads only once its checks
    /// have finished.
    pub(super) async fn poll_pr_checks(&self) {
        let Some(repo) = self.config.repo.clone() else {
            return;
        };
        let prs = match self.github.open_pull_requests(&repo).await {
            Ok(prs) => prs,
            Err(e) => {
                tracing::warn!(%repo, error = %e, "cannot list the open pull requests");
                count(PrChecksOutcome::GithubError);
                return;
            }
        };
        for pr in prs {
            if self.stopping() {
                return;
            }
            match store::head_action(self.registry.pool(), &pr.repo, pr.number, &pr.head_sha).await
            {
                Ok(None) => {}
                Ok(Some(a))
                    if may_wake(&a)
                        || a == PROMOTING
                        || (!pr.draft && matches!(a.as_str(), "woken_passed" | "woken_failed")) => {
                }
                Ok(Some(_)) | Err(_) => continue,
            }
            let _guard = self.pr_checks_lock.lock().await;
            let outcome = self.check_loaded_pr(&pr, None, false).await;
            if matches!(
                outcome,
                PrChecksOutcome::Promoted
                    | PrChecksOutcome::WokenFailed
                    | PrChecksOutcome::WokenPassed
                    | PrChecksOutcome::NotPromotable
                    | PrChecksOutcome::LinearError
                    | PrChecksOutcome::ArchitectQueued
            ) {
                count(outcome);
            }
            if !matches!(
                outcome,
                PrChecksOutcome::Idle
                    | PrChecksOutcome::NoOwner
                    | PrChecksOutcome::Duplicate
                    | PrChecksOutcome::Waiting
                    | PrChecksOutcome::ShuttingDown
                    | PrChecksOutcome::DatabaseError
            ) {
                tracing::info!(repo = %pr.repo, pr = pr.number, ?outcome, "pull request checks handled by the poll");
            }
        }
    }

    async fn check_loaded_pr(
        &self,
        pr: &PullRequest,
        head_hint: Option<&str>,
        ready_event: bool,
    ) -> PrChecksOutcome {
        if self.stopping() {
            return PrChecksOutcome::ShuttingDown;
        }
        if !pr.open {
            return PrChecksOutcome::Ignored;
        }
        if head_hint.is_some_and(|h| !h.eq_ignore_ascii_case(&pr.head_sha)) {
            return PrChecksOutcome::Stale;
        }
        if let (Some(head), Some(base)) = (&pr.head_repo, &pr.base_repo) {
            if !head.eq_ignore_ascii_case(base) {
                return PrChecksOutcome::Ignored;
            }
        }
        let dependabot = is_dependabot(pr);
        if dependabot && owning_set(&self.registry, &pr.head_ref).await.is_none() {
            return self.check_dependabot(pr).await;
        }
        let pool = self.registry.pool();
        let prior = match store::head_action(pool, &pr.repo, pr.number, &pr.head_sha).await {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(error = %e, "cannot read the recorded pull request actions");
                return PrChecksOutcome::DatabaseError;
            }
        };
        let cut_short = prior.as_deref() == Some(PROMOTING);
        let prior = prior.filter(|_| !cut_short);
        let may_promote_again = prior.as_deref().is_some_and(|a| {
            may_promote(a)
                && (ready_event || (!pr.draft && matches!(a, "woken_passed" | "woken_failed")))
        });
        let left_alone = prior.as_deref().is_some_and(may_wake);
        if prior.is_some() && !may_promote_again && !left_alone {
            return PrChecksOutcome::Duplicate;
        }
        let runs = match self.github.check_runs(&pr.repo, &pr.head_sha).await {
            Ok(runs) => runs,
            Err(e) => {
                tracing::warn!(repo = %pr.repo, pr = pr.number, error = %e, "cannot read the check runs");
                return PrChecksOutcome::GithubError;
            }
        };
        let checks = classify(&runs);
        if checks == CommitChecks::Pending {
            return PrChecksOutcome::Idle;
        }
        let resuming = cut_short && !pr.draft && checks == CommitChecks::Green;
        if cut_short && !resuming {
            if let Err(e) = store::release_head(pool, &pr.repo, pr.number, &pr.head_sha).await {
                tracing::error!(error = %e, "cannot forget the unfinished promotion");
                return PrChecksOutcome::DatabaseError;
            }
        }
        let settled = match checks {
            CommitChecks::Failed(_) => prior.is_some() && !left_alone,
            _ => left_alone && !pr.draft,
        };
        if settled {
            return PrChecksOutcome::Duplicate;
        }
        let owner = self.resolve_owner(pr).await;
        if self.stopping() {
            return PrChecksOutcome::ShuttingDown;
        }
        let (set, issue) = match owner {
            Ok(found) => found,
            Err(OwnerMiss::NoSet(_) | OwnerMiss::NoIssue) if dependabot => {
                return self.check_dependabot(pr).await;
            }
            Err(OwnerMiss::NoSet(issue)) => {
                self.note_unowned(pr, issue.as_deref()).await;
                return PrChecksOutcome::NoOwner;
            }
            Err(OwnerMiss::NoIssue) => {
                self.note_unowned(pr, None).await;
                return PrChecksOutcome::NoOwner;
            }
            Err(OwnerMiss::Recent) => return PrChecksOutcome::NoOwner,
            Err(OwnerMiss::Linear) => return PrChecksOutcome::LinearError,
            Err(OwnerMiss::Database) => return PrChecksOutcome::DatabaseError,
        };
        if let Err(e) = store::clear_unowned(pool, &pr.repo, pr.number).await {
            tracing::error!(error = %e, "cannot clear the unowned pull request");
        }
        let in_review = self.in_review_state(&issue);
        let wakes_in_review = in_review
            && (pr.draft || matches!(checks, CommitChecks::Failed(_)))
            && match self.completed_in_state(&issue, &runs).await {
                Ok(completed) => completed,
                Err(_) => return PrChecksOutcome::DatabaseError,
            };
        if left_alone && !wakes_in_review {
            return PrChecksOutcome::Duplicate;
        }
        if closed_state(&issue.state_name) || (in_review && !wakes_in_review) {
            if resuming {
                return self.promotion_over(pr).await;
            }
            match prior.as_deref() {
                None => {
                    if self.record_head(pr, "ignored").await.is_err() {
                        return PrChecksOutcome::DatabaseError;
                    }
                }
                Some("woken_passed" | "woken_failed") => {
                    let _ = store::retarget_head(
                        pool,
                        &pr.repo,
                        pr.number,
                        &pr.head_sha,
                        "not_promotable",
                        Utc::now(),
                    )
                    .await;
                }
                Some(_) => {}
            }
            return PrChecksOutcome::Ignored;
        }
        match store::watch(pool, &issue.id).await {
            Ok(Some(_)) => return PrChecksOutcome::GateWatching,
            Ok(None) => {}
            Err(e) => {
                tracing::error!(error = %e, "cannot read the CI watch");
                return PrChecksOutcome::DatabaseError;
            }
        }
        match checks {
            CommitChecks::Pending => PrChecksOutcome::Idle,
            CommitChecks::Failed(list) => {
                let comment = in_review
                    .then(|| red_in_review_comment(&pr.repo, pr.number, &pr.head_sha, &list));
                let event = InboundEvent::PrChecksFailed {
                    repo: pr.repo.clone(),
                    pr_number: pr.number,
                    head_ref: pr.head_ref.clone(),
                    head_sha: pr.head_sha.clone(),
                    issue: issue.identifier.clone(),
                    failed: list
                        .into_iter()
                        .map(|(name, html_url)| FailedRun { name, html_url })
                        .collect(),
                };
                let Some(comment) = comment else {
                    return self
                        .wake_set(&set, &event, pr, false, PrChecksOutcome::WokenFailed)
                        .await;
                };
                if left_alone {
                    if let Err(e) =
                        store::release_head(pool, &pr.repo, pr.number, &pr.head_sha).await
                    {
                        tracing::error!(error = %e, "cannot forget the ignored head; the next poll tries again");
                        return PrChecksOutcome::DatabaseError;
                    }
                }
                let moved = self
                    .write_linear("move to In Progress after red CI in review", || {
                        self.move_for_ci(&issue, IN_PROGRESS_STATE)
                    })
                    .await;
                if matches!(moved, Err(LinearApiError::ShuttingDown)) {
                    if left_alone {
                        let _ = self.record_head(pr, "ignored").await;
                    }
                    return PrChecksOutcome::ShuttingDown;
                }
                if let Err(e) = moved {
                    tracing::error!(issue = %issue.identifier, error = %e, "cannot move the issue out of review after red CI; the next poll tries again");
                    return PrChecksOutcome::LinearError;
                }
                tracing::info!(issue = %issue.identifier, repo = %pr.repo, pr = pr.number, head = %pr.head_sha, "CI failed in review; issue moved to In Progress");
                let outcome = self
                    .wake_set(&set, &event, pr, false, PrChecksOutcome::WokenFailed)
                    .await;
                count_in_review(outcome);
                self.post_or_log(&issue.id, &comment).await;
                outcome
            }
            CommitChecks::Green if pr.draft => {
                if prior.is_some() && !left_alone {
                    return PrChecksOutcome::Duplicate;
                }
                let event = InboundEvent::PrChecksPassed {
                    repo: pr.repo.clone(),
                    pr_number: pr.number,
                    head_ref: pr.head_ref.clone(),
                    head_sha: pr.head_sha.clone(),
                    issue: issue.identifier.clone(),
                };
                let outcome = self
                    .wake_set(&set, &event, pr, left_alone, PrChecksOutcome::WokenPassed)
                    .await;
                if in_review {
                    count_in_review(outcome);
                }
                outcome
            }
            CommitChecks::Green => self.promote_ready(pr, &issue, &runs, prior, resuming).await,
        }
    }

    /// Hands the finished checks of a Dependabot pull request that no set
    /// owns to the architect. It is never counted or noted as unowned.
    async fn check_dependabot(&self, pr: &PullRequest) -> PrChecksOutcome {
        let Some(architect) = &self.architect else {
            return PrChecksOutcome::Idle;
        };
        let runs = match self.github.check_runs(&pr.repo, &pr.head_sha).await {
            Ok(runs) => runs,
            Err(e) => {
                tracing::warn!(repo = %pr.repo, pr = pr.number, error = %e, "cannot read the check runs");
                return PrChecksOutcome::GithubError;
            }
        };
        if self.stopping() {
            return PrChecksOutcome::ShuttingDown;
        }
        match architect.on_checks(pr, &runs).await {
            Noted::Queued => PrChecksOutcome::ArchitectQueued,
            Noted::Nothing => PrChecksOutcome::Idle,
            Noted::Unread => PrChecksOutcome::GithubError,
        }
    }

    /// The pull request's owning set and its issue; see the module docs.
    async fn resolve_owner(&self, pr: &PullRequest) -> Result<(GroupKey, ReviewIssue), OwnerMiss> {
        let by_branch = owning_set(&self.registry, &pr.head_ref).await;
        let miss = |issue: Option<ReviewIssue>| match by_branch {
            Some(_) => OwnerMiss::NoIssue,
            None => OwnerMiss::NoSet(issue.map(Box::new)),
        };
        if by_branch.is_none() {
            let since = Utc::now() - UNOWNED_RECHECK;
            match store::unowned_checked_since(
                self.registry.pool(),
                &pr.repo,
                pr.number,
                &pr.head_sha,
                since,
            )
            .await
            {
                Ok(true) => return Err(OwnerMiss::Recent),
                Ok(false) => {}
                Err(e) => {
                    tracing::error!(error = %e, "cannot read the unowned pull request");
                    return Err(OwnerMiss::Database);
                }
            }
        }
        let key = match issue_key_from_pr(&pr.head_ref, &pr.body) {
            Some(key) => Some(key),
            None => match self.linear.issue_for_pr_url(&pr.url).await {
                Ok(key) => key,
                Err(e) => {
                    tracing::warn!(repo = %pr.repo, pr = pr.number, error = %e, "cannot look up the issue that has the pull request attached");
                    return Err(OwnerMiss::Linear);
                }
            },
        };
        let Some(key) = key else {
            return Err(miss(None));
        };
        let issue = match self.linear.issue(&key).await {
            Ok(Some(issue)) => issue,
            Ok(None) => return Err(miss(None)),
            Err(e) => {
                tracing::warn!(issue = %key, error = %e, "cannot read the issue for its pull request's checks");
                return Err(OwnerMiss::Linear);
            }
        };
        if let Some(set) = by_branch {
            return Ok((set, issue));
        }
        if closed_state(&issue.state_name) {
            return Err(OwnerMiss::NoSet(Some(Box::new(issue))));
        }
        let set = issue_group_key(&issue.identifier, &issue.labels);
        match self.registry.group_by_slug(&set.slug()).await {
            Ok(Some(_)) => {}
            Ok(None) => return Err(OwnerMiss::NoSet(Some(Box::new(issue)))),
            Err(e) => {
                tracing::error!(error = %e, group = %set.slug(), "cannot read the issue's set");
                return Err(OwnerMiss::Database);
            }
        }
        let recorded = async {
            let mut txn = self.registry.begin().await?;
            txn.record_branch(&set, &pr.head_ref).await?;
            txn.commit().await
        }
        .await;
        if let Err(e) = recorded {
            tracing::error!(error = %e, group = %set.slug(), "cannot record the pull request's branch on its set");
            return Err(OwnerMiss::Database);
        }
        tracing::info!(repo = %pr.repo, pr = pr.number, branch = %pr.head_ref, issue = %issue.identifier, group = %set.slug(), "owning set found through the issue; branch recorded");
        Ok((set, issue))
    }

    /// Logs and counts an unowned head once, and comments on the open issue
    /// once per pull request after [`UNOWNED_NOTICE_AFTER`].
    async fn note_unowned(&self, pr: &PullRequest, issue: Option<&ReviewIssue>) {
        let pool = self.registry.pool();
        let now = Utc::now();
        let note = match store::note_unowned(pool, &pr.repo, pr.number, &pr.head_sha, now).await {
            Ok(note) => note,
            Err(e) => {
                tracing::error!(error = %e, "cannot record the unowned pull request");
                return;
            }
        };
        if note.new_head {
            metrics::counter!("conductor_pr_checks_total", "outcome" => "no_owner").increment(1);
            tracing::warn!(
                repo = %pr.repo,
                pr = pr.number,
                head = %pr.head_sha,
                branch = %pr.head_ref,
                issue = issue.map(|i| i.identifier.as_str()),
                "pull request with finished checks has no owning set"
            );
        }
        let Some(issue) = issue.filter(|i| !closed_state(&i.state_name)) else {
            return;
        };
        if note.commented_at.is_some() || now - note.first_seen_at < UNOWNED_NOTICE_AFTER {
            return;
        }
        let Some(notices) = &self.notices else {
            if note.new_head {
                tracing::warn!(issue = %issue.identifier, "no LINEAR_API_KEY client; the unowned pull request is not commented on");
            }
            return;
        };
        match store::claim_unowned_comment(
            pool,
            &pr.repo,
            pr.number,
            now - UNOWNED_NOTICE_AFTER,
            now,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                tracing::error!(error = %e, "cannot claim the unowned pull request comment");
                return;
            }
        }
        let body = unowned_comment(pr);
        match notices.comment(&issue.id, &body).await {
            Ok(()) => {
                tracing::info!(issue = %issue.identifier, repo = %pr.repo, pr = pr.number, "unowned pull request commented on");
            }
            Err(e) => {
                tracing::warn!(issue = %issue.identifier, error = %e, "cannot comment on the unowned pull request; the next poll tries again");
                let _ = store::release_unowned_comment(pool, &pr.repo, pr.number).await;
            }
        }
    }

    /// Claims the head for `action`; `false` when it has a recorded action.
    async fn record_head(&self, pr: &PullRequest, action: &str) -> Result<bool, sqlx::Error> {
        store::claim_head(
            self.registry.pool(),
            &pr.repo,
            pr.number,
            &pr.head_sha,
            action,
            Utc::now(),
        )
        .await
        .inspect_err(|e| tracing::error!(error = %e, "cannot record the pull request action"))
    }

    /// Records `outcome` as the head's action and queues the event for `set`
    /// in one transaction. `recorded` is set when the head already has a
    /// record, which is then changed.
    async fn wake_set(
        &self,
        set: &GroupKey,
        event: &InboundEvent,
        pr: &PullRequest,
        recorded: bool,
        outcome: PrChecksOutcome,
    ) -> PrChecksOutcome {
        let Some(action) = outcome.label() else {
            return PrChecksOutcome::Idle;
        };
        let queued = async {
            let mut txn = self.registry.begin().await?;
            let (repo, number, head, now) = (&pr.repo, pr.number, &pr.head_sha, Utc::now());
            let claimed = if recorded {
                store::retarget_head(txn.conn(), repo, number, head, action, now).await?
            } else {
                store::claim_head(txn.conn(), repo, number, head, action, now).await?
            };
            if !claimed {
                return Ok::<_, sqlx::Error>(false);
            }
            txn.session_for_dispatch(set).await?;
            txn.enqueue(set, event).await?;
            txn.commit().await?;
            Ok(true)
        }
        .await;
        match queued {
            Ok(true) => {
                tracing::info!(repo = %pr.repo, pr = pr.number, head = %pr.head_sha, group = %set.slug(), action, "checks result queued for the owning set");
                self.wake.notify_one();
                outcome
            }
            Ok(false) => PrChecksOutcome::Duplicate,
            Err(e) => {
                tracing::error!(error = %e, "cannot queue the checks result");
                PrChecksOutcome::DatabaseError
            }
        }
    }

    async fn promote_ready(
        &self,
        pr: &PullRequest,
        issue: &ReviewIssue,
        runs: &[CheckRun],
        prior: Option<String>,
        resuming: bool,
    ) -> PrChecksOutcome {
        let pool = self.registry.pool();
        let promotable = match self.promotable(issue, &pr.head_sha, runs).await {
            Ok(promotable) => promotable,
            Err(_) => return PrChecksOutcome::DatabaseError,
        };
        if !promotable {
            if resuming {
                return self.promotion_over(pr).await;
            }
            match prior.as_deref() {
                None => {
                    if self.record_head(pr, "not_promotable").await.is_err() {
                        return PrChecksOutcome::DatabaseError;
                    }
                }
                Some("woken_passed" | "woken_failed") => {
                    let _ = store::retarget_head(
                        pool,
                        &pr.repo,
                        pr.number,
                        &pr.head_sha,
                        "not_promotable",
                        Utc::now(),
                    )
                    .await;
                }
                Some(_) => {}
            }
            tracing::info!(issue = %issue.identifier, repo = %pr.repo, pr = pr.number, "green head is not promotable; left alone");
            return PrChecksOutcome::NotPromotable;
        }
        match self.siblings_green(pr, issue).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(issue = %issue.identifier, repo = %pr.repo, pr = pr.number, "another pull request of the issue is a draft or not green; not promoted yet");
                return PrChecksOutcome::Waiting;
            }
            Err(reason) => {
                tracing::warn!(issue = %issue.identifier, repo = %pr.repo, pr = pr.number, %reason, "another pull request of the issue is unreadable; not promoted yet");
                return PrChecksOutcome::Waiting;
            }
        }
        if self.stopping() {
            return PrChecksOutcome::ShuttingDown;
        }
        let claimed = match &prior {
            Some(_) => {
                store::retarget_head(
                    pool,
                    &pr.repo,
                    pr.number,
                    &pr.head_sha,
                    PROMOTING,
                    Utc::now(),
                )
                .await
            }
            None if resuming => Ok(true),
            None => self.record_head(pr, PROMOTING).await,
        };
        match claimed {
            Ok(true) => {}
            Ok(false) => return PrChecksOutcome::Duplicate,
            Err(_) => return PrChecksOutcome::DatabaseError,
        }
        let state = self.config.state.clone();
        let moved = self
            .write_linear("promote ready pull request to review", || {
                self.move_for_ci(issue, &state)
            })
            .await;
        match moved {
            Ok(()) => {
                tracing::info!(issue = %issue.identifier, repo = %pr.repo, pr = pr.number, "ready pull request is green; issue moved to review");
                if self.promotion_over(pr).await == PrChecksOutcome::DatabaseError {
                    tracing::warn!(issue = %issue.identifier, "the promotion is not recorded as made; the next poll records it");
                }
                PrChecksOutcome::Promoted
            }
            Err(e) => {
                let stopping = matches!(e, LinearApiError::ShuttingDown);
                if !stopping {
                    tracing::error!(issue = %issue.identifier, error = %e, "cannot move the issue to review; the head stays open for the next try");
                }
                match prior {
                    Some(action) => {
                        let _ = store::retarget_head(
                            pool,
                            &pr.repo,
                            pr.number,
                            &pr.head_sha,
                            &action,
                            Utc::now(),
                        )
                        .await;
                    }
                    None => {
                        let _ = store::release_head(pool, &pr.repo, pr.number, &pr.head_sha).await;
                    }
                }
                if stopping {
                    return PrChecksOutcome::ShuttingDown;
                }
                PrChecksOutcome::LinearError
            }
        }
    }

    /// Records that a head's promotion needs nothing more.
    async fn promotion_over(&self, pr: &PullRequest) -> PrChecksOutcome {
        match store::retarget_head(
            self.registry.pool(),
            &pr.repo,
            pr.number,
            &pr.head_sha,
            "promoted",
            Utc::now(),
        )
        .await
        {
            Ok(_) => PrChecksOutcome::Duplicate,
            Err(e) => {
                tracing::error!(error = %e, "cannot record the promotion");
                PrChecksOutcome::DatabaseError
            }
        }
    }

    /// Whether every other open pull request of the issue, in the reviewed
    /// repository and by an allowed author, is ready and green. `Err` when one
    /// cannot be read.
    async fn siblings_green(&self, pr: &PullRequest, issue: &ReviewIssue) -> Result<bool, String> {
        let (refs, _) = self.split_refs(issue, None);
        for (repo, number) in refs {
            if number == pr.number && repo.eq_ignore_ascii_case(&pr.repo) {
                continue;
            }
            let sibling = self
                .github
                .pull_request(&repo, number)
                .await
                .map_err(|e| format!("{repo}#{number}: {e}"))?;
            if !sibling.open || !self.author_allowed(&sibling.author) {
                continue;
            }
            if sibling.draft {
                return Ok(false);
            }
            let runs = self
                .github
                .check_runs(&sibling.repo, &sibling.head_sha)
                .await
                .map_err(|e| format!("{repo}#{number}: {e}"))?;
            if classify(&runs) != CommitChecks::Green {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether a green, ready head may move its issue to review, as far as its
    /// own pull request goes; see [`Reviews::siblings_green`] for the others.
    /// All of these must hold:
    ///
    /// * the issue is in Todo or In Progress;
    /// * no review has sent this head back, which would loop: a send-back
    ///   leaves the reviewed head green;
    /// * the head's latest check run completed after the issue entered its
    ///   current state; see [`Reviews::completed_in_state`].
    async fn promotable(
        &self,
        issue: &ReviewIssue,
        head_sha: &str,
        runs: &[CheckRun],
    ) -> Result<bool, sqlx::Error> {
        let state = issue.state_name.as_str();
        if !(state.eq_ignore_ascii_case(TODO_STATE)
            || state.eq_ignore_ascii_case(IN_PROGRESS_STATE))
        {
            return Ok(false);
        }
        let pool = self.registry.pool();
        match store::head_sent_back(pool, &issue.id, head_sha).await {
            Ok(false) => {}
            Ok(true) => return Ok(false),
            Err(e) => {
                tracing::error!(error = %e, "cannot read the sent-back heads");
                return Err(e);
            }
        }
        self.completed_in_state(issue, runs).await
    }

    /// Whether the latest check run completed after the issue entered its
    /// current state. The entry time is the one conductor recorded from the
    /// state-change webhook; for an issue it has not seen move it is Linear's
    /// `updatedAt`, which is never earlier than the real entry, so an old head
    /// is never acted on by mistake.
    async fn completed_in_state(
        &self,
        issue: &ReviewIssue,
        runs: &[CheckRun],
    ) -> Result<bool, sqlx::Error> {
        let Some(completed) = runs.iter().filter_map(|r| r.completed_at).max() else {
            return Ok(false);
        };
        let entered = match store::state_entered(self.registry.pool(), &issue.id).await {
            Ok(Some((name, at))) if name.eq_ignore_ascii_case(&issue.state_name) => Some(at),
            Ok(_) => issue.updated_at,
            Err(e) => {
                tracing::error!(error = %e, "cannot read when the issue entered its state");
                return Err(e);
            }
        };
        Ok(entered.is_some_and(|entered| completed > entered))
    }
}

/// The one Linear comment on an issue whose pull request no set owns.
fn unowned_comment(pr: &PullRequest) -> String {
    format!(
        "Pull request {} (branch `{}`) has finished CI, but no conductor set owns it: no set has \
         recorded its branch, and the set this issue is dispatched to does not exist. Conductor \
         therefore neither moves this issue to In Review when CI is green nor wakes an agent when \
         it fails. Move the issue to Todo to give it a set, which then owns the pull request \
         through this issue, or move it to In Review by hand once CI is green.",
        pr.url, pr.head_ref
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_outcome_with_a_metric_has_a_distinct_label() {
        let all = [
            PrChecksOutcome::Promoted,
            PrChecksOutcome::WokenFailed,
            PrChecksOutcome::WokenPassed,
            PrChecksOutcome::NotPromotable,
            PrChecksOutcome::GateWatching,
            PrChecksOutcome::Duplicate,
            PrChecksOutcome::Stale,
            PrChecksOutcome::NoOwner,
            PrChecksOutcome::GithubError,
            PrChecksOutcome::Ignored,
            PrChecksOutcome::LinearError,
        ];
        let labels: std::collections::HashSet<_> =
            all.iter().map(|o| o.label().expect("labelled")).collect();
        assert_eq!(labels.len(), all.len());
        assert_eq!(PrChecksOutcome::Idle.label(), None);
    }
}
