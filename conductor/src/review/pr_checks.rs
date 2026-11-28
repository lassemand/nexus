//! Acting on finished CI of a pull request.
//!
//! When every check run on the head of an open pull request has completed,
//! conductor, not the agent, decides what happens next. On a ready pull
//! request, green moves the issue to In Review (the move goes through the CI
//! gate and starts the automatic review) and red wakes the set that owns the
//! branch with `pr_checks_failed`. On a draft, both outcomes wake the set
//! (`pr_checks_passed` or `pr_checks_failed`) and nothing is moved.
//!
//! At most one action is taken per `(repo, pr_number, head_sha)`: the action
//! is recorded in `pr_checks_actions`, in the same transaction that queues a
//! wake-up. A head recorded `woken_passed` or `woken_failed` may still be
//! promoted later, by `ready_for_review`, by a check event or by the poll when
//! its pull request is ready and green (a move, never a second wake-up); the
//! poll re-reads such a head every interval until it is promoted, retargeted
//! `not_promotable` or `ignored`, or replaced by a new head.
//!
//! A head is promoted only when no review has sent it back and its checks
//! completed after the issue entered its current state; see
//! [`Reviews::promotable`].

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::ci_gate::{classify, closed_state, CheckRun, CommitChecks, IN_PROGRESS_STATE};
use super::{issue_key_from_pr, store, PullRequest, ReviewIssue, Reviews};
use crate::registry::GroupKey;
use crate::resolve::owning_set;
use crate::InboundEvent;

/// Linear state a send-back or a hand move leaves an issue in.
pub const TODO_STATE: &str = "Todo";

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
    /// The pull request or its issue is not one conductor acts on.
    Ignored,
    /// Linear could not be read or written; the poll tries again.
    LinearError,
    /// Nothing to do yet: checks unfinished, or the database could not be read.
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
            PrChecksOutcome::Idle => return None,
        })
    }
}

fn count(outcome: PrChecksOutcome) -> PrChecksOutcome {
    if let Some(label) = outcome.label() {
        metrics::counter!("conductor_pr_checks_total", "outcome" => label).increment(1);
    }
    outcome
}

fn may_promote(action: &str) -> bool {
    matches!(action, "woken_passed" | "woken_failed" | "not_promotable")
}

impl Reviews {
    /// A pull request left draft: a new chance to promote its head.
    pub(super) async fn on_pr_ready(
        &self,
        repo: &str,
        pr_number: u64,
        head_sha: &str,
        delivery_id: Option<String>,
    ) {
        if !self.first_delivery(delivery_id.as_deref()).await {
            return;
        }
        let outcome = self.check_pr(repo, pr_number, Some(head_sha), true).await;
        tracing::info!(%repo, pr = pr_number, ?outcome, "pull request ready for review handled");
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
                Ok(Some(a)) if !may_promote(&a)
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

    /// Checks every open pull request of the reviewed repository that a live
    /// set owns and whose head has no recorded action, or is not a draft and
    /// is recorded `woken_passed` or `woken_failed`: the fallback for a lost
    /// webhook. One list call per hundred open pull requests, then one check
    /// run read per such pull request, and a Linear read only once its checks
    /// have finished and could still lead to a promotion.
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
            match store::head_action(self.registry.pool(), &pr.repo, pr.number, &pr.head_sha).await
            {
                Ok(None) => {}
                Ok(Some(a))
                    if !pr.draft && matches!(a.as_str(), "woken_passed" | "woken_failed") => {}
                Ok(Some(_)) | Err(_) => continue,
            }
            if owning_set(&self.registry, &pr.head_ref).await.is_none() {
                continue;
            }
            let _guard = self.pr_checks_lock.lock().await;
            let outcome = self.check_loaded_pr(&pr, None, false).await;
            if matches!(
                outcome,
                PrChecksOutcome::Promoted
                    | PrChecksOutcome::WokenFailed
                    | PrChecksOutcome::WokenPassed
                    | PrChecksOutcome::NotPromotable
            ) {
                count(outcome);
            }
            if outcome != PrChecksOutcome::Idle {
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
        let Some(set) = owning_set(&self.registry, &pr.head_ref).await else {
            return PrChecksOutcome::NoOwner;
        };
        let pool = self.registry.pool();
        let prior = match store::head_action(pool, &pr.repo, pr.number, &pr.head_sha).await {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(error = %e, "cannot read the recorded pull request actions");
                return PrChecksOutcome::Idle;
            }
        };
        let may_promote_again = prior.as_deref().is_some_and(|a| {
            may_promote(a)
                && (ready_event || (!pr.draft && matches!(a, "woken_passed" | "woken_failed")))
        });
        if prior.is_some() && !may_promote_again {
            return PrChecksOutcome::Duplicate;
        }
        let Some(key) = issue_key_from_pr(&pr.head_ref, &pr.body) else {
            return PrChecksOutcome::NoOwner;
        };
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
        if prior.is_some() && matches!(checks, CommitChecks::Failed(_)) {
            return PrChecksOutcome::Duplicate;
        }
        let issue = match self.linear.issue(&key).await {
            Ok(Some(issue)) => issue,
            Ok(None) => return PrChecksOutcome::NoOwner,
            Err(e) => {
                tracing::warn!(issue = %key, error = %e, "cannot read the issue for its pull request's checks");
                return PrChecksOutcome::LinearError;
            }
        };
        if closed_state(&issue.state_name) || self.in_review_state(&issue) {
            match prior.as_deref() {
                None => {
                    self.record_head(pr, "ignored").await;
                }
                Some("woken_passed" | "woken_failed") => {
                    let _ = store::retarget_head(
                        pool,
                        &pr.repo,
                        pr.number,
                        &pr.head_sha,
                        "ignored",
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
                return PrChecksOutcome::Idle;
            }
        }
        match checks {
            CommitChecks::Pending => PrChecksOutcome::Idle,
            CommitChecks::Failed(list) => {
                if prior.is_some() {
                    return PrChecksOutcome::Duplicate;
                }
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
                self.wake_set(
                    &set,
                    &event,
                    pr,
                    "woken_failed",
                    PrChecksOutcome::WokenFailed,
                )
                .await
            }
            CommitChecks::Green if pr.draft => {
                if prior.is_some() {
                    return PrChecksOutcome::Duplicate;
                }
                let event = InboundEvent::PrChecksPassed {
                    repo: pr.repo.clone(),
                    pr_number: pr.number,
                    head_ref: pr.head_ref.clone(),
                    head_sha: pr.head_sha.clone(),
                    issue: issue.identifier.clone(),
                };
                self.wake_set(
                    &set,
                    &event,
                    pr,
                    "woken_passed",
                    PrChecksOutcome::WokenPassed,
                )
                .await
            }
            CommitChecks::Green => self.promote_ready(pr, &issue, &runs, prior).await,
        }
    }

    async fn record_head(&self, pr: &PullRequest, action: &str) -> bool {
        match store::claim_head(
            self.registry.pool(),
            &pr.repo,
            pr.number,
            &pr.head_sha,
            action,
            Utc::now(),
        )
        .await
        {
            Ok(claimed) => claimed,
            Err(e) => {
                tracing::error!(error = %e, "cannot record the pull request action");
                false
            }
        }
    }

    /// Records the action and queues the event for `set` in one transaction.
    async fn wake_set(
        &self,
        set: &GroupKey,
        event: &InboundEvent,
        pr: &PullRequest,
        action: &str,
        outcome: PrChecksOutcome,
    ) -> PrChecksOutcome {
        let queued = async {
            let mut txn = self.registry.begin().await?;
            if !store::claim_head(
                txn.conn(),
                &pr.repo,
                pr.number,
                &pr.head_sha,
                action,
                Utc::now(),
            )
            .await?
            {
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
                PrChecksOutcome::Idle
            }
        }
    }

    async fn promote_ready(
        &self,
        pr: &PullRequest,
        issue: &ReviewIssue,
        runs: &[CheckRun],
        prior: Option<String>,
    ) -> PrChecksOutcome {
        let pool = self.registry.pool();
        if !self.promotable(issue, &pr.head_sha, runs).await {
            match prior.as_deref() {
                None => {
                    self.record_head(pr, "not_promotable").await;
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
        let claimed = match &prior {
            Some(_) => store::retarget_head(
                pool,
                &pr.repo,
                pr.number,
                &pr.head_sha,
                "promoted",
                Utc::now(),
            )
            .await
            .unwrap_or(false),
            None => self.record_head(pr, "promoted").await,
        };
        if !claimed {
            return PrChecksOutcome::Duplicate;
        }
        let state = self.config.state.clone();
        let moved = self
            .write_linear("promote ready pull request to review", || {
                self.linear.move_to_state(issue, &state)
            })
            .await;
        match moved {
            Ok(()) => {
                tracing::info!(issue = %issue.identifier, repo = %pr.repo, pr = pr.number, "ready pull request is green; issue moved to review");
                PrChecksOutcome::Promoted
            }
            Err(e) => {
                tracing::error!(issue = %issue.identifier, error = %e, "cannot move the issue to review; the head stays open for the next try");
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
                PrChecksOutcome::LinearError
            }
        }
    }

    /// Whether a green, ready head may move its issue to review. All of these
    /// must hold:
    ///
    /// * the issue is in Todo or In Progress;
    /// * no review has sent this head back, which would loop: a send-back
    ///   leaves the reviewed head green;
    /// * the head's latest check run completed after the issue entered its
    ///   current state. The entry time is the one conductor recorded from the
    ///   state-change webhook; for an issue it has not seen move (before this
    ///   was deployed) it is Linear's `updatedAt`, which is never earlier than
    ///   the real entry, so an old green head is never promoted by mistake.
    async fn promotable(&self, issue: &ReviewIssue, head_sha: &str, runs: &[CheckRun]) -> bool {
        let state = issue.state_name.as_str();
        if !(state.eq_ignore_ascii_case(TODO_STATE)
            || state.eq_ignore_ascii_case(IN_PROGRESS_STATE))
        {
            return false;
        }
        let pool = self.registry.pool();
        match store::head_sent_back(pool, &issue.id, head_sha).await {
            Ok(false) => {}
            Ok(true) => return false,
            Err(e) => {
                tracing::error!(error = %e, "cannot read the sent-back heads");
                return false;
            }
        }
        let Some(completed) = runs.iter().filter_map(|r| r.completed_at).max() else {
            return false;
        };
        let entered = match store::state_entered(pool, &issue.id).await {
            Ok(Some((name, at))) if name.eq_ignore_ascii_case(state) => Some(at),
            _ => issue.updated_at,
        };
        entered.is_some_and(|entered| completed > entered)
    }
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
