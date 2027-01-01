//! The catch-up for missed reviews: an issue that is in review, is green and
//! has had no review since it entered gets one.
//!
//! The Linear webhook of the move into review is what normally starts a
//! review. A webhook that arrives while the pod drains or restarts is lost, so
//! every CI poll pass, the first after startup included, looks for what it
//! would have started.
//!
//! The rule is per entry into review, not per head: a push while the issue
//! stays in review starts nothing. An issue that does not qualify is left
//! alone without a comment or a move, and looked at again on the next pass.
//!
//! The entry is recorded before its review is queued, so the webhook of an
//! earlier move out of review, read late, does not cancel that review.

use chrono::{DateTime, Duration, Utc};

use super::ci_gate::Gate;
use super::store::{self, ReviewState};
use super::{IssueInReview, PrUnderReview, Reviews, Trigger, TriggerOutcome};
use crate::registry::GroupKey;

/// How far Linear's clock and conductor's may differ.
const CLOCK_SKEW: Duration = Duration::seconds(60);

fn count(outcome: &'static str) {
    metrics::counter!("conductor_review_catchup_total", "outcome" => outcome).increment(1);
}

/// Whether a review was queued or finished since the issue entered review.
fn reviewed_since(state: &ReviewState, entered_at: DateTime<Utc>) -> bool {
    let from = entered_at - CLOCK_SKEW;
    [state.last_queued_at, state.last_review_at]
        .into_iter()
        .flatten()
        .any(|at| at > from)
}

impl Reviews {
    /// Queues a review for every issue in review whose trigger was lost.
    pub async fn catch_up_reviews(&self) {
        if !self.config.enabled || self.stopping() {
            return;
        }
        let issues = match self.linear.issues_in_state(&self.config.state).await {
            Ok(issues) => issues,
            Err(e) => {
                tracing::warn!(error = %e, "cannot list the issues in review; the next pass looks for missed reviews again");
                count("linear_error");
                return;
            }
        };
        for found in issues {
            if self.stopping() {
                return;
            }
            let Some(prs) = self.missed_review(&found).await else {
                continue;
            };
            let issue = &found.issue;
            let heads = prs
                .iter()
                .map(|p| format!("{}#{}@{}", p.repo, p.number, p.head_sha))
                .collect::<Vec<_>>()
                .join(", ");
            if let Err(e) = store::record_state_entered(
                self.registry.pool(),
                &issue.id,
                &issue.state_name,
                found.entered_at,
            )
            .await
            {
                tracing::error!(issue = %issue.identifier, error = %e, "cannot record the entry into review; the next pass looks again");
                continue;
            }
            let outcome = self
                .run_trigger(&issue.id, Trigger::Automatic, false, None, true)
                .await;
            if outcome == TriggerOutcome::Queued {
                count("queued");
                tracing::info!(issue = %issue.identifier, %heads, entered_at = %found.entered_at, "missed review queued");
            } else {
                tracing::info!(issue = %issue.identifier, %heads, ?outcome, "missed review not queued; the next pass looks again");
            }
        }
    }

    /// The pull requests to review when the issue's review was missed, `None`
    /// when it was not or cannot start now.
    async fn missed_review(&self, found: &IssueInReview) -> Option<Vec<PrUnderReview>> {
        let issue = &found.issue;
        GroupKey::review(&issue.identifier)?;
        let pool = self.registry.pool();
        let recorded = async {
            let running = store::run(pool, &issue.id).await?.is_some();
            let state = store::state(pool, &issue.id).await?.unwrap_or_default();
            Ok::<_, sqlx::Error>((running, state))
        }
        .await;
        let (running, state) = match recorded {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(issue = %issue.identifier, error = %e, "cannot read the issue's reviews; the next pass looks again");
                return None;
            }
        };
        if running
            || reviewed_since(&state, found.entered_at)
            || i64::from(state.send_backs) >= i64::from(self.config.max_iterations)
        {
            return None;
        }
        let (refs, _) = self.split_refs(issue, None);
        let prs = match self.read_prs(&refs).await {
            Ok(prs) => prs,
            Err(reason) => {
                tracing::warn!(issue = %issue.identifier, %reason, "cannot look for a missed review; the next pass looks again");
                count("github_error");
                return None;
            }
        };
        if prs.is_empty() {
            return None;
        }
        match self.check_prs(&prs).await {
            Gate::Green => {}
            Gate::Pending { errored, .. } => {
                if errored {
                    count("github_error");
                }
                return None;
            }
            Gate::Failed(_) => return None,
        }
        if let Err(reason) = self.identity_ready().and(self.token_ready().await) {
            tracing::warn!(issue = %issue.identifier, %reason, "a review was missed, but the reviewer identity is not ready; the next pass looks again");
            return None;
        }
        Some(prs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(queued: Option<i64>, finished: Option<i64>) -> ReviewState {
        let at = |s: i64| DateTime::from_timestamp(s, 0).unwrap();
        ReviewState {
            last_queued_at: queued.map(at),
            last_review_at: finished.map(at),
            ..ReviewState::default()
        }
    }

    #[test]
    fn a_review_counts_only_from_the_last_entry_on() {
        let entered = DateTime::from_timestamp(10_000, 0).unwrap();
        for (queued, finished, reviewed) in [
            (None, None, false),
            (Some(9_000), Some(9_500), false),
            (Some(9_940), None, false),
            (Some(9_941), None, true),
            (Some(10_005), None, true),
            (None, Some(10_500), true),
            (Some(9_000), Some(10_500), true),
        ] {
            assert_eq!(
                reviewed_since(&state(queued, finished), entered),
                reviewed,
                "{queued:?} {finished:?}"
            );
        }
    }
}
