//! HTTP surface: routes, shared state and the webhook handlers.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Router,
};

use crate::{
    github::{
        checks_completed, dependency_review_label, dispatchable_issue_comment,
        dispatchable_review_comment, is_review_bot, is_review_command, pr_push, review_command,
        review_label, verify_github_signature, CheckEventPayload, IssueCommentPayload,
        PrCommentKind, PullRequestEventPayload, ReviewCommentPayload, WorkflowRunPayload,
    },
    linear::{closed_issue, dispatchable_issue, state_change, LinearWebhook},
    EventSink, InboundEvent,
};

/// Default bind address. All interfaces, because this runs in a container where
/// the only reachable address is the pod IP; `CONDUCTOR_BIND` overrides it.
pub const DEFAULT_BIND: &str = "0.0.0.0:8788";

/// Header carrying Linear's delivery identifier.
const LINEAR_DELIVERY_HEADER: &str = "Linear-Delivery";
/// Header carrying GitHub's delivery identifier.
const GITHUB_DELIVERY_HEADER: &str = "X-GitHub-Delivery";
/// Header naming the GitHub event type.
const GITHUB_EVENT_HEADER: &str = "X-GitHub-Event";
/// Header carrying GitHub's HMAC signature over the raw body.
const GITHUB_SIGNATURE_HEADER: &str = "X-Hub-Signature-256";

/// State shared by all handlers.
#[derive(Clone)]
pub struct AppState {
    /// Where accepted events go.
    pub sink: Arc<dyn EventSink>,
    /// Verifies `X-Hub-Signature-256` when set. `None` skips verification —
    /// acceptable for local development, but a real deployment should set it.
    pub github_webhook_secret: Option<String>,
    /// Only comments from these logins are accepted (case-insensitive).
    pub watched_github_users: Vec<String>,
    /// Set once shutdown begins, after which webhooks are refused.
    pub shutting_down: Arc<AtomicBool>,
    /// The reviewer app's login; its comments are never dispatched.
    pub review_bot_login: Option<String>,
    /// Name of the label that asks for a review; empty turns the trigger off.
    pub review_label: String,
}

impl AppState {
    /// Whether webhooks should be refused because shutdown has begun.
    fn draining(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }
}

/// Builds the router: both webhook routes plus the health probe.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/webhook", post(handle_linear))
        .route("/webhook/github", post(handle_github))
        .with_state(state)
}

/// Binds `addr` and serves until the process is stopped.
pub async fn serve(addr: &str, state: AppState) -> std::io::Result<()> {
    serve_with_shutdown(addr, state, std::future::pending()).await
}

/// Binds `addr` and serves until `shutdown` resolves.
///
/// Health stays `200` throughout: the pod is still alive while draining, and
/// failing liveness would have Kubernetes kill it mid-run. Readiness is handled
/// by the webhook routes answering `503`.
pub async fn serve_with_shutdown(
    addr: &str,
    state: AppState,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(addr, "conductor listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
}

/// Kubernetes liveness/readiness probe.
///
/// Deliberately depends on nothing but the listener being bound: a probe that
/// consulted downstream state would restart the pod for failures it cannot fix.
async fn health() -> &'static str {
    "ok"
}

/// Reads a delivery identifier, treating a missing or non-ASCII header as absent.
fn delivery_id(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Hands an event to the sink on a detached task, so the HTTP response is not
/// held while it is processed.
fn submit(sink: &Arc<dyn EventSink>, event: InboundEvent) {
    let sink = Arc::clone(sink);
    tokio::spawn(async move { sink.submit(event) });
}

/// The `outcome` label for a valid webhook: `accepted` when it produced an
/// event, `ignored` when it needs no action.
fn outcome_label(produced_event: bool) -> &'static str {
    if produced_event {
        "accepted"
    } else {
        "ignored"
    }
}

/// `POST /webhook` — Linear.
async fn handle_linear(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    // Accepting now would mean answering 200 for work that will not run.
    if state.draining() {
        metrics::counter!("conductor_webhooks_total", "source" => "linear", "outcome" => "error")
            .increment(1);
        return StatusCode::SERVICE_UNAVAILABLE;
    }

    let payload: LinearWebhook = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "failed to parse Linear payload");
            metrics::counter!("conductor_webhooks_total", "source" => "linear", "outcome" => "bad_payload").increment(1);
            return StatusCode::BAD_REQUEST;
        }
    };

    let delivery = delivery_id(&headers, LINEAR_DELIVERY_HEADER);
    if let Some(change) = state_change(&payload) {
        submit(
            &state.sink,
            InboundEvent::LinearIssueStateChanged {
                change,
                delivery_id: delivery.clone(),
            },
        );
    }
    // A payload cannot be both a transition into Todo and into a closed state,
    // so at most one of these produces an event.
    let closed = closed_issue(payload.clone()).map(|issue| InboundEvent::LinearIssueClosed {
        issue,
        delivery_id: delivery.clone(),
    });
    let event = closed.or_else(|| {
        dispatchable_issue(payload).map(|issue| InboundEvent::LinearIssueTodo {
            issue,
            delivery_id: delivery,
        })
    });
    metrics::counter!("conductor_webhooks_total", "source" => "linear", "outcome" => outcome_label(event.is_some())).increment(1);
    if let Some(event) = event {
        submit(&state.sink, event);
    }

    StatusCode::OK
}

/// `POST /webhook/github` — GitHub.
async fn handle_github(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    if state.draining() {
        metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "error")
            .increment(1);
        return StatusCode::SERVICE_UNAVAILABLE;
    }

    // Signature must be checked against the raw bytes, before any parsing.
    if let Some(secret) = &state.github_webhook_secret {
        let signature = headers
            .get(GITHUB_SIGNATURE_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !verify_github_signature(secret, signature, &body) {
            tracing::warn!("GitHub signature verification failed, dropping event");
            metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "bad_signature").increment(1);
            return StatusCode::UNAUTHORIZED;
        }
    }

    let delivery = delivery_id(&headers, GITHUB_DELIVERY_HEADER);
    let event = headers
        .get(GITHUB_EVENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    match event {
        "issue_comment" => {
            let payload: IssueCommentPayload = match serde_json::from_slice(&body) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %e, "failed to parse issue_comment payload");
                    metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "bad_payload").increment(1);
                    return StatusCode::BAD_REQUEST;
                }
            };
            let author = payload.comment.as_ref().map(|c| c.user.login.clone());
            if author
                .as_deref()
                .is_some_and(|a| is_review_bot(state.review_bot_login.as_deref(), a))
            {
                metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "ignored").increment(1);
                return StatusCode::OK;
            }
            if let Some(command) = review_command(&payload, &state.watched_github_users) {
                metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "accepted").increment(1);
                submit(
                    &state.sink,
                    InboundEvent::ReviewCommand {
                        command,
                        delivery_id: delivery,
                    },
                );
                return StatusCode::OK;
            }
            if payload
                .comment
                .as_ref()
                .is_some_and(|c| is_review_command(&c.body))
            {
                metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "ignored").increment(1);
                return StatusCode::OK;
            }
            let comment = dispatchable_issue_comment(payload, &state.watched_github_users);
            metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => outcome_label(comment.is_some())).increment(1);
            if let Some(comment) = comment {
                submit(
                    &state.sink,
                    InboundEvent::GithubPrComment {
                        comment,
                        kind: PrCommentKind::Comment,
                        delivery_id: delivery,
                    },
                );
            }
        }
        "pull_request_review_comment" => {
            let payload: ReviewCommentPayload = match serde_json::from_slice(&body) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %e, "failed to parse review comment payload");
                    metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "bad_payload").increment(1);
                    return StatusCode::BAD_REQUEST;
                }
            };
            let from_bot = payload
                .comment
                .as_ref()
                .is_some_and(|c| is_review_bot(state.review_bot_login.as_deref(), &c.user.login));
            if from_bot {
                metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "ignored").increment(1);
                return StatusCode::OK;
            }
            let comment = dispatchable_review_comment(payload, &state.watched_github_users);
            metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => outcome_label(comment.is_some())).increment(1);
            if let Some(comment) = comment {
                submit(
                    &state.sink,
                    InboundEvent::GithubPrComment {
                        comment,
                        kind: PrCommentKind::ReviewComment,
                        delivery_id: delivery,
                    },
                );
            }
        }
        "pull_request" => {
            let payload: PullRequestEventPayload = match serde_json::from_slice(&body) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %e, "failed to parse pull_request payload");
                    metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "bad_payload").increment(1);
                    return StatusCode::BAD_REQUEST;
                }
            };
            if let Some(push) = pr_push(&payload) {
                metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "accepted").increment(1);
                submit(
                    &state.sink,
                    InboundEvent::GithubPrPushed {
                        repo: push.repo,
                        pr_number: push.pr_number,
                        head_sha: push.head_sha,
                        delivery_id: delivery,
                    },
                );
                return StatusCode::OK;
            }
            if let Some(ready) = crate::github::pr_ready(&payload) {
                metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "accepted").increment(1);
                submit(
                    &state.sink,
                    InboundEvent::GithubPrReady {
                        repo: ready.repo,
                        pr_number: ready.pr_number,
                        head_sha: ready.head_sha,
                        delivery_id: delivery,
                    },
                );
                return StatusCode::OK;
            }
            if let Some(closed) = crate::github::dependabot_closed(&payload) {
                metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "accepted").increment(1);
                submit(
                    &state.sink,
                    InboundEvent::DependabotPrClosed {
                        repo: closed.repo,
                        pr_number: closed.pr_number,
                        merged: closed.merged,
                        delivery_id: delivery,
                    },
                );
                return StatusCode::OK;
            }
            if let Some(label) = dependency_review_label(
                &payload,
                &state.watched_github_users,
                &state.review_label,
            ) {
                metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "accepted").increment(1);
                submit(
                    &state.sink,
                    InboundEvent::DependencyReviewLabelled {
                        label,
                        delivery_id: delivery,
                    },
                );
                return StatusCode::OK;
            }
            let command = review_label(
                &payload,
                &state.watched_github_users,
                &state.review_label,
            );
            metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => outcome_label(command.is_some())).increment(1);
            if let Some(command) = command {
                submit(
                    &state.sink,
                    InboundEvent::ReviewCommand {
                        command,
                        delivery_id: delivery,
                    },
                );
            }
        }
        "check_suite" | "check_run" => {
            let payload: CheckEventPayload = match serde_json::from_slice(&body) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %e, "failed to parse check payload");
                    metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "bad_payload").increment(1);
                    return StatusCode::BAD_REQUEST;
                }
            };
            let pr_numbers = crate::github::check_pull_requests(&payload);
            let done = checks_completed(&payload);
            metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => outcome_label(done.is_some())).increment(1);
            if let Some(repo) = crate::github::main_suite_completed(&payload) {
                submit(&state.sink, InboundEvent::GithubMainChecksCompleted { repo });
            }
            if let Some((repo, head_sha)) = done {
                submit(
                    &state.sink,
                    InboundEvent::GithubChecksCompleted {
                        repo,
                        head_sha,
                        pr_numbers,
                        delivery_id: delivery,
                    },
                );
            }
        }
        "workflow_run" => {
            let payload: WorkflowRunPayload = match serde_json::from_slice(&body) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(error = %e, "failed to parse workflow_run payload");
                    metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "bad_payload").increment(1);
                    return StatusCode::BAD_REQUEST;
                }
            };
            let completed = payload.action.as_deref() == Some("completed");
            let run = payload.workflow_run.filter(|_| completed);
            let done = payload.repository.zip(run);
            metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => outcome_label(done.is_some())).increment(1);
            if let Some((repository, run)) = done {
                submit(
                    &state.sink,
                    InboundEvent::WorkflowRunCompleted {
                        repo: repository.full_name,
                        run,
                        delivery_id: delivery,
                    },
                );
            }
        }
        // Other events are accepted and ignored so the sender does not retry.
        _ => metrics::counter!("conductor_webhooks_total", "source" => "github", "outcome" => "ignored").increment(1),
    }

    StatusCode::OK
}
