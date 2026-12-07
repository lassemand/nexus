//! `POST /profiles`: a profile Job's upload or abort.

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use super::runs::{ProfileError, ProfileRunEnd};
use super::schema::{validate, Problem, ProfileSchema};
use crate::api::{
    bearer, clipped, constant_time_eq, error, payload_too_large, ApiState, MAX_UPLOAD_BYTES,
};
use crate::metrics;

fn outcome(label: &'static str) {
    metrics::profile_upload(label);
}

fn unauthorized() -> Response {
    outcome("unauthorized");
    StatusCode::UNAUTHORIZED.into_response()
}

fn conflict() -> Response {
    outcome("conflict");
    error(StatusCode::CONFLICT, "the run is not running")
}

fn database(run_id: i64, err: &dyn std::fmt::Display) -> Response {
    warn!(run_id, error = %err, "cannot store a profile upload");
    error(StatusCode::INTERNAL_SERVER_ERROR, "database error")
}

fn summary(problems: &[Problem]) -> String {
    let lines: Vec<String> = problems
        .iter()
        .map(|p| format!("{}: {}", p.path, p.problem))
        .collect();
    clipped(&lines.join("; "))
}

pub(crate) async fn post_profile_facts(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(token) = bearer(&headers) else {
        return unauthorized();
    };
    let hash = hex::encode(Sha256::digest(token.as_bytes()));
    let run = match state.store.profile_run_for_upload(&hash).await {
        Ok(Some(run))
            if run
                .upload_token_hash
                .as_deref()
                .is_some_and(|stored| constant_time_eq(stored.as_bytes(), hash.as_bytes())) =>
        {
            run
        }
        Ok(_) => return unauthorized(),
        Err(err) => return database(0, &err),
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
        return payload_too_large();
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_UPLOAD_BYTES).await else {
        return payload_too_large();
    };
    let body: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(err) => return error(StatusCode::BAD_REQUEST, &format!("not JSON: {err}")),
    };
    let record = crate::run_record::from_body(&body);
    let now = state.clock.now();
    if let Some(reason) = body.get("abort") {
        let Some(reason) = reason.as_str().map(str::trim).filter(|r| !r.is_empty()) else {
            return error(StatusCode::BAD_REQUEST, "abort must be a non-empty string");
        };
        let reason = clipped(reason);
        return match state
            .store
            .finish_profile_run(run.id, ProfileRunEnd::Failed, Some(&reason), &record, now)
            .await
        {
            Ok(()) => {
                outcome("aborted");
                metrics::profile_run_ended(&run, "failed", now);
                info!(run_id = run.id, %reason, "the profile run was aborted");
                (StatusCode::OK, Json(json!({ "status": "aborted" }))).into_response()
            }
            Err(ProfileError::NotRunning(_)) => conflict(),
            Err(err) => database(run.id, &err),
        };
    }
    let Some(kind) = run.profile_kind() else {
        return database(run.id, &"the run's kind is not readable");
    };
    let facts = body.get("facts").unwrap_or(&Value::Null);
    let valid = match validate(ProfileSchema::bundled(), &kind.scope(), facts, now) {
        Ok(valid) => valid,
        Err(problems) => {
            outcome("rejected");
            if let Err(err) = state
                .store
                .note_profile_rejection(run.id, &summary(&problems))
                .await
            {
                return match err {
                    ProfileError::NotRunning(_) => conflict(),
                    err => database(run.id, &err),
                };
            }
            info!(
                run_id = run.id,
                problems = problems.len(),
                "profile upload rejected"
            );
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "status": "rejected", "problems": problems })),
            )
                .into_response();
        }
    };
    match state
        .store
        .store_profile_upload(run.id, &valid, &record, now)
        .await
    {
        Ok(stored) => {
            outcome("stored");
            metrics::profile_run_ended(&run, "succeeded", now);
            info!(
                run_id = run.id,
                ticker = %run.ticker,
                exchange_mic = %run.exchange_mic,
                stored = stored.stored,
                unchanged = stored.unchanged,
                "profile facts stored"
            );
            (
                StatusCode::CREATED,
                Json(json!({ "status": "stored", "stored": stored.stored, "unchanged": stored.unchanged })),
            )
                .into_response()
        }
        Err(ProfileError::NotRunning(_)) => conflict(),
        Err(err) => database(run.id, &err),
    }
}
