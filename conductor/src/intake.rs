//! Turns a webhook into events: signature check, parsing and filtering.
//!
//! The HTTP routes ([`crate::http`]) and the Kafka consumer
//! ([`crate::consumer`]) both go through [`Intake::events`], so a webhook gives
//! the same events whichever way it arrived.

use axum::http::{HeaderMap, StatusCode};
use serde::de::DeserializeOwned;

use crate::{
    github::{
        check_pull_requests, checks_completed, dependabot_closed, dependency_review_label,
        dispatchable_issue_comment, dispatchable_review_comment, is_review_bot, is_review_command,
        main_suite_completed, pr_push, pr_ready, review_command, review_label,
        verify_github_signature, CheckEventPayload, IssueCommentPayload, PrCommentKind,
        PullRequestEventPayload, ReviewCommentPayload, WorkflowRunPayload,
    },
    linear::{closed_issue, dispatchable_issue, state_change, LinearWebhook},
    InboundEvent,
};

/// Path Linear's webhooks are posted to.
pub const LINEAR_PATH: &str = "/webhook";
/// Path GitHub's webhooks are posted to.
pub const GITHUB_PATH: &str = "/webhook/github";

/// Header carrying Linear's delivery identifier.
pub const LINEAR_DELIVERY_HEADER: &str = "Linear-Delivery";
/// Header carrying Linear's HMAC signature over the raw body.
pub const LINEAR_SIGNATURE_HEADER: &str = "Linear-Signature";
/// Header carrying GitHub's delivery identifier.
pub const GITHUB_DELIVERY_HEADER: &str = "X-GitHub-Delivery";
/// Header naming the GitHub event type.
pub const GITHUB_EVENT_HEADER: &str = "X-GitHub-Event";
/// Header carrying GitHub's HMAC signature over the raw body.
pub const GITHUB_SIGNATURE_HEADER: &str = "X-Hub-Signature-256";

/// Who sent a webhook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Linear.
    Linear,
    /// GitHub.
    Github,
}

impl Source {
    /// The source of a request path, `None` for a path no webhook uses.
    pub fn from_path(path: &str) -> Option<Self> {
        match path {
            LINEAR_PATH => Some(Source::Linear),
            GITHUB_PATH => Some(Source::Github),
            _ => None,
        }
    }

    /// The `source` label of the metrics.
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Linear => "linear",
            Source::Github => "github",
        }
    }

    /// The header with the provider's delivery identifier.
    pub fn delivery_header(self) -> &'static str {
        match self {
            Source::Linear => LINEAR_DELIVERY_HEADER,
            Source::Github => GITHUB_DELIVERY_HEADER,
        }
    }
}

/// Why a webhook was refused. Sending it again would not help.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Rejected {
    /// The signature is missing or does not match the body.
    #[error("the signature does not match")]
    BadSignature,
    /// The body is not the JSON the event type has.
    #[error("the payload is unreadable")]
    BadPayload,
}

impl Rejected {
    /// The `outcome` label of the metrics.
    pub fn as_str(self) -> &'static str {
        match self {
            Rejected::BadSignature => "bad_signature",
            Rejected::BadPayload => "bad_payload",
        }
    }

    /// The HTTP status a sender gets.
    pub fn status(self) -> StatusCode {
        match self {
            Rejected::BadSignature => StatusCode::UNAUTHORIZED,
            Rejected::BadPayload => StatusCode::BAD_REQUEST,
        }
    }
}

/// The settings webhooks are checked and filtered with.
#[derive(Debug, Clone, Default)]
pub struct Intake {
    /// Verifies `X-Hub-Signature-256` when set. `None` skips verification,
    /// which is acceptable for local development only.
    pub github_webhook_secret: Option<String>,
    /// Only comments from these logins are accepted (case-insensitive).
    pub watched_github_users: Vec<String>,
    /// The reviewer app's login; its comments are never dispatched.
    pub review_bot_login: Option<String>,
    /// Name of the label that asks for a review; empty turns the trigger off.
    pub review_label: String,
}

impl Intake {
    /// The events of one webhook, in the order they must be accepted. Empty
    /// for a webhook that needs no action. Counts it in
    /// `conductor_webhooks_total`.
    pub fn events(
        &self,
        source: Source,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<Vec<InboundEvent>, Rejected> {
        let parsed = match source {
            Source::Linear => linear_events(headers, body),
            Source::Github => self.github_events(headers, body),
        };
        let outcome = match &parsed {
            Ok((_, true)) => "accepted",
            Ok((_, false)) => "ignored",
            Err(rejected) => rejected.as_str(),
        };
        count(source, outcome);
        parsed.map(|(events, _)| events)
    }

    fn github_events(&self, headers: &HeaderMap, body: &[u8]) -> Result<Parsed, Rejected> {
        // Signature must be checked against the raw bytes, before any parsing.
        if let Some(secret) = &self.github_webhook_secret {
            let signature = header(headers, GITHUB_SIGNATURE_HEADER).unwrap_or_default();
            if !verify_github_signature(secret, &signature, body) {
                tracing::warn!("GitHub signature verification failed, dropping event");
                return Err(Rejected::BadSignature);
            }
        }
        let delivery_id = header(headers, GITHUB_DELIVERY_HEADER);
        let event = header(headers, GITHUB_EVENT_HEADER).unwrap_or_default();
        match event.as_str() {
            "issue_comment" => Ok(one(self.issue_comment(read(&event, body)?, delivery_id))),
            "pull_request_review_comment" => {
                Ok(one(self.review_comment(read(&event, body)?, delivery_id)))
            }
            "pull_request" => Ok(one(self.pull_request(&read(&event, body)?, delivery_id))),
            "check_suite" | "check_run" => Ok(checks(&read(&event, body)?, delivery_id)),
            "workflow_run" => Ok(one(workflow_run(read(&event, body)?, delivery_id))),
            // Other events are accepted and ignored so the sender does not retry.
            _ => Ok(one(None)),
        }
    }

    fn is_by_review_bot(&self, login: Option<&str>) -> bool {
        login.is_some_and(|login| is_review_bot(self.review_bot_login.as_deref(), login))
    }

    fn issue_comment(
        &self,
        payload: IssueCommentPayload,
        delivery_id: Option<String>,
    ) -> Option<InboundEvent> {
        if self.is_by_review_bot(payload.comment.as_ref().map(|c| c.user.login.as_str())) {
            return None;
        }
        if let Some(command) = review_command(&payload, &self.watched_github_users) {
            return Some(InboundEvent::ReviewCommand {
                command,
                delivery_id,
            });
        }
        if payload
            .comment
            .as_ref()
            .is_some_and(|c| is_review_command(&c.body))
        {
            return None;
        }
        let comment = dispatchable_issue_comment(payload, &self.watched_github_users)?;
        Some(InboundEvent::GithubPrComment {
            comment,
            kind: PrCommentKind::Comment,
            delivery_id,
        })
    }

    fn review_comment(
        &self,
        payload: ReviewCommentPayload,
        delivery_id: Option<String>,
    ) -> Option<InboundEvent> {
        if self.is_by_review_bot(payload.comment.as_ref().map(|c| c.user.login.as_str())) {
            return None;
        }
        let comment = dispatchable_review_comment(payload, &self.watched_github_users)?;
        Some(InboundEvent::GithubPrComment {
            comment,
            kind: PrCommentKind::ReviewComment,
            delivery_id,
        })
    }

    fn pull_request(
        &self,
        payload: &PullRequestEventPayload,
        delivery_id: Option<String>,
    ) -> Option<InboundEvent> {
        if let Some(push) = pr_push(payload) {
            return Some(InboundEvent::GithubPrPushed {
                repo: push.repo,
                pr_number: push.pr_number,
                head_sha: push.head_sha,
                delivery_id,
            });
        }
        if let Some(ready) = pr_ready(payload) {
            return Some(InboundEvent::GithubPrReady {
                repo: ready.repo,
                pr_number: ready.pr_number,
                head_sha: ready.head_sha,
                delivery_id,
            });
        }
        if let Some(closed) = dependabot_closed(payload) {
            return Some(InboundEvent::DependabotPrClosed {
                repo: closed.repo,
                pr_number: closed.pr_number,
                merged: closed.merged,
                delivery_id,
            });
        }
        let (users, label) = (&self.watched_github_users, &self.review_label);
        if let Some(label) = dependency_review_label(payload, users, label) {
            return Some(InboundEvent::DependencyReviewLabelled { label, delivery_id });
        }
        let command = review_label(payload, users, label)?;
        Some(InboundEvent::ReviewCommand {
            command,
            delivery_id,
        })
    }
}

/// A webhook's events, and whether it counts as `accepted`.
type Parsed = (Vec<InboundEvent>, bool);

fn one(event: Option<InboundEvent>) -> Parsed {
    let accepted = event.is_some();
    (event.into_iter().collect(), accepted)
}

/// Reads a header, treating a missing or non-ASCII one as absent.
fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn read<T: DeserializeOwned>(event: &str, body: &[u8]) -> Result<T, Rejected> {
    serde_json::from_slice(body).map_err(|e| {
        tracing::warn!(error = %e, event, "failed to parse the webhook payload");
        Rejected::BadPayload
    })
}

fn linear_events(headers: &HeaderMap, body: &[u8]) -> Result<Parsed, Rejected> {
    let payload: LinearWebhook = read("linear", body)?;
    let delivery_id = header(headers, LINEAR_DELIVERY_HEADER);
    let changed = state_change(&payload).map(|change| InboundEvent::LinearIssueStateChanged {
        change,
        delivery_id: delivery_id.clone(),
    });
    // A payload cannot be both a transition into Todo and into a closed state,
    // so at most one of these produces an event.
    let closed = closed_issue(payload.clone()).map(|issue| InboundEvent::LinearIssueClosed {
        issue,
        delivery_id: delivery_id.clone(),
    });
    let dispatched = closed.or_else(|| {
        dispatchable_issue(payload)
            .map(|issue| InboundEvent::LinearIssueTodo { issue, delivery_id })
    });
    let accepted = dispatched.is_some();
    Ok((changed.into_iter().chain(dispatched).collect(), accepted))
}

fn checks(payload: &CheckEventPayload, delivery_id: Option<String>) -> Parsed {
    let pr_numbers = check_pull_requests(payload);
    let on_main =
        main_suite_completed(payload).map(|repo| InboundEvent::GithubMainChecksCompleted { repo });
    let done =
        checks_completed(payload).map(|(repo, head_sha)| InboundEvent::GithubChecksCompleted {
            repo,
            head_sha,
            pr_numbers,
            delivery_id,
        });
    let accepted = done.is_some();
    (on_main.into_iter().chain(done).collect(), accepted)
}

fn workflow_run(payload: WorkflowRunPayload, delivery_id: Option<String>) -> Option<InboundEvent> {
    let completed = payload.action.as_deref() == Some("completed");
    let run = payload.workflow_run.filter(|_| completed)?;
    Some(InboundEvent::WorkflowRunCompleted {
        repo: payload.repository?.full_name,
        run,
        delivery_id,
    })
}

/// Counts a webhook in `conductor_webhooks_total`.
pub(crate) fn count(source: Source, outcome: &'static str) {
    metrics::counter!("conductor_webhooks_total", "source" => source.as_str(), "outcome" => outcome)
        .increment(1);
}
