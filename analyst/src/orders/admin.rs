//! The admin API of the order limits, on the loopback-only admin listener
//! (`ADMIN_PORT`, never the API port a preparation Job can reach).
//!
//! * `GET /orders/companies`: every company that was ever enabled, with its
//!   state and active limits.
//! * `GET /orders/companies/<ticker>/<mic>`: state, active and newest
//!   version, the newest version's latest checks, and the history (cached
//!   minute-bar moves only); 404 if never enabled.
//! * `POST /orders/companies/<ticker>/<mic>/enable`: 200 `{"changed"}`; 422
//!   for a company that is not registered. Enabling twice changes nothing.
//! * `POST /orders/companies/<ticker>/<mic>/disable`: 200 `{"changed"}`.
//! * `PUT /orders/companies/<ticker>/<mic>/override` with the limits,
//!   `rationale` and `sources`: 201 with the version and its range checks; 422
//!   when they fail the ranges, 409 when the company is not enabled.
//! * `DELETE /orders/companies/<ticker>/<mic>/override`: 200 with the agent
//!   version restored, if any; 404 without an active override.
//! * `POST /orders/companies/<ticker>/<mic>/runs`: queues an order-limit run
//!   (NEX-350): 202 `{"run_id"}`, 200 `{"status": "already_active"}` while one
//!   is queued or running, 409 when the company is not enabled, 503 when
//!   order-limit runs are off (no `PREP_IMAGE`).
//! * `GET /orders/companies/<ticker>/<mic>/runs`: its 20 newest runs.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tracing::warn;

use super::limits::{OrderError, OrderLimits, ProposedLimits};

/// The order limits' admin routes.
pub fn router(limits: OrderLimits) -> Router {
    Router::new()
        .route("/orders/companies", get(list))
        .route("/orders/companies/{ticker}/{mic}", get(show))
        .route("/orders/companies/{ticker}/{mic}/enable", post(enable))
        .route("/orders/companies/{ticker}/{mic}/disable", post(disable))
        .route(
            "/orders/companies/{ticker}/{mic}/override",
            axum::routing::put(set_override).delete(remove_override),
        )
        .route(
            "/orders/companies/{ticker}/{mic}/runs",
            post(request_run).get(list_runs),
        )
        .with_state(limits)
}

const RUNS_OFF: &str = "order-limit runs are off (PREP_IMAGE is not set)";

async fn request_run(
    State(limits): State<OrderLimits>,
    Path((ticker, mic)): Path<(String, String)>,
) -> Response {
    use super::runs::{Queued, RunTrigger};
    match limits
        .request_run(&ticker, &mic, RunTrigger::Manual, None)
        .await
    {
        Ok(Some(Queued::Queued(id))) => reply(StatusCode::ACCEPTED, json!({"run_id": id})),
        Ok(Some(Queued::AlreadyActive | Queued::AlreadyFired | Queued::FollowUp(_))) => {
            reply(StatusCode::OK, json!({"status": "already_active"}))
        }
        Ok(None) => reply(StatusCode::SERVICE_UNAVAILABLE, json!({"error": RUNS_OFF})),
        Err(error) => failure(error),
    }
}

async fn list_runs(
    State(limits): State<OrderLimits>,
    Path((ticker, mic)): Path<(String, String)>,
) -> Response {
    match limits.runs(&ticker, &mic, 20).await {
        Ok(Some(runs)) => reply(StatusCode::OK, json!({"runs": runs})),
        Ok(None) => reply(StatusCode::SERVICE_UNAVAILABLE, json!({"error": RUNS_OFF})),
        Err(error) => failure(OrderError::Database(error)),
    }
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn failure(error: OrderError) -> Response {
    match error {
        OrderError::Unregistered(..) => reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": error.to_string()}),
        ),
        OrderError::NotEnabled(..) => {
            reply(StatusCode::CONFLICT, json!({"error": error.to_string()}))
        }
        OrderError::NoOverride(..) => {
            reply(StatusCode::NOT_FOUND, json!({"error": error.to_string()}))
        }
        OrderError::OutOfRange(report) => reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "the limits fail the value-range checks", "checks": report.checks}),
        ),
        OrderError::Database(error) => {
            warn!(%error, "the order limits admin API could not use the database");
            reply(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error": "database error"}),
            )
        }
    }
}

async fn list(State(limits): State<OrderLimits>) -> Response {
    match limits.companies().await {
        Ok(companies) => reply(StatusCode::OK, json!({"companies": companies})),
        Err(error) => failure(OrderError::Database(error)),
    }
}

async fn show(
    State(limits): State<OrderLimits>,
    Path((ticker, mic)): Path<(String, String)>,
) -> Response {
    match limits.company(&ticker, &mic).await {
        Ok(Some(view)) => (StatusCode::OK, Json(view)).into_response(),
        Ok(None) => reply(
            StatusCode::NOT_FOUND,
            json!({"error": format!("{ticker}:{mic} was never enabled")}),
        ),
        Err(error) => failure(error),
    }
}

async fn enable(
    State(limits): State<OrderLimits>,
    Path((ticker, mic)): Path<(String, String)>,
) -> Response {
    match limits.enable(&ticker, &mic).await {
        Ok(changed) => reply(StatusCode::OK, json!({"enabled": true, "changed": changed})),
        Err(error) => failure(error),
    }
}

async fn disable(
    State(limits): State<OrderLimits>,
    Path((ticker, mic)): Path<(String, String)>,
) -> Response {
    match limits.disable(&ticker, &mic, "owner").await {
        Ok(changed) => reply(
            StatusCode::OK,
            json!({"enabled": false, "changed": changed}),
        ),
        Err(error) => failure(error),
    }
}

async fn set_override(
    State(limits): State<OrderLimits>,
    Path((ticker, mic)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> Response {
    let proposed = match serde_json::from_slice::<ProposedLimits>(&body) {
        Ok(proposed) => proposed,
        Err(error) => {
            return reply(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("the body must be the limits with a rationale: {error}")}),
            )
        }
    };
    match limits.set_override(&ticker, &mic, proposed).await {
        Ok(stored) => (StatusCode::CREATED, Json(stored)).into_response(),
        Err(error) => failure(error),
    }
}

async fn remove_override(
    State(limits): State<OrderLimits>,
    Path((ticker, mic)): Path<(String, String)>,
) -> Response {
    match limits.remove_override(&ticker, &mic).await {
        Ok(restored) => reply(StatusCode::OK, json!({"restored": restored})),
        Err(error) => failure(error),
    }
}
