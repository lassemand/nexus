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
    intake::{self, Intake, Source},
    EventSink, InboundEvent,
};

/// Default bind address. All interfaces, because this runs in a container where
/// the only reachable address is the pod IP; `CONDUCTOR_BIND` overrides it.
pub const DEFAULT_BIND: &str = "0.0.0.0:8788";

/// State shared by all handlers.
#[derive(Clone)]
pub struct AppState {
    /// Where accepted events go.
    pub sink: Arc<dyn EventSink>,
    /// Checks, parses and filters each webhook.
    pub intake: Intake,
    /// Set once shutdown begins, after which webhooks are refused.
    pub shutting_down: Arc<AtomicBool>,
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
        .route(intake::LINEAR_PATH, post(handle_linear))
        .route(intake::GITHUB_PATH, post(handle_github))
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

/// Hands an event to the sink on a detached task, so the HTTP response is not
/// held while it is processed.
fn submit(sink: &Arc<dyn EventSink>, event: InboundEvent) {
    let sink = Arc::clone(sink);
    tokio::spawn(async move { sink.submit(event) });
}

/// `POST /webhook` — Linear.
async fn handle_linear(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    handle(&state, Source::Linear, &headers, &body)
}

/// `POST /webhook/github` — GitHub.
async fn handle_github(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> StatusCode {
    handle(&state, Source::Github, &headers, &body)
}

fn handle(state: &AppState, source: Source, headers: &HeaderMap, body: &[u8]) -> StatusCode {
    // Accepting now would mean answering 200 for work that will not run.
    if state.draining() {
        intake::count(source, "error");
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    match state.intake.events(source, headers, body) {
        Ok(events) => {
            for event in events {
                submit(&state.sink, event);
            }
            StatusCode::OK
        }
        Err(rejected) => rejected.status(),
    }
}
