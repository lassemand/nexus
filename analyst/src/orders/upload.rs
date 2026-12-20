//! `POST /order-limits`: an order-limit Job's proposal, "no limits" or abort
//! (NEX-350), on the API port the Jobs reach, authorised like the other Jobs
//! by the SHA-256 of a one-time bearer token per run.
//!
//! * `{"limits": {...}}`: the service runs the checks. Passed: 201, the run
//!   succeeds and the version is active (or held under the owner's override).
//!   Failed: 422 with `failed` as `[{check, expected, actual}]`; the third
//!   failed upload ends the run as `rejected`. The active limits never change
//!   on a failed upload.
//! * `{"no_limits": "<reason>"}`: 201, stored with its reason; the active agent
//!   limits are switched off, unless the owner has set an override.
//! * `{"abort": "<reason>"}`: 200, the run failed (retried at most twice), or,
//!   with `failure_reason: "rate_limited"`, back in the queue without using an
//!   attempt.
//!
//! Bad JSON or unknown fields: 400 with the field names. A run that is not
//! running: 409.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use super::decide::{LimitUnit, Limits};
use super::limits::{OrderError, OrderLimits, ProposedLimits};
use super::runs::{OrderRun, OrderRuns, RunEnd, MAX_UPLOADS};
use crate::api::{bearer, clipped, constant_time_eq, MAX_UPLOAD_BYTES};
use crate::clock::Clock;
use crate::metrics;
use crate::pause::{ClaudePause, JobKind};
use crate::store::FailureReason;

const TOP_LEVEL: &[&str] = &[
    "limits",
    "no_limits",
    "abort",
    "stats",
    "transcript",
    "failure_reason",
    "rate_limit_resets_at",
];
const LIMITS_FIELDS: &[&str] = &[
    "unit",
    "min_firm_capacity_mw",
    "min_framework_capacity_mw",
    "currency",
    "min_firm_value",
    "min_framework_value",
    "hold_minutes",
    "fx_rates",
    "rationale",
    "sources",
];
const FX_FIELDS: &[&str] = &["from", "rate", "as_of", "source"];

/// What the upload handler needs.
#[derive(Clone)]
pub struct UploadState {
    /// The runs.
    pub runs: OrderRuns,
    /// The limits and their checks.
    pub limits: OrderLimits,
    /// The shared Claude pause.
    pub pause: Option<Arc<ClaudePause>>,
    /// The time.
    pub clock: Arc<dyn Clock>,
}

/// The upload route, merged into the API router.
pub fn router(state: UploadState) -> Router {
    Router::new()
        .route("/order-limits", post(post_order_limits))
        .with_state(state)
}

fn reply(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn counted(status: StatusCode, outcome: &'static str, body: Value) -> Response {
    metrics::order_limit_upload(outcome);
    reply(status, body)
}

fn bad_fields(fields: Vec<String>, why: &str) -> Response {
    counted(
        StatusCode::BAD_REQUEST,
        "bad_request",
        json!({"error": why, "fields": fields}),
    )
}

fn database(run_id: i64, error: &dyn std::fmt::Display) -> Response {
    warn!(run_id, %error, "cannot store an order-limit upload");
    reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({"error": "database error"}),
    )
}

fn conflict() -> Response {
    counted(
        StatusCode::CONFLICT,
        "conflict",
        json!({"error": "the run is not running"}),
    )
}

fn unknown(object: &Value, allowed: &[&str], prefix: &str) -> Vec<String> {
    object
        .as_object()
        .map(|map| {
            map.keys()
                .filter(|key| !allowed.contains(&key.as_str()))
                .map(|key| format!("{prefix}{key}"))
                .collect()
        })
        .unwrap_or_default()
}

/// Checks the shape of an upload: exactly one of `limits`, `no_limits` and
/// `abort`, and no field the format does not name. Returns the names of the
/// offending fields.
pub fn shape_problems(body: &Value) -> Vec<String> {
    if !body.is_object() {
        return vec!["(body)".to_owned()];
    }
    let mut problems = unknown(body, TOP_LEVEL, "");
    let given: BTreeSet<&str> = ["limits", "no_limits", "abort"]
        .into_iter()
        .filter(|key| body.get(*key).is_some())
        .collect();
    if given.len() != 1 {
        problems.push("limits|no_limits|abort".to_owned());
    }
    if let Some(limits) = body.get("limits") {
        if !limits.is_object() {
            problems.push("limits".to_owned());
        }
        problems.extend(unknown(limits, LIMITS_FIELDS, "limits."));
        let unit = match limits.get("unit") {
            None | Some(Value::Null) => Some(LimitUnit::Money),
            Some(unit) => unit.as_str().and_then(LimitUnit::parse),
        };
        let (required, foreign): (&[&str], &[&str]) = match unit {
            Some(LimitUnit::Money) => (
                &["currency", "min_firm_value"],
                &["min_firm_capacity_mw", "min_framework_capacity_mw"],
            ),
            Some(LimitUnit::CapacityMw) => (
                &["min_firm_capacity_mw"],
                &[
                    "currency",
                    "min_firm_value",
                    "min_framework_value",
                    "fx_rates",
                ],
            ),
            None => {
                problems.push("limits.unit".to_owned());
                (&[], &[])
            }
        };
        for field in required
            .iter()
            .chain(&["hold_minutes", "rationale", "sources"])
        {
            if limits.get(*field).is_none() {
                problems.push(format!("limits.{field}"));
            }
        }
        for field in foreign {
            if limits
                .get(*field)
                .is_some_and(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty()))
            {
                problems.push(format!("limits.{field}"));
            }
        }
        if let Some(rates) = limits.get("fx_rates").and_then(Value::as_array) {
            for (i, rate) in rates.iter().enumerate() {
                problems.extend(unknown(rate, FX_FIELDS, &format!("limits.fx_rates[{i}].")));
            }
        }
    }
    problems
}

/// Reads the limits of a well-shaped upload.
pub fn read_limits(limits: &Value, run: &OrderRun) -> Result<ProposedLimits, Vec<String>> {
    let parsed: Limits =
        serde_json::from_value(limits.clone()).map_err(|error| vec![format!("limits: {error}")])?;
    let rationale = limits
        .get("rationale")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .ok_or_else(|| vec!["limits.rationale".to_owned()])?;
    let sources: Vec<String> = limits
        .get("sources")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if sources.is_empty() {
        return Err(vec!["limits.sources".to_owned()]);
    }
    Ok(ProposedLimits {
        limits: parsed,
        rationale: rationale.to_owned(),
        sources,
        proposed_by: Some(format!("order-limits run {}", run.id)),
    })
}

async fn post_order_limits(
    State(state): State<UploadState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(token) = bearer(&headers) else {
        metrics::order_limit_upload("unauthorized");
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let hash = hex::encode(Sha256::digest(token.as_bytes()));
    let run = match state.runs.run_for_upload(&hash).await {
        Ok(Some(run))
            if run
                .upload_token_hash
                .as_deref()
                .is_some_and(|stored| constant_time_eq(stored.as_bytes(), hash.as_bytes())) =>
        {
            run
        }
        Ok(_) => {
            metrics::order_limit_upload("unauthorized");
            return StatusCode::UNAUTHORIZED.into_response();
        }
        Err(error) => return database(0, &error),
    };
    if run.status != "running" {
        return conflict();
    }
    let too_large = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|len| len > MAX_UPLOAD_BYTES);
    if too_large {
        return crate::api::payload_too_large();
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_UPLOAD_BYTES).await else {
        return crate::api::payload_too_large();
    };
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => return bad_fields(vec!["(body)".to_owned()], &format!("not JSON: {error}")),
    };
    let problems = shape_problems(&body);
    if !problems.is_empty() {
        return bad_fields(problems, "unknown, missing or conflicting fields");
    }
    let record = crate::run_record::from_body(&body);
    let now = state.clock.now();
    if let Some(reason) = body.get("abort") {
        let Some(reason) = reason.as_str().map(str::trim).filter(|r| !r.is_empty()) else {
            return bad_fields(vec!["abort".to_owned()], "abort must be a non-empty string");
        };
        return abort(&state, &run, &clipped(reason), &record, now).await;
    }
    if let Some(reason) = body.get("no_limits") {
        let Some(reason) = reason.as_str().map(str::trim).filter(|r| !r.is_empty()) else {
            return bad_fields(
                vec!["no_limits".to_owned()],
                "no_limits must be a non-empty string",
            );
        };
        let reason = clipped(reason);
        if let Err(error) = state
            .limits
            .decline(&run.ticker, &run.exchange_mic, &reason)
            .await
        {
            return match error {
                OrderError::NotEnabled(..) => conflict(),
                other => database(run.id, &other),
            };
        }
        return match state
            .runs
            .finish(
                run.id,
                RunEnd::NoLimits,
                Some(&reason),
                &record,
                None,
                false,
                now,
            )
            .await
        {
            Ok(Some(ended)) => {
                metrics::order_limit_run_ended(&ended.run, RunEnd::NoLimits.as_str(), now);
                resolved(&state).await;
                info!(run_id = run.id, ticker = %run.ticker, %reason, "the agent proposed no order limits");
                counted(
                    StatusCode::CREATED,
                    "no_limits",
                    json!({"status": "no_limits"}),
                )
            }
            Ok(None) => conflict(),
            Err(error) => database(run.id, &error),
        };
    }
    let proposed = match read_limits(body.get("limits").unwrap_or(&Value::Null), &run) {
        Ok(proposed) => proposed,
        Err(fields) => return bad_fields(fields, "the limits cannot be read"),
    };
    let stored = match state
        .limits
        .propose(&run.ticker, &run.exchange_mic, proposed)
        .await
    {
        Ok(stored) => stored,
        Err(OrderError::NotEnabled(..)) => return conflict(),
        Err(error) => return database(run.id, &error),
    };
    if stored.report.outcome.activates() {
        return match state
            .runs
            .finish(
                run.id,
                RunEnd::Succeeded,
                None,
                &record,
                Some(stored.version.id),
                true,
                now,
            )
            .await
        {
            Ok(Some(ended)) => {
                metrics::order_limit_run_ended(&ended.run, RunEnd::Succeeded.as_str(), now);
                resolved(&state).await;
                counted(
                    StatusCode::CREATED,
                    "accepted",
                    json!({
                        "status": stored.version.status,
                        "version": stored.version.version,
                        "checks": stored.report.checks,
                    }),
                )
            }
            Ok(None) => conflict(),
            Err(error) => database(run.id, &error),
        };
    }
    let failed: Vec<Value> = stored
        .report
        .failed()
        .iter()
        .map(|c| json!({"check": c.name, "expected": c.required, "actual": c.found}))
        .collect();
    let detail = clipped(
        &stored
            .report
            .failed()
            .iter()
            .map(|c| format!("{}: {} (expected {})", c.name, c.found, c.required))
            .collect::<Vec<_>>()
            .join("; "),
    );
    let uploads = match state.runs.count_failed_upload(run.id, &detail).await {
        Ok(Some(uploads)) => uploads,
        Ok(None) => return conflict(),
        Err(error) => return database(run.id, &error),
    };
    if uploads < MAX_UPLOADS {
        info!(
            run_id = run.id,
            uploads, "order limits failed their checks; the agent may correct them"
        );
        return counted(
            StatusCode::UNPROCESSABLE_ENTITY,
            "failed_checks",
            json!({
                "status": "failed_checks",
                "outcome": stored.report.outcome,
                "failed": failed,
                "uploads_left": MAX_UPLOADS - uploads,
            }),
        );
    }
    match state
        .runs
        .finish(
            run.id,
            RunEnd::Rejected,
            Some(&detail),
            &record,
            None,
            false,
            now,
        )
        .await
    {
        Ok(Some(ended)) => {
            metrics::order_limit_run_ended(&ended.run, RunEnd::Rejected.as_str(), now);
            resolved(&state).await;
            info!(run_id = run.id, ticker = %run.ticker, "order-limit run rejected after its last upload");
            counted(
                StatusCode::UNPROCESSABLE_ENTITY,
                "rejected",
                json!({
                    "status": "rejected",
                    "outcome": stored.report.outcome,
                    "failed": failed,
                    "uploads_left": 0,
                }),
            )
        }
        Ok(None) => conflict(),
        Err(error) => database(run.id, &error),
    }
}

async fn resolved(state: &UploadState) {
    if let Some(pause) = &state.pause {
        if let Err(error) = pause.resolved().await {
            warn!(%error, "cannot end the Claude pause recovery");
        }
    }
}

async fn abort(
    state: &UploadState,
    run: &OrderRun,
    reason: &str,
    record: &crate::store::RunRecord,
    now: chrono::DateTime<chrono::Utc>,
) -> Response {
    if record.failure_reason == Some(FailureReason::RateLimited) {
        if let Some(pause) = &state.pause {
            let until = match pause
                .rate_limited(
                    JobKind::OrderLimits,
                    run.id,
                    run.started_at,
                    record.rate_limit_resets_at,
                )
                .await
            {
                Ok(until) => until,
                Err(error) => return database(run.id, &error),
            };
            return match state.runs.requeue_rate_limited(run.id, until, reason).await {
                Ok(true) => {
                    metrics::order_limit_run_ended(run, "rate_limited", now);
                    info!(run_id = run.id, run_after = %until, "the order-limit run hit the Claude usage limit: back in the queue");
                    counted(
                        StatusCode::OK,
                        "aborted",
                        json!({"status": "aborted", "requeued_until": until}),
                    )
                }
                Ok(false) => conflict(),
                Err(error) => database(run.id, &error),
            };
        }
    }
    if let Some(pause) = &state.pause {
        if let Err(error) = pause.release_run(run.started_at).await {
            warn!(%error, "cannot release the Claude probe slot");
        }
    }
    match state
        .runs
        .finish(
            run.id,
            RunEnd::Failed,
            Some(reason),
            record,
            None,
            false,
            now,
        )
        .await
    {
        Ok(Some(ended)) => {
            metrics::order_limit_run_ended(&ended.run, RunEnd::Failed.as_str(), now);
            info!(run_id = run.id, %reason, retry = ?ended.retry, "the order-limit run was aborted");
            counted(
                StatusCode::OK,
                "aborted",
                json!({"status": "aborted", "retry": ended.retry}),
            )
        }
        Ok(None) => conflict(),
        Err(error) => database(run.id, &error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_limits_have_their_own_fields() {
        let capacity = json!({
            "limits": {"unit": "capacity_mw", "min_firm_capacity_mw": "250", "hold_minutes": 60,
                       "rationale": "orders are stated in MW", "sources": ["x"]}
        });
        assert_eq!(shape_problems(&capacity), Vec::<String>::new());
        let mixed = json!({
            "limits": {"unit": "capacity_mw", "currency": "DKK", "min_firm_capacity_mw": "250",
                       "min_firm_value": "1", "hold_minutes": 60, "rationale": "r",
                       "sources": ["x"]}
        });
        let problems = shape_problems(&mixed);
        assert!(
            problems.contains(&"limits.currency".to_owned()),
            "{problems:?}"
        );
        assert!(
            problems.contains(&"limits.min_firm_value".to_owned()),
            "{problems:?}"
        );
        let missing = json!({
            "limits": {"unit": "capacity_mw", "hold_minutes": 60, "rationale": "r",
                       "sources": ["x"]}
        });
        assert_eq!(
            shape_problems(&missing),
            vec!["limits.min_firm_capacity_mw".to_owned()]
        );
        let money_with_mw = json!({
            "limits": {"currency": "DKK", "min_firm_value": "1", "min_firm_capacity_mw": "250",
                       "hold_minutes": 60, "rationale": "r", "sources": ["x"]}
        });
        assert_eq!(
            shape_problems(&money_with_mw),
            vec!["limits.min_firm_capacity_mw".to_owned()]
        );
        let bad_unit = json!({
            "limits": {"unit": "gw", "hold_minutes": 60, "rationale": "r", "sources": ["x"]}
        });
        assert_eq!(shape_problems(&bad_unit), vec!["limits.unit".to_owned()]);
    }

    #[test]
    fn unknown_and_missing_fields_are_named() {
        let body = json!({
            "limits": {"currency": "SEK", "min_firm_value": "1", "hold_minutes": 60,
                       "rationale": "r", "sources": ["s"], "color": "red",
                       "fx_rates": [{"from": "EUR", "rate": "11", "as_of": "2026-12-01", "source": "x", "extra": 1}]},
            "bonus": true
        });
        let problems = shape_problems(&body);
        assert!(problems.contains(&"bonus".to_owned()));
        assert!(problems.contains(&"limits.color".to_owned()));
        assert!(problems.contains(&"limits.fx_rates[0].extra".to_owned()));
        let missing = shape_problems(&json!({"limits": {"currency": "SEK"}}));
        assert!(missing.contains(&"limits.min_firm_value".to_owned()));
        assert!(missing.contains(&"limits.rationale".to_owned()));
        assert_eq!(
            shape_problems(&json!({"abort": "x", "no_limits": "y"})),
            ["limits|no_limits|abort"]
        );
        assert!(shape_problems(&json!({"no_limits": "no link", "stats": {}})).is_empty());
    }
}
