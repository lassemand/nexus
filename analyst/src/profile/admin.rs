//! The admin API, bound to the loopback interface only (`ADMIN_PORT`): the CLI
//! reaches it through `kubectl exec` or a port-forward, never over the
//! network, so it has no authentication.
//!
//! * `POST /profiles/<ticker>/<mic>/static`: queues a static profile run now.
//!   202 `{"status": "queued", "run_id"}`; 200 `{"status": "already_active",
//!   "run_id"}` when one is queued or running; 404 for a company that is not
//!   registered; 403 for one outside `ANALYST_TICKERS`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::json;
use tracing::warn;

use super::triggers::{ManualOutcome, ProfileTriggers};

/// The admin routes.
pub fn router(triggers: ProfileTriggers) -> Router {
    Router::new()
        .route("/profiles/{ticker}/{mic}/static", post(request_static))
        .with_state(triggers)
}

async fn request_static(
    State(triggers): State<ProfileTriggers>,
    Path((ticker, mic)): Path<(String, String)>,
) -> Response {
    let (ticker, mic) = (ticker.trim().to_uppercase(), mic.trim().to_uppercase());
    match triggers.request_static(&ticker, &mic).await {
        Ok(ManualOutcome::Queued(run_id)) => (
            StatusCode::ACCEPTED,
            Json(json!({ "status": "queued", "run_id": run_id })),
        )
            .into_response(),
        Ok(ManualOutcome::AlreadyActive(run_id)) => (
            StatusCode::OK,
            Json(json!({ "status": "already_active", "run_id": run_id })),
        )
            .into_response(),
        Ok(ManualOutcome::NotRegistered) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("{ticker}:{mic} is not a registered company") })),
        )
            .into_response(),
        Ok(ManualOutcome::NotAllowed) => (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": format!("{ticker}:{mic} is outside ANALYST_TICKERS") })),
        )
            .into_response(),
        Err(error) => {
            warn!(%ticker, %mic, %error, "cannot queue a profile run");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "database error" })),
            )
                .into_response()
        }
    }
}

/// Serves the admin API on `listener` until `shutdown` completes.
pub async fn serve(
    listener: tokio::net::TcpListener,
    triggers: ProfileTriggers,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, router(triggers))
        .with_graceful_shutdown(shutdown)
        .await
}
