//! The analyst's HTTP API on `API_PORT` (8081): the probes, and the kernel
//! upload that preparation Jobs POST to.
//!
//! * `GET /healthz`: 200 while the process runs.
//! * `GET /readyz`: 200 once the accepted kernels are preloaded, 503 before.
//! * `POST /kernels`: a Job's kernel or abort (`verdict/prep/README.md`, "The
//!   upload"), authorised by the run's upload token.
//! * `POST /profiles`: a profile Job's facts or abort, authorised by the
//!   profile run's upload token (`analyst/README.md`, "Company profiles").
//!   An upload that does not match the profile schema is 422 with every
//!   problem; the run stays running so the Job can correct it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Utc};

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::acceptance::{validate, UploadedFixture, Validation};
use crate::clock::Clock;
use crate::metrics;
use crate::registry::KernelRegistry;
use crate::runtime::{KernelRuntime, LoadedKernel};
use crate::scheduler::{RunResult, Scheduler, SchedulerError};
use crate::store::{ClosedRun, FailureReason, NewKernel, RunRecord, Store, UploadRun};

/// The largest upload body accepted: a module and a transcript of up to 8 MiB
/// each, base64 encoded, and the source, tests and fixtures.
pub const MAX_UPLOAD_BYTES: usize = 32 * 1024 * 1024;
/// The abort reason that cancels the target instead of retrying.
pub const ALREADY_RELEASED: &str = "already_released";
/// The longest abort reason or rejection summary stored with a run.
pub const MAX_DETAIL_CHARS: usize = 2000;

/// What the API needs.
#[derive(Clone)]
pub struct ApiState {
    /// The analyst's database.
    pub store: Store,
    /// Closes runs and moves targets on.
    pub scheduler: Arc<Scheduler>,
    /// Loads uploaded kernels.
    pub runtime: Arc<KernelRuntime>,
    /// Where an accepted kernel goes.
    pub registry: Arc<KernelRegistry>,
    /// The time, for the stored rows.
    pub clock: Arc<dyn Clock>,
    /// Set once the accepted kernels are preloaded.
    pub ready: Arc<AtomicBool>,
}

/// The API's routes.
pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .route("/kernels", post(post_kernel))
        .route(
            "/profiles",
            post(crate::profile::upload::post_profile_facts),
        )
        .with_state(state)
}

async fn readyz(State(state): State<ApiState>) -> Response {
    if state.ready.load(Ordering::Acquire) {
        (StatusCode::OK, "ready").into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "preloading kernels").into_response()
    }
}

pub(crate) fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

pub(crate) fn payload_too_large() -> Response {
    error(
        StatusCode::PAYLOAD_TOO_LARGE,
        &format!(
            "the upload is over {} MiB",
            MAX_UPLOAD_BYTES / (1024 * 1024)
        ),
    )
}

fn unauthorized() -> Response {
    metrics::kernel_upload("unauthorized");
    StatusCode::UNAUTHORIZED.into_response()
}

fn conflict() -> Response {
    metrics::kernel_upload("conflict");
    error(StatusCode::CONFLICT, "the run is not running")
}

pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Equal in time that depends only on the length.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a
        .iter()
        .zip(b)
        .fold(0u8, |acc, (x, y)| acc | std::hint::black_box(x ^ y));
    std::hint::black_box(diff) == 0
}

pub(crate) fn clipped(text: &str) -> String {
    text.chars().take(MAX_DETAIL_CHARS).collect()
}

#[derive(Debug, Deserialize)]
struct Upload {
    source: String,
    #[serde(default)]
    tests: Value,
    wasm: String,
    kernel: Value,
    #[serde(default)]
    fixtures: Vec<UploadedFixture>,
    #[serde(default)]
    agent_version: Option<Value>,
}

async fn post_kernel(State(state): State<ApiState>, headers: HeaderMap, body: Body) -> Response {
    let received = Instant::now();
    let Some(token) = bearer(&headers) else {
        return unauthorized();
    };
    let hash = hex::encode(Sha256::digest(token.as_bytes()));
    let run = match state.store.run_for_upload(&hash).await {
        Ok(Some(run)) if constant_time_eq(run.upload_token_hash.as_bytes(), hash.as_bytes()) => run,
        Ok(_) => return unauthorized(),
        Err(err) => {
            warn!(error = %err, "cannot look the upload's run up");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "database error");
        }
    };
    if run.outcome != "running" {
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
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(err) => return error(StatusCode::BAD_REQUEST, &format!("not JSON: {err}")),
    };
    if let Some(reason) = value.get("abort") {
        let Some(reason) = reason.as_str().filter(|r| !r.trim().is_empty()) else {
            return error(StatusCode::BAD_REQUEST, "abort must be a non-empty string");
        };
        let record = crate::run_record::from_body(&value);
        return abort(&state, &run, reason, &record).await;
    }
    let record = crate::run_record::from_body(&value);
    let upload: Upload = match serde_json::from_value(value) {
        Ok(upload) => upload,
        Err(err) => return error(StatusCode::BAD_REQUEST, &format!("not an upload: {err}")),
    };
    if !upload.kernel.is_object() {
        return error(
            StatusCode::BAD_REQUEST,
            "kernel must be the kernel.json object",
        );
    }
    let Some(wasm) = crate::b64::decode(&upload.wasm) else {
        return error(StatusCode::BAD_REQUEST, "wasm is not base64");
    };
    accept_or_reject(&state, &run, upload, wasm, record, received).await
}

async fn abort(state: &ApiState, run: &UploadRun, reason: &str, record: &RunRecord) -> Response {
    let run_id = run.id;
    let live = run.test_run_id.is_none();
    let reason = clipped(reason.trim());
    let result = match record.failure_reason {
        Some(FailureReason::RateLimited) => RunResult::RateLimited,
        None => RunResult::Failed,
    };
    let closed = if reason == ALREADY_RELEASED {
        state
            .scheduler
            .cancel_released(run_id, &reason, record)
            .await
    } else {
        state
            .scheduler
            .finish_recorded(run_id, result, Some(&reason), record)
            .await
    };
    match closed {
        Ok(closed) => {
            if live {
                metrics::kernel_upload("aborted");
                metrics::prep_run_stats(closed.image.as_deref(), result.reason(), &record.stats);
            }
            info!(run_id, %reason, outcome = result.reason(), "the preparation was aborted");
            (StatusCode::OK, Json(json!({ "status": "aborted" }))).into_response()
        }
        Err(SchedulerError::NotRunning(_)) => conflict(),
        Err(err) => {
            warn!(run_id, error = %err, "cannot close an aborted run");
            error(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

fn load_and_validate(
    runtime: &KernelRuntime,
    run_id: i64,
    wasm: &[u8],
    kernel_json: &Value,
    fixtures: &[UploadedFixture],
    cutoff: DateTime<Utc>,
) -> (Option<LoadedKernel>, Validation) {
    match runtime.load(u64::try_from(run_id).unwrap_or(0), wasm) {
        Ok(kernel) => {
            let validation = validate(&kernel, kernel_json, fixtures, cutoff);
            (Some(kernel), validation)
        }
        Err(err) => (None, Validation::load_failed(err.to_string())),
    }
}

async fn accept_or_reject(
    state: &ApiState,
    run: &UploadRun,
    upload: Upload,
    wasm: Vec<u8>,
    record: RunRecord,
    received: Instant,
) -> Response {
    let (run_id, target_id, cutoff) = (run.id, run.target_id, run.cutoff);
    let runtime = Arc::clone(&state.runtime);
    let kernel_json = upload.kernel.clone();
    let fixtures = upload.fixtures.clone();
    let module = wasm.clone();
    let checked = tokio::task::spawn_blocking(move || {
        load_and_validate(&runtime, run_id, &module, &kernel_json, &fixtures, cutoff)
    })
    .await;
    let (kernel, validation) = match checked {
        Ok(checked) => checked,
        Err(err) => (
            None,
            Validation::load_failed(format!("validation panicked: {err}")),
        ),
    };
    let accepted = validation.accepted() && kernel.is_some();
    let summary = validation.summary();
    let agent_version = crate::kernel_input::agent_version_of(
        upload.agent_version.as_ref().and_then(Value::as_str),
    );
    let record = crate::run_record::with_output(
        record,
        wasm.len(),
        &upload.source,
        &upload.kernel,
        upload.fixtures.len(),
        serde_json::to_value(&validation).unwrap_or(Value::Null),
    );
    let metadata = json!({
        "kernel": upload.kernel,
        "tests": upload.tests,
        "fixtures": upload
            .fixtures
            .iter()
            .map(|f| json!({ "news_id": f.news_id, "lang": f.lang, "foreign": f.foreign }))
            .collect::<Vec<_>>(),
    });
    let row = NewKernel {
        target_id,
        test_run_id: run.test_run_id,
        source: upload.source,
        sha256: hex::encode(Sha256::digest(&wasm)),
        wasm,
        metadata,
        accepted,
        rejection_reason: (!accepted).then(|| summary.clone()),
        created_at: state.clock.now(),
        agent_version: agent_version.clone(),
    };
    let (result, detail) = if accepted {
        (RunResult::Succeeded, None)
    } else {
        (RunResult::Rejected, Some(clipped(&summary)))
    };
    let finished = state
        .scheduler
        .finish_upload(run_id, result, detail.as_deref(), &row, &record)
        .await;
    match finished {
        Ok(closed) => {
            if target_id.is_some() {
                metrics::prep_run_stats(closed.image.as_deref(), result.outcome(), &record.stats);
            }
            let kernel = kernel.map(|kernel| kernel.with_agent_version(agent_version));
            respond_stored(
                state,
                run_id,
                target_id,
                accepted,
                kernel,
                closed,
                &validation,
                received,
            )
        }
        Err(SchedulerError::NotRunning(_)) => conflict(),
        Err(err) => {
            warn!(run_id, error = %err, "cannot store an uploaded kernel");
            error(StatusCode::INTERNAL_SERVER_ERROR, "database error")
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn respond_stored(
    state: &ApiState,
    run_id: i64,
    target_id: Option<i64>,
    accepted: bool,
    kernel: Option<LoadedKernel>,
    closed: ClosedRun,
    validation: &Validation,
    received: Instant,
) -> Response {
    let Some(stored) = closed.kernel else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the kernel was not stored",
        );
    };
    match accepted {
        true => {
            if let (Some(target_id), Some(kernel)) = (target_id, kernel) {
                let id = u64::try_from(stored.id).unwrap_or(0);
                state
                    .registry
                    .insert(target_id, Arc::new(kernel.with_id(id)));
            }
            if target_id.is_some() {
                metrics::kernel_accepted(received.elapsed());
                metrics::kernel_upload("accepted");
            }
            info!(
                run_id,
                ?target_id,
                kernel_id = stored.id,
                version = stored.version,
                "kernel accepted"
            );
            (
                StatusCode::CREATED,
                Json(json!({ "status": "accepted", "kernel_id": stored.id, "version": stored.version })),
            )
                .into_response()
        }
        false => {
            if target_id.is_some() {
                metrics::kernel_upload("rejected");
                for check in validation.failed_checks() {
                    metrics::kernel_rejection(check.as_str());
                }
            }
            info!(
                run_id,
                ?target_id,
                kernel_id = stored.id,
                failures = validation.failures.len(),
                "kernel rejected"
            );
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "status": "rejected",
                    "kernel_id": stored.id,
                    "version": stored.version,
                    "failures": validation.failures,
                })),
            )
                .into_response()
        }
    }
}

/// Serves the API on `listener` until `shutdown` completes.
pub async fn serve(
    listener: tokio::net::TcpListener,
    state: ApiState,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
}

/// Serves the API with `extra` routes merged in (the order-limit upload,
/// [`crate::orders::upload::router`]), on `listener` until `shutdown`.
pub async fn serve_with(
    listener: tokio::net::TcpListener,
    state: ApiState,
    extra: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, router(state).merge(extra))
        .with_graceful_shutdown(shutdown)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_tokens() {
        let mut headers = HeaderMap::new();
        assert_eq!(bearer(&headers), None);
        headers.insert(header::AUTHORIZATION, "Bearer abc".parse().expect("header"));
        assert_eq!(bearer(&headers), Some("abc"));
        headers.insert(
            header::AUTHORIZATION,
            "bearer  abc ".parse().expect("header"),
        );
        assert_eq!(bearer(&headers), Some("abc"));
        headers.insert(header::AUTHORIZATION, "Basic abc".parse().expect("header"));
        assert_eq!(bearer(&headers), None);
        headers.insert(header::AUTHORIZATION, "Bearer ".parse().expect("header"));
        assert_eq!(bearer(&headers), None);
    }

    #[test]
    fn constant_time_comparison() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }
}
