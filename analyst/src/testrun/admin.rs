//! The admin API that starts and reads test runs, on a loopback-only listener.
//!
//! It is never on the API port (8081): preparation pods can reach that port
//! through the NetworkPolicy, and a test endpoint there would let an agent
//! start runs. [`serve`] refuses a listener that is not bound to a loopback
//! address, and the chart's Service does not expose the port; the CLI reaches
//! it with `kubectl exec` or a port-forward.
//!
//! * `POST /tests {ticker, exchange_mic}`: 201 `{test_id}`; 422 when the
//!   company is unknown or has no released report; 409 with the running test
//!   id when `TEST_MAX_CONCURRENT` runs are active.
//! * `GET /tests/<id>`: the run's status and result.
//! * `GET /tests?limit=&model_version=`: the latest runs, only those of one
//!   model version when given.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;

use crate::testrun::{RequestError, TestRuns};

/// The listing's default and largest page.
pub const DEFAULT_LIMIT: i64 = 20;
/// The most runs one listing returns.
pub const MAX_LIMIT: i64 = 100;

/// The admin API's routes.
pub fn router(tests: Arc<TestRuns>) -> Router {
    Router::new()
        .route("/tests", get(list).post(start))
        .route("/tests/{id}", get(show))
        .with_state(tests)
}

#[derive(Deserialize)]
struct StartBody {
    ticker: String,
    exchange_mic: String,
}

#[derive(Deserialize)]
struct ListParams {
    limit: Option<i64>,
    model_version: Option<String>,
}

fn failure(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn database_error(error: &sqlx::Error) -> Response {
    warn!(%error, "the admin API could not read the database");
    failure(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"error": "database error"}),
    )
}

async fn start(State(tests): State<Arc<TestRuns>>, body: axum::body::Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<StartBody>(&body) else {
        return failure(
            StatusCode::BAD_REQUEST,
            json!({"error": "the body must be {\"ticker\": ..., \"exchange_mic\": ...}"}),
        );
    };
    match tests
        .request(body.ticker.trim(), body.exchange_mic.trim())
        .await
    {
        Ok(id) => failure(StatusCode::CREATED, json!({"test_id": id})),
        Err(RequestError::Busy(id)) => failure(
            StatusCode::CONFLICT,
            json!({"error": "a test run is already running", "test_id": id}),
        ),
        Err(error @ (RequestError::Unprocessable(_) | RequestError::NoReleasedReport(_))) => {
            failure(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"error": "cannot start a test run", "reason": error.to_string()}),
            )
        }
        Err(RequestError::Database(error)) => {
            warn!(%error, "cannot start a test run");
            failure(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "database error"}),
            )
        }
    }
}

async fn show(State(tests): State<Arc<TestRuns>>, Path(id): Path<i64>) -> Response {
    match tests.describe(id).await {
        Ok(Some(run)) => (StatusCode::OK, Json(run)).into_response(),
        Ok(None) => failure(StatusCode::NOT_FOUND, json!({"error": "no such test run"})),
        Err(error) => database_error(&error),
    }
}

async fn list(State(tests): State<Arc<TestRuns>>, Query(params): Query<ListParams>) -> Response {
    let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let model_version = params
        .model_version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    match tests.list(limit, model_version).await {
        Ok(runs) => (StatusCode::OK, Json(json!({"tests": runs}))).into_response(),
        Err(error) => database_error(&error),
    }
}

/// Serves the test-run routes on `listener` until `shutdown` completes.
///
/// # Errors
///
/// As [`serve_router`].
pub async fn serve(
    listener: tokio::net::TcpListener,
    tests: Arc<TestRuns>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    serve_router(listener, router(tests), shutdown).await
}

/// Serves `app` (the test routes, merged with any other admin routes such as
/// the profile triggers) on `listener` until `shutdown` completes.
///
/// # Errors
///
/// An `InvalidInput` error, without serving, when `listener` is not bound to a
/// loopback address; otherwise whatever the server returns.
pub async fn serve_router(
    listener: tokio::net::TcpListener,
    app: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    if !listener.local_addr()?.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the admin API must listen on a loopback address",
        ));
    }
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
}
