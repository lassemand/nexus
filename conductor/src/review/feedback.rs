//! Telling the author about a review Annette posted.
//!
//! Her threads never reach the author as comments, so a review that does not
//! send the issue back would go unanswered. Two cases queue a
//! `review_feedback` event for the set that owns the pull request's branch: an
//! approval with non-blocking findings, and a discarded verdict whose GitHub
//! review was already posted. Neither changes the issue's state or counts as a
//! send-back. The limit only stops new automatic reviews; every posted review
//! is answered.
//!
//! At most one event per `(repo, pr_number, review_id)`: the claim in
//! `review_feedback_sent` and the queued event are one transaction.

use chrono::Utc;

use super::{store, ReviewRun, Reviews, Verdict, VerdictKind};
use crate::resolve::owning_set;
use crate::InboundEvent;

fn count(reason: &'static str) {
    metrics::counter!("conductor_review_feedback_total", "reason" => reason).increment(1);
}

impl Reviews {
    /// Queues `review_feedback` for every pull request of `verdict` that has a
    /// posted review and, for an approval, non-blocking findings. `discarded`
    /// is why the verdict was thrown away, `None` for a live approval.
    pub(super) async fn send_feedback(
        &self,
        run: &ReviewRun,
        verdict: &Verdict,
        discarded: Option<&str>,
    ) {
        let reason = if discarded.is_some() {
            "discarded"
        } else {
            "approved_with_comments"
        };
        for pr in &run.prs {
            let Some(entry) = verdict.prs.iter().find(|v| v.number == pr.number) else {
                continue;
            };
            let Some(review_id) = entry.review_id else {
                continue;
            };
            if discarded.is_none()
                && (verdict.verdict != VerdictKind::Approve || entry.non_blocking.unwrap_or(0) == 0)
            {
                continue;
            }
            let current = match self.github.pull_request(&pr.repo, pr.number).await {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!(repo = %pr.repo, pr = pr.number, error = %e, "cannot read the pull request for review feedback");
                    count("error");
                    continue;
                }
            };
            if !current.open {
                tracing::info!(repo = %pr.repo, pr = pr.number, "review feedback not sent: the pull request is closed");
                count("closed");
                continue;
            }
            let forked = matches!(
                (&current.head_repo, &current.base_repo),
                (Some(head), Some(base)) if !head.eq_ignore_ascii_case(base)
            );
            let owner = if forked {
                None
            } else {
                owning_set(&self.registry, &current.head_ref).await
            };
            let Some(set) = owner else {
                tracing::warn!(repo = %pr.repo, pr = pr.number, branch = %current.head_ref, "review feedback not sent: no set owns the branch");
                count("no_owner");
                continue;
            };
            let event = InboundEvent::ReviewFeedback {
                repo: pr.repo.clone(),
                pr_number: pr.number,
                head_sha: pr.head_sha.clone(),
                review_id,
                review_url: format!("{}#pullrequestreview-{review_id}", pr.url),
                blocking: entry.blocking.unwrap_or(0),
                non_blocking: entry.non_blocking.unwrap_or(0),
                verdict: verdict.verdict.as_str().to_string(),
                issue: run.identifier.clone(),
                discarded: discarded.map(str::to_string),
            };
            let queued = async {
                let mut txn = self.registry.begin().await?;
                if !store::claim_feedback(txn.conn(), &pr.repo, pr.number, review_id, Utc::now())
                    .await?
                {
                    return Ok::<_, sqlx::Error>(false);
                }
                txn.session_for_dispatch(&set).await?;
                txn.enqueue(&set, &event).await?;
                txn.commit().await?;
                Ok(true)
            }
            .await;
            match queued {
                Ok(true) => {
                    tracing::info!(repo = %pr.repo, pr = pr.number, review_id, group = %set.slug(), reason, "review feedback queued for the owning set");
                    count(reason);
                    self.wake.notify_one();
                }
                Ok(false) => count("duplicate"),
                Err(e) => {
                    tracing::error!(error = %e, "cannot queue the review feedback");
                    count("error");
                }
            }
        }
    }
}
