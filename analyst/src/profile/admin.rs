//! The admin API, bound to the loopback interface only (`ADMIN_PORT`): the CLI
//! reaches it through `kubectl exec` or a port-forward, never over the
//! network, so it has no authentication.
//!
//! * `POST /profiles/<ticker>/<mic>/static`: queues a static profile run now.
//!   202 `{"status": "queued", "run_id"}`; 200 `{"status": "already_active",
//!   "run_id"}` when one is queued or running; 404 for a company that is not
//!   registered; 403 for one outside `ANALYST_TICKERS`.
//! * `POST /profiles/<ticker>/<mic>/dynamic`: the same for a dynamic profile
//!   run: 202 `queued`, or 200 `already_active` while one is queued or running;
//!   409 `dynamic profiles are disabled (PROFILE_DYNAMIC_ENABLED)` while
//!   dynamic profiles are off.
//! * `GET /profiles/<ticker>/<mic>?as_of=<RFC 3339 or YYYY-MM-DD>`: the
//!   profile as known now or at `as_of` ([`Profiles::profile`]).
//! * `GET /profile-runs/<id>`: a run's status, for the CLI to follow.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use tracing::warn;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Deserialize;

use super::triggers::{ManualOutcome, ProfileTriggers, DYNAMIC_DISABLED};
use super::{Profile, Profiles};
use crate::store::Store;

/// The admin routes.
pub fn router(triggers: ProfileTriggers) -> Router {
    Router::new()
        .route("/profiles/{ticker}/{mic}/static", post(request_static))
        .route("/profiles/{ticker}/{mic}/dynamic", post(request_dynamic))
        .with_state(triggers)
}

#[derive(Clone)]
struct ReadState {
    profiles: Profiles,
    store: Store,
}

/// The read routes: a profile, and a run's status.
pub fn read_router(profiles: Profiles, store: Store) -> Router {
    Router::new()
        .route("/profiles/{ticker}/{mic}", get(show_profile))
        .route("/profile-runs/{id}", get(show_run))
        .with_state(ReadState { profiles, store })
}

#[derive(Deserialize)]
struct ProfileParams {
    as_of: Option<String>,
}

fn parse_as_of(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .and_then(|day| day.and_hms_opt(0, 0, 0))
                .map(|day| day.and_utc())
        })
}

async fn show_profile(
    State(state): State<ReadState>,
    Path((ticker, mic)): Path<(String, String)>,
    Query(params): Query<ProfileParams>,
) -> Response {
    let (ticker, mic) = (ticker.trim().to_uppercase(), mic.trim().to_uppercase());
    let as_of = match params.as_of.as_deref().map(parse_as_of) {
        Some(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "as_of must be RFC 3339 or YYYY-MM-DD" })),
            )
                .into_response()
        }
        Some(parsed) => parsed,
        None => None,
    };
    let read = async {
        let profile = state
            .profiles
            .profile(&ticker, &mic, as_of)
            .await
            .map_err(|error| error.to_string())?;
        let last_static = state
            .store
            .last_profile_success(&ticker, &mic, "static", as_of)
            .await
            .map_err(|error| error.to_string())?;
        let last_dynamic = state
            .store
            .last_profile_success(&ticker, &mic, "dynamic", as_of)
            .await
            .map_err(|error| error.to_string())?;
        Ok::<_, String>(profile_json(&profile, last_static, last_dynamic))
    };
    match read.await {
        Ok(profile) => (StatusCode::OK, Json(profile)).into_response(),
        Err(error) => {
            warn!(%ticker, %mic, %error, "cannot read a profile");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "database error" })),
            )
                .into_response()
        }
    }
}

/// The profile as the CLI and the MCP tool show it: each section an array of
/// facts (`key`, `value`, `source` with `name` and `url`, `as_of`,
/// `as_of_precision`, `observed_at`, `superseded_at`), the derived sections as
/// arrays of rows beside them, and when the last static and dynamic runs
/// finished (not after `as_of` for a point-in-time read).
pub fn profile_json(
    profile: &Profile,
    last_static: Option<DateTime<Utc>>,
    last_dynamic: Option<DateTime<Utc>>,
) -> serde_json::Value {
    let mut sections = serde_json::Map::new();
    for (section, facts) in &profile.sections {
        let rows: Vec<serde_json::Value> = facts
            .values()
            .map(|fact| {
                json!({
                    "key": fact.key,
                    "value": fact.value,
                    "source": {"name": fact.source_name, "url": fact.source_url},
                    "as_of": fact.as_of,
                    "as_of_precision": fact.as_of_precision,
                    "observed_at": fact.observed_at,
                    "superseded_at": fact.superseded_at,
                })
            })
            .collect();
        sections.insert(section.clone(), serde_json::Value::Array(rows));
    }
    sections.insert(
        "upcoming_events".to_owned(),
        serde_json::to_value(&profile.derived.upcoming_events).unwrap_or_default(),
    );
    sections.insert(
        "insider_transactions".to_owned(),
        serde_json::to_value(&profile.derived.insider_transactions).unwrap_or_default(),
    );
    json!({
        "ticker": profile.ticker,
        "exchange_mic": profile.exchange_mic,
        "as_of": profile.as_of,
        "last_static": last_static,
        "last_dynamic": last_dynamic,
        "sections": sections,
    })
}

async fn show_run(State(state): State<ReadState>, Path(id): Path<i64>) -> Response {
    match state.store.profile_run(id).await {
        Ok(Some(run)) => (
            StatusCode::OK,
            Json(json!({
                "run_id": run.id,
                "ticker": run.ticker,
                "exchange_mic": run.exchange_mic,
                "kind": run.kind,
                "section": run.section,
                "trigger": run.trigger,
                "status": run.status,
                "detail": run.detail,
                "facts_stored": run.facts_stored,
                "facts_unchanged": run.facts_unchanged,
                "queued_at": run.queued_at,
                "started_at": run.started_at,
                "finished_at": run.finished_at,
            })),
        )
            .into_response(),
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "no such profile run" })),
        )
            .into_response(),
        Err(error) => {
            warn!(id, %error, "cannot read a profile run");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "database error" })),
            )
                .into_response()
        }
    }
}

async fn request_static(
    State(triggers): State<ProfileTriggers>,
    Path((ticker, mic)): Path<(String, String)>,
) -> Response {
    let (ticker, mic) = (ticker.trim().to_uppercase(), mic.trim().to_uppercase());
    let outcome = triggers.request_static(&ticker, &mic).await;
    manual_response(&ticker, &mic, outcome, triggers.paused_until().await)
}

async fn request_dynamic(
    State(triggers): State<ProfileTriggers>,
    Path((ticker, mic)): Path<(String, String)>,
) -> Response {
    let (ticker, mic) = (ticker.trim().to_uppercase(), mic.trim().to_uppercase());
    let outcome = triggers.request_dynamic(&ticker, &mic).await;
    manual_response(&ticker, &mic, outcome, triggers.paused_until().await)
}

fn with_pause(
    mut answer: serde_json::Value,
    paused_until: Option<DateTime<Utc>>,
) -> serde_json::Value {
    if let Some(until) = paused_until {
        answer["paused_until"] = json!(until);
    }
    answer
}

fn manual_response(
    ticker: &str,
    mic: &str,
    outcome: Result<ManualOutcome, sqlx::Error>,
    paused_until: Option<DateTime<Utc>>,
) -> Response {
    match outcome {
        Ok(ManualOutcome::Queued(run_id)) => (
            StatusCode::ACCEPTED,
            Json(with_pause(
                json!({ "status": "queued", "run_id": run_id }),
                paused_until,
            )),
        )
            .into_response(),
        Ok(ManualOutcome::AlreadyActive(run_id)) => (
            StatusCode::OK,
            Json(with_pause(
                json!({ "status": "already_active", "run_id": run_id }),
                paused_until,
            )),
        )
            .into_response(),
        Ok(ManualOutcome::NotRegistered) => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("{ticker}:{mic} is not a registered company") })),
        )
            .into_response(),
        Ok(ManualOutcome::Disabled) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": DYNAMIC_DISABLED })),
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
