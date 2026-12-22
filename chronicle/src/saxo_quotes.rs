//! saxo-stream's internal quote endpoint (NEX-249): `GET /quote?ticker=&mic=`.
//!
//! The one way the system reads live prices. It runs in saxo-stream because
//! that process alone holds the rotating Saxo token; the handler only reads the
//! current access token and never refreshes it.
//!
//! A quote never waits for anything but Saxo: Uics come from an in-memory map
//! that saxo-stream fills once it has a token and on every company reload.
//! Without a valid token every request answers 503 with `retry_after_ms`, so a
//! registered company is never reported missing just because the map is not
//! filled yet. With a token, a pair that is not in the map answers 404 at once
//! and is handed to a background resolver through a bounded queue. A rate limit
//! also answers 503 with `retry_after_ms`; nothing is retried here.

use alpha::saxo::bars::MAX_RANGE;
use alpha::saxo::{
    BarsClient, BarsError, MinuteBar, Ohlc, PriceKind, QuoteClient, QuoteError, SaxoQuote,
    SharedToken,
};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use metrics::{counter, describe_counter, describe_histogram, histogram};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// `retry_after_ms` answered while saxo-stream has no valid access token.
pub const NO_TOKEN_RETRY_AFTER: Duration = Duration::from_millis(1000);

/// Buckets (seconds) of `saxo_quote_seconds` and `saxo_quote_upstream_seconds`.
pub const QUOTE_BUCKETS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.2, 0.3, 0.5, 1.0, 2.5,
];

/// Every `outcome` label value of `saxo_quote_requests_total`.
pub const OUTCOMES: [&str; 6] = [
    "ok",
    "not_found",
    "no_token",
    "rate_limited",
    "saxo_error",
    "bad_request",
];

/// A listing's Saxo identity, as the quote path needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteInstrument {
    /// Saxo's instrument id.
    pub uic: u64,
}

/// Key of the Uic map: upper-cased ticker and MIC.
pub fn key(ticker: &str, mic: &str) -> (String, String) {
    (ticker.trim().to_uppercase(), mic.trim().to_uppercase())
}

/// Uics of the registered companies, keyed by [`key`]. Written by the
/// resolver task, read by every quote.
pub type UicMap = Arc<RwLock<HashMap<(String, String), QuoteInstrument>>>;

/// The access token once saxo-stream has one. Empty until then; the quote
/// server is up before the token so callers get a 503, not a refused
/// connection.
pub type TokenSlot = Arc<OnceLock<SharedToken>>;

/// Everything a quote request needs.
pub struct QuoteState {
    /// The info-price client, with its own connection pool.
    pub client: QuoteClient,
    /// The 1-minute chart client behind `GET /bars`.
    pub bars: BarsClient,
    /// saxo-stream's token.
    pub token: TokenSlot,
    /// Resolved Uics.
    pub uics: UicMap,
    /// Pairs that were asked for but are not in [`Self::uics`], for the
    /// background resolver. Full or closed: the pair is dropped.
    pub unknown: mpsc::Sender<(String, String)>,
}

/// The query string of `GET /quote`.
#[derive(Debug, Deserialize)]
pub struct QuoteParams {
    ticker: Option<String>,
    mic: Option<String>,
}

/// The 200 body. Prices and sizes are decimal strings; anything Saxo omitted
/// is `null`.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct QuoteBody {
    /// Requested ticker, upper-cased.
    pub ticker: String,
    /// Requested MIC, upper-cased.
    pub mic: String,
    /// Saxo's instrument id the quote was read for.
    pub uic: u64,
    /// Best bid, the price a sale receives.
    pub bid: Option<String>,
    /// Best ask, the price a purchase pays.
    pub ask: Option<String>,
    /// Size at the best bid.
    pub bid_size: Option<String>,
    /// Size at the best ask.
    pub ask_size: Option<String>,
    /// Saxo's `Quote.PriceTypeBid`, unchanged.
    pub bid_type: Option<String>,
    /// Saxo's `Quote.PriceTypeAsk`, unchanged.
    pub ask_type: Option<String>,
    /// Saxo's `Quote.MarketState`, unchanged.
    pub market_state: Option<String>,
    /// Saxo's `Quote.DelayedByMinutes`.
    pub delayed_minutes: Option<i64>,
    /// Saxo's `DisplayAndFormat.Currency`.
    pub currency: Option<String>,
    /// Saxo's `LastUpdated`, as Saxo formatted it.
    pub saxo_last_updated: Option<String>,
    /// When saxo-stream had Saxo's answer (UTC, milliseconds).
    pub fetched_at: String,
    /// Saxo's round trip in milliseconds.
    pub saxo_ms: u64,
}

impl QuoteBody {
    fn new(ticker: String, mic: String, uic: u64, q: SaxoQuote, saxo_ms: u64) -> Self {
        let s = |d: Option<rust_decimal::Decimal>| d.map(|d| d.to_string());
        QuoteBody {
            ticker,
            mic,
            uic,
            bid: s(q.bid),
            ask: s(q.ask),
            bid_size: s(q.bid_size),
            ask_size: s(q.ask_size),
            bid_type: q.bid_type,
            ask_type: q.ask_type,
            market_state: q.market_state,
            delayed_minutes: q.delayed_minutes,
            currency: q.currency,
            saxo_last_updated: q.last_updated,
            fetched_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            saxo_ms,
        }
    }
}

/// The router serving `GET /quote` and `GET /bars`.
pub fn router(state: Arc<QuoteState>) -> Router {
    Router::new()
        .route("/quote", get(quote))
        .route("/bars", get(bars))
        .with_state(state)
}

/// Every `outcome` label value of `saxo_bars_requests_total`.
pub const BARS_OUTCOMES: [&str; 9] = [
    "ok",
    "not_found",
    "no_token",
    "rate_limited",
    "saxo_error",
    "bad_request",
    "before_available_history",
    "unreadable",
    "timeout",
];

/// The `status` values of `saxo_bars_failures_total` registered at zero; an
/// HTTP status other than 429 adds its own code (`404`, `502`, ...).
pub const BARS_FAILURE_STATUSES: [&str; 4] = ["429", "no_response", "unreadable", "timeout"];

/// Counts one failed Saxo call behind `GET /bars`.
fn count_bars_failure(status: &str) {
    counter!("saxo_bars_failures_total", "status" => status.to_owned()).increment(1);
}

/// The `status` label of a failed HTTP exchange: the code, or `no_response`.
fn status_label(status: Option<reqwest::StatusCode>) -> String {
    status.map_or_else(|| "no_response".to_owned(), |s| s.as_u16().to_string())
}

/// Deadline of the whole Saxo work of one bars request (decimals plus every
/// chart page); a request over it answers 503.
pub const BARS_DEADLINE: Duration = Duration::from_secs(5);

/// Buckets (seconds) of `saxo_bars_request_seconds`.
pub const BARS_BUCKETS: &[f64] = &[0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0];

/// The query string of `GET /bars`.
#[derive(Debug, Deserialize)]
pub struct BarsParams {
    ticker: Option<String>,
    mic: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

/// One bar of the `GET /bars` body. Trade bars carry `open`..`close`, bid/ask
/// bars the `bid_*` and `ask_*` fields; prices are decimal strings.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct BarBody {
    /// Start of the minute, UTC.
    pub time: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub high: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub low: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_open: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_high: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_low: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bid_close: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_open: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_high: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_low: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_close: Option<String>,
    /// Traded volume of the minute.
    pub volume: u64,
}

impl BarBody {
    fn new(b: MinuteBar) -> Self {
        let side = |o: Option<Ohlc>| match o {
            Some(o) => (
                Some(o.open.to_string()),
                Some(o.high.to_string()),
                Some(o.low.to_string()),
                Some(o.close.to_string()),
            ),
            None => (None, None, None, None),
        };
        let (open, high, low, close) = side(b.trade);
        let (bid_open, bid_high, bid_low, bid_close) = side(b.bid);
        let (ask_open, ask_high, ask_low, ask_close) = side(b.ask);
        BarBody {
            time: b.time.to_rfc3339_opts(SecondsFormat::Secs, true),
            open,
            high,
            low,
            close,
            bid_open,
            bid_high,
            bid_low,
            bid_close,
            ask_open,
            ask_high,
            ask_low,
            ask_close,
            volume: b.volume,
        }
    }
}

/// Registers the bars metrics at zero, with their descriptions.
pub fn describe_bars() {
    for outcome in BARS_OUTCOMES {
        counter!("saxo_bars_requests_total", "outcome" => outcome).absolute(0);
    }
    for status in BARS_FAILURE_STATUSES {
        counter!("saxo_bars_failures_total", "status" => status).absolute(0);
    }
    describe_counter!(
        "saxo_bars_failures_total",
        "Failed Saxo calls behind GET /bars (chart pages and the decimals' info price), \
         by HTTP status, or no_response, unreadable, timeout."
    );
    describe_counter!(
        "saxo_bars_requests_total",
        "Requests to the internal 1-minute bars endpoint, by outcome."
    );
    describe_histogram!(
        "saxo_bars_request_seconds",
        "Total time of a bars request inside saxo-stream, Saxo included."
    );
}

async fn bars(State(state): State<Arc<QuoteState>>, Query(params): Query<BarsParams>) -> Response {
    let started = Instant::now();
    let (outcome, response) = answer_bars(&state, params).await;
    counter!("saxo_bars_requests_total", "outcome" => outcome).increment(1);
    histogram!("saxo_bars_request_seconds").record(started.elapsed().as_secs_f64());
    response
}

fn bad_bars_request(message: &str) -> (&'static str, Response) {
    (
        "bad_request",
        error(
            StatusCode::BAD_REQUEST,
            serde_json::json!({"error": message}),
        ),
    )
}

fn parse_instant(value: Option<&String>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?.trim())
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

async fn answer_bars(state: &QuoteState, params: BarsParams) -> (&'static str, Response) {
    match tokio::time::timeout(BARS_DEADLINE, answer_bars_inner(state, params)).await {
        Ok(r) => r,
        Err(_) => {
            warn!("bars request exceeded its deadline");
            count_bars_failure("timeout");
            (
                "timeout",
                bars_retry(
                    "timeout",
                    NO_TOKEN_RETRY_AFTER,
                    &format!(
                        "Saxo chart API did not answer within {} s",
                        BARS_DEADLINE.as_secs()
                    ),
                ),
            )
        }
    }
}

async fn answer_bars_inner(state: &QuoteState, params: BarsParams) -> (&'static str, Response) {
    let (ticker, mic) = match (&params.ticker, &params.mic) {
        (Some(t), Some(m)) if !t.trim().is_empty() && !m.trim().is_empty() => key(t, m),
        _ => return bad_bars_request("ticker and mic are required"),
    };
    let (Some(from), Some(to)) = (
        parse_instant(params.from.as_ref()),
        parse_instant(params.to.as_ref()),
    ) else {
        return bad_bars_request("from and to are required RFC 3339 instants");
    };
    if from > to {
        return bad_bars_request("from is after to");
    }
    if to - from > MAX_RANGE {
        return bad_bars_request("the range is over 7 days");
    }

    let Some(token) = access_token(&state.token) else {
        return ("no_token", retry("no_token", NO_TOKEN_RETRY_AFTER));
    };
    let instrument = state
        .uics
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(ticker.clone(), mic.clone()))
        .cloned();
    let Some(instrument) = instrument else {
        if state
            .unknown
            .try_send((ticker.clone(), mic.clone()))
            .is_err()
        {
            debug!(ticker, mic, "background resolve queue full, pair dropped");
        }
        return (
            "not_found",
            error(
                StatusCode::NOT_FOUND,
                serde_json::json!({
                    "error": "not a registered company with a resolved Saxo Uic",
                    "ticker": ticker,
                    "mic": mic,
                }),
            ),
        );
    };

    let decimals = match state.client.fetch(instrument.uic, &token).await {
        Ok(f) => f.quote.decimals,
        Err(QuoteError::RateLimited { retry_after }) => {
            count_bars_failure("429");
            return (
                "rate_limited",
                bars_retry(
                    "rate_limited",
                    retry_after,
                    "Saxo info price API 429 Too Many Requests",
                ),
            );
        }
        Err(e) => {
            let status = match &e {
                QuoteError::Status { status, .. } => Some(*status),
                _ => None,
            };
            return bars_saxo_error(&ticker, &mic, "info price", status, e.is_transient(), &e);
        }
    };
    match state
        .bars
        .fetch_range(instrument.uic, from, to, &token, decimals)
        .await
    {
        Ok(r) => {
            if r.exhausted && r.earliest_available.is_none_or(|e| e > from) {
                return before_history(r.earliest_available);
            }
            let kind = match r.kind {
                PriceKind::Trade => "trade",
                PriceKind::BidAsk => "bid_ask",
            };
            let earliest = r
                .earliest_available
                .map(|e| e.to_rfc3339_opts(SecondsFormat::Secs, true));
            (
                "ok",
                Json(serde_json::json!({
                    "ticker": ticker,
                    "mic": mic,
                    "price_kind": kind,
                    "bars": r.bars.into_iter().map(BarBody::new).collect::<Vec<_>>(),
                    "earliest_available": earliest,
                }))
                .into_response(),
            )
        }
        Err(BarsError::RateLimited { retry_after }) => {
            warn!(
                ticker,
                mic,
                ?retry_after,
                "Saxo rate limited a bars request"
            );
            count_bars_failure("429");
            (
                "rate_limited",
                bars_retry(
                    "rate_limited",
                    retry_after,
                    "Saxo chart API 429 Too Many Requests",
                ),
            )
        }
        Err(e @ (BarsError::Decode(_) | BarsError::Incomplete(_))) => {
            warn!(ticker, mic, error = %e, "unreadable Saxo chart response");
            count_bars_failure("unreadable");
            (
                "unreadable",
                error(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({
                        "error": "unreadable",
                        "body": e.to_string(),
                        "cause": format!("unreadable Saxo chart API answer: {e}"),
                    }),
                ),
            )
        }
        Err(e) if outside_minute_history(&e) => {
            info!(ticker, mic, %from, "the range is older than Saxo's minute bars");
            before_history(None)
        }
        Err(e) => {
            let status = match &e {
                BarsError::Status { status, .. } => Some(*status),
                _ => None,
            };
            bars_saxo_error(&ticker, &mic, "chart", status, e.is_transient(), &e)
        }
    }
}

/// The 422 for a range before the instrument's history, with the earliest
/// bar Saxo has when it is known. Not a failure: it is a fact about the range.
fn before_history(earliest: Option<DateTime<Utc>>) -> (&'static str, Response) {
    (
        "before_available_history",
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({
                "reason": "before_available_history",
                "earliest_available": earliest
                    .map(|e| e.to_rfc3339_opts(SecondsFormat::Secs, true)),
            }),
        ),
    )
}

/// Saxo's error body: `{"ErrorCode": "...", "Message": "..."}`.
#[derive(Deserialize)]
struct SaxoErrorBody {
    #[serde(rename = "ErrorCode")]
    error_code: String,
    #[serde(rename = "Message")]
    message: String,
}

/// Whether Saxo refused the range because its minute bars do not reach that
/// far back: a 400 whose JSON body has `ErrorCode` `RequestNotAllowed` and a
/// `Message` saying minute data is "only available for the last" N months
/// (NEX-368). Any other 400, or a body that is not that JSON, is not. A
/// range that straddles the edge answers 422 too: pages are read backwards
/// from `to`, and the refusal of an older page drops the newer bars already
/// read, so an order at the edge is cached as `no_history` a few days early.
fn outside_minute_history(e: &BarsError) -> bool {
    let BarsError::Status { status, body } = e else {
        return false;
    };
    *status == reqwest::StatusCode::BAD_REQUEST
        && serde_json::from_str::<SaxoErrorBody>(body).is_ok_and(|b| {
            b.error_code == "RequestNotAllowed"
                && b.message
                    .to_lowercase()
                    .contains("only available for the last")
        })
}

/// A 503 with `retry_after_ms`, like [`retry`], that also names the cause.
fn bars_retry(error_kind: &str, wait: Duration, cause: &str) -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        serde_json::json!({
            "error": error_kind,
            "retry_after_ms": u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            "cause": cause,
        }),
    )
}

/// The 502 of a failed Saxo call: `api` is `chart` or `info price`, `status`
/// Saxo's HTTP status when it answered. The body names the cause
/// (`Saxo chart API 404 Not Found`) for the test run's report.
fn bars_saxo_error(
    ticker: &str,
    mic: &str,
    api: &str,
    status: Option<reqwest::StatusCode>,
    transient: bool,
    e: &dyn std::error::Error,
) -> (&'static str, Response) {
    let body = alpha::saxo::error_chain(e);
    warn!(ticker, mic, transient, saxo_status = ?status.map(|s| s.as_u16()), error = %body,
          "Saxo bars request failed");
    count_bars_failure(&status_label(status));
    let cause = match status {
        Some(s) => format!("Saxo {api} API {s}"),
        None => format!("Saxo {api} API gave no answer"),
    };
    (
        "saxo_error",
        error(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({
                "error": "saxo_error",
                "body": body,
                "transient": transient,
                "saxo_status": status.map(|s| s.as_u16()),
                "cause": cause,
            }),
        ),
    )
}

/// Registers the quote metrics at zero, with their descriptions.
pub fn describe() {
    for outcome in OUTCOMES {
        counter!("saxo_quote_requests_total", "outcome" => outcome).absolute(0);
    }
    describe_counter!(
        "saxo_quote_requests_total",
        "Requests to the internal quote endpoint, by outcome."
    );
    describe_histogram!(
        "saxo_quote_seconds",
        "Total time of a quote request inside saxo-stream, Saxo included."
    );
    describe_histogram!(
        "saxo_quote_upstream_seconds",
        "Time Saxo's info-price API took to answer a quote request."
    );
}

fn error(status: StatusCode, body: serde_json::Value) -> Response {
    (status, Json(body)).into_response()
}

fn retry(error_kind: &str, wait: Duration) -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        serde_json::json!({
            "error": error_kind,
            "retry_after_ms": u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        }),
    )
}

async fn quote(
    State(state): State<Arc<QuoteState>>,
    Query(params): Query<QuoteParams>,
) -> Response {
    let started = Instant::now();
    let (outcome, response) = answer(&state, params).await;
    counter!("saxo_quote_requests_total", "outcome" => outcome).increment(1);
    histogram!("saxo_quote_seconds").record(started.elapsed().as_secs_f64());
    response
}

/// The current access token, if a valid one exists. The lock is held only to
/// clone the string.
fn access_token(slot: &TokenSlot) -> Option<String> {
    let token = slot.get()?.lock().unwrap_or_else(|e| e.into_inner());
    (token.expires_at > Utc::now() && !token.access_token.is_empty())
        .then(|| token.access_token.clone())
}

async fn answer(state: &QuoteState, params: QuoteParams) -> (&'static str, Response) {
    let (ticker, mic) = match (params.ticker, params.mic) {
        (Some(t), Some(m)) if !t.trim().is_empty() && !m.trim().is_empty() => key(&t, &m),
        _ => {
            return (
                "bad_request",
                error(
                    StatusCode::BAD_REQUEST,
                    serde_json::json!({"error": "ticker and mic are required"}),
                ),
            )
        }
    };

    let Some(token) = access_token(&state.token) else {
        return ("no_token", retry("no_token", NO_TOKEN_RETRY_AFTER));
    };

    let instrument = state
        .uics
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(ticker.clone(), mic.clone()))
        .cloned();
    let Some(instrument) = instrument else {
        if state
            .unknown
            .try_send((ticker.clone(), mic.clone()))
            .is_err()
        {
            debug!(ticker, mic, "background resolve queue full, pair dropped");
        }
        return (
            "not_found",
            error(
                StatusCode::NOT_FOUND,
                serde_json::json!({
                    "error": "not a registered company with a resolved Saxo Uic",
                    "ticker": ticker,
                    "mic": mic,
                }),
            ),
        );
    };

    let upstream = Instant::now();
    let fetched = state.client.fetch(instrument.uic, &token).await;
    histogram!("saxo_quote_upstream_seconds").record(upstream.elapsed().as_secs_f64());
    match fetched {
        Ok(f) => {
            let saxo_ms = u64::try_from(f.upstream.as_millis()).unwrap_or(u64::MAX);
            (
                "ok",
                Json(QuoteBody::new(
                    ticker,
                    mic,
                    instrument.uic,
                    f.quote,
                    saxo_ms,
                ))
                .into_response(),
            )
        }
        Err(QuoteError::RateLimited { retry_after }) => {
            warn!(ticker, mic, ?retry_after, "Saxo rate limited a quote");
            ("rate_limited", retry("rate_limited", retry_after))
        }
        Err(e) => {
            let transient = e.is_transient();
            let (saxo_status, body) = match &e {
                QuoteError::Status { status, body } => (Some(status.as_u16()), body.clone()),
                other => (None, alpha::saxo::error_chain(other)),
            };
            warn!(ticker, mic, saxo_status, transient, error = %body, "Saxo quote failed");
            (
                "saxo_error",
                error(
                    StatusCode::BAD_GATEWAY,
                    serde_json::json!({
                        "error": "saxo_error",
                        "saxo_status": saxo_status,
                        "body": body,
                        "transient": transient,
                    }),
                ),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alpha::saxo::SaxoToken;
    use std::sync::Mutex;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TRADABLE: &str = r#"{"AssetType":"Stock","Uic":4711,
        "LastUpdated":"2026-11-10T09:00:01.123Z",
        "DisplayAndFormat":{"Currency":"SEK","Decimals":2},
        "InstrumentPriceDetails":{"IsMarketOpen":true},
        "Quote":{"Bid":67.3,"Ask":67.4,"BidSize":1200,"AskSize":800,
                 "PriceTypeBid":"Tradable","PriceTypeAsk":"Tradable",
                 "MarketState":"Open","DelayedByMinutes":0}}"#;

    const NO_ACCESS: &str = r#"{"AssetType":"Stock","Uic":4711,
        "LastUpdated":"0001-01-01T00:00:00Z",
        "DisplayAndFormat":{"Currency":"SEK","Decimals":2},
        "Quote":{"PriceTypeBid":"NoAccess","PriceTypeAsk":"NoAccess",
                 "MarketState":"Open","DelayedByMinutes":15}}"#;

    struct Harness {
        base: String,
        http: reqwest::Client,
        unknown: mpsc::Receiver<(String, String)>,
        token: TokenSlot,
    }

    fn valid_token() -> SharedToken {
        Arc::new(Mutex::new(SaxoToken {
            access_token: "stream-token".into(),
            expires_at: Utc::now() + chrono::Duration::hours(1),
        }))
    }

    async fn start(saxo: &MockServer, token: Option<SharedToken>) -> Harness {
        let uics: UicMap = Arc::default();
        uics.write()
            .unwrap()
            .insert(key("ABC", "XSTO"), QuoteInstrument { uic: 4711 });
        start_with(saxo, token, uics).await
    }

    async fn start_with(saxo: &MockServer, token: Option<SharedToken>, uics: UicMap) -> Harness {
        let slot: TokenSlot = Arc::new(OnceLock::new());
        if let Some(t) = token {
            let _ = slot.set(t);
        }
        let (tx, rx) = mpsc::channel(16);
        let state = Arc::new(QuoteState {
            client: QuoteClient::new(reqwest::Client::new(), saxo.uri()),
            bars: BarsClient::new(reqwest::Client::new(), saxo.uri()),
            token: slot.clone(),
            uics,
            unknown: tx,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(state)).await });
        Harness {
            base: format!("http://{addr}"),
            http: reqwest::Client::new(),
            unknown: rx,
            token: slot,
        }
    }

    impl Harness {
        async fn get(&self, query: &str) -> (u16, serde_json::Value) {
            let resp = self
                .http
                .get(format!("{}/quote{query}", self.base))
                .send()
                .await
                .unwrap();
            let status = resp.status().as_u16();
            (status, resp.json().await.unwrap_or(serde_json::Value::Null))
        }
    }

    impl Harness {
        async fn bars(&self, query: &str) -> (u16, serde_json::Value) {
            let resp = self
                .http
                .get(format!("{}/bars{query}", self.base))
                .send()
                .await
                .unwrap();
            let status = resp.status().as_u16();
            (status, resp.json().await.unwrap_or(serde_json::Value::Null))
        }
    }

    const RANGE: &str = "?ticker=abc&mic=XSTO&from=2026-11-10T09:00:00Z&to=2026-11-10T09:10:00Z";

    async fn saxo_with_chart(chart: ResponseTemplate) -> MockServer {
        let server = saxo_answering(200, TRADABLE).await;
        Mock::given(method("GET"))
            .and(path("/chart/v3/charts"))
            .and(query_param("Horizon", "1"))
            .respond_with(chart)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn trade_bars_are_padded_to_the_instrument_decimals() {
        let saxo = saxo_with_chart(ResponseTemplate::new(200).set_body_string(
            r#"{"Data":[
              {"Time":"2026-11-10T09:01:00Z","Open":67.3,"High":67.4,"Low":67.25,"Close":67.3,"Volume":5},
              {"Time":"2026-11-10T09:00:00Z","Open":67,"High":67.1,"Low":67,"Close":67.1,"Volume":7},
              {"Time":"2026-11-10T08:59:00Z","Open":1,"High":1,"Low":1,"Close":1,"Volume":1}]}"#,
        ))
        .await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.bars(RANGE).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["price_kind"], "trade");
        let bars = body["bars"].as_array().unwrap();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0]["time"], "2026-11-10T09:00:00Z");
        assert_eq!(bars[0]["open"], "67.00");
        assert_eq!(bars[1]["high"], "67.40");
        assert_eq!(bars[1]["low"], "67.25");
        assert_eq!(bars[1]["volume"], 5);
        assert!(bars[0].get("bid_open").is_none());
        assert_eq!(body["earliest_available"], "2026-11-10T08:59:00Z");
    }

    #[tokio::test]
    async fn bid_ask_bars_carry_both_sides() {
        let saxo = saxo_with_chart(ResponseTemplate::new(200).set_body_string(
            r#"{"Data":[{"Time":"2026-11-10T09:00:00Z",
              "OpenBid":67.3,"HighBid":67.3,"LowBid":67.2,"CloseBid":67.3,
              "OpenAsk":67.4,"HighAsk":67.5,"LowAsk":67.4,"CloseAsk":67.45}]}"#,
        ))
        .await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.bars(RANGE).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["price_kind"], "bid_ask");
        let bar = &body["bars"][0];
        assert_eq!(bar["bid_low"], "67.20");
        assert_eq!(bar["ask_high"], "67.50");
        assert!(bar.get("open").is_none());
    }

    #[tokio::test]
    async fn history_that_ends_after_from_is_422_with_the_earliest_time() {
        let saxo = saxo_with_chart(ResponseTemplate::new(200).set_body_string(
            r#"{"Data":[{"Time":"2026-11-10T09:05:00Z","Open":1,"High":1,"Low":1,"Close":1,"Volume":1}]}"#,
        ))
        .await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.bars(RANGE).await;
        assert_eq!(status, 422);
        assert_eq!(body["reason"], "before_available_history");
        assert_eq!(body["earliest_available"], "2026-11-10T09:05:00Z");
    }

    const MINUTE_WINDOW_REFUSAL: &str = r#"{"ErrorCode":"RequestNotAllowed","Message":"Requested time range is not supported. Minute based data is only available for the last 36 months."}"#;

    /// Runs one bars request through the handler on this thread, under a
    /// local recorder: the outcome label, the HTTP status, and the rendered
    /// failure counter.
    async fn bars_outcome(chart: ResponseTemplate) -> (&'static str, u16, String) {
        let saxo = saxo_with_chart(chart).await;
        let slot: TokenSlot = Arc::new(OnceLock::new());
        let _ = slot.set(valid_token());
        let uics: UicMap = Arc::default();
        uics.write()
            .unwrap()
            .insert(key("ABC", "XSTO"), QuoteInstrument { uic: 4711 });
        let (tx, _rx) = mpsc::channel(16);
        let state = QuoteState {
            client: QuoteClient::new(reqwest::Client::new(), saxo.uri()),
            bars: BarsClient::new(reqwest::Client::new(), saxo.uri()),
            token: slot,
            uics,
            unknown: tx,
        };
        let params = BarsParams {
            ticker: Some("abc".into()),
            mic: Some("XSTO".into()),
            from: Some("2026-11-10T09:00:00Z".into()),
            to: Some("2026-11-10T09:10:00Z".into()),
        };
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let (outcome, response) = {
            let _guard = metrics::set_default_local_recorder(&recorder);
            describe_bars();
            answer_bars_inner(&state, params).await
        };
        (outcome, response.status().as_u16(), handle.render())
    }

    fn failures(rendered: &str) -> u64 {
        rendered
            .lines()
            .filter(|l| l.starts_with("saxo_bars_failures_total{"))
            .filter_map(|l| l.rsplit(' ').next()?.parse::<u64>().ok())
            .sum()
    }

    /// Saxo's answer for a range older than its minute bars (recorded on
    /// live, 22 Dec 2026): a 422 like any range before the history, and no
    /// failure for `SaxoBarsFailing` (NEX-368).
    #[tokio::test]
    async fn a_range_older_than_saxos_minute_window_is_422_not_a_failure() {
        let saxo =
            saxo_with_chart(ResponseTemplate::new(400).set_body_string(MINUTE_WINDOW_REFUSAL))
                .await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.bars(RANGE).await;
        assert_eq!(status, 422, "{body}");
        assert_eq!(body["reason"], "before_available_history");
        assert!(body["earliest_available"].is_null());

        let (outcome, status, rendered) =
            bars_outcome(ResponseTemplate::new(400).set_body_string(MINUTE_WINDOW_REFUSAL)).await;
        assert_eq!((outcome, status), ("before_available_history", 422));
        assert_eq!(failures(&rendered), 0, "{rendered}");
    }

    #[tokio::test]
    async fn any_other_refusal_is_still_a_saxo_error() {
        for body in [
            r#"{"ErrorCode":"RequestNotAllowed","Message":"The instrument is not available for this client."}"#,
            r#"{"ErrorCode":"InvalidRequest","Message":"Minute based data is only available for the last 36 months."}"#,
            "Minute based data is only available for the last 36 months.",
        ] {
            let (outcome, status, rendered) =
                bars_outcome(ResponseTemplate::new(400).set_body_string(body)).await;
            assert_eq!((outcome, status), ("saxo_error", 502), "{body}");
            assert!(
                rendered.contains(r#"saxo_bars_failures_total{status="400"} 1"#),
                "{body}: {rendered}"
            );
        }
    }

    #[tokio::test]
    async fn an_empty_first_page_means_the_range_is_before_the_history() {
        let saxo =
            saxo_with_chart(ResponseTemplate::new(200).set_body_string(r#"{"Data":[]}"#)).await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.bars(RANGE).await;
        assert_eq!(status, 422, "{body}");
        assert_eq!(body["reason"], "before_available_history");
        assert!(body["earliest_available"].is_null());
    }

    #[tokio::test]
    async fn a_slow_saxo_ends_in_503_at_the_deadline() {
        let saxo = saxo_with_chart(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"Data":[]}"#)
                .set_delay(BARS_DEADLINE + Duration::from_secs(1)),
        )
        .await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.bars(RANGE).await;
        assert_eq!(status, 503);
        assert_eq!(body["error"], "timeout");
        assert_eq!(
            body["cause"],
            format!(
                "Saxo chart API did not answer within {} s",
                BARS_DEADLINE.as_secs()
            )
        );
    }

    #[tokio::test]
    async fn bars_errors_follow_the_quote_endpoint() {
        let saxo =
            saxo_with_chart(ResponseTemplate::new(200).set_body_string(r#"{"Data":[]}"#)).await;
        let mut h = start(&saxo, Some(valid_token())).await;
        for q in [
            "",
            "?ticker=ABC&mic=XSTO",
            "?ticker=ABC&mic=XSTO&from=x&to=2026-11-10T09:10:00Z",
            "?ticker=ABC&mic=XSTO&from=2026-11-10T09:10:00Z&to=2026-11-10T09:00:00Z",
            "?ticker=ABC&mic=XSTO&from=2026-11-01T09:00:00Z&to=2026-11-10T09:00:00Z",
        ] {
            assert_eq!(h.bars(q).await.0, 400, "{q}");
        }
        let (status, _) = h
            .bars("?ticker=nope&mic=XSTO&from=2026-11-10T09:00:00Z&to=2026-11-10T09:10:00Z")
            .await;
        assert_eq!(status, 404);
        assert_eq!(h.unknown.try_recv().unwrap().0, "NOPE");

        let no_token = start(&saxo, None).await;
        let (status, body) = no_token.bars(RANGE).await;
        assert_eq!(status, 503);
        assert_eq!(body["retry_after_ms"], 1000);
    }

    #[tokio::test]
    async fn a_chart_rate_limit_is_503_and_a_chart_failure_is_502() {
        let saxo =
            saxo_with_chart(ResponseTemplate::new(429).insert_header("Retry-After", "1")).await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.bars(RANGE).await;
        assert_eq!(status, 503);
        assert_eq!(body["retry_after_ms"], 1000);

        let saxo = saxo_with_chart(ResponseTemplate::new(401).set_body_string("denied")).await;
        let h = start(&saxo, Some(valid_token())).await;
        assert_eq!(h.bars(RANGE).await.0, 502);
    }

    /// NEX-336: the live gateway's IIS 404 for `/chart/v1` is a 502 that names
    /// Saxo's status, so a test run can say why it has no bars.
    #[tokio::test]
    async fn a_saxo_chart_404_names_the_cause() {
        let saxo = saxo_with_chart(ResponseTemplate::new(404).set_body_string(
            "<!DOCTYPE html><html><body>404 - File or directory not found.</body></html>",
        ))
        .await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.bars(RANGE).await;
        assert_eq!(status, 502, "{body}");
        assert_eq!(body["error"], "saxo_error");
        assert_eq!(body["saxo_status"], 404);
        assert_eq!(body["cause"], "Saxo chart API 404 Not Found");
        assert_eq!(body["transient"], false);

        let saxo =
            saxo_with_chart(ResponseTemplate::new(429).insert_header("Retry-After", "1")).await;
        let h = start(&saxo, Some(valid_token())).await;
        let (_, body) = h.bars(RANGE).await;
        assert_eq!(body["cause"], "Saxo chart API 429 Too Many Requests");
    }

    #[test]
    fn failures_are_counted_by_saxo_status() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            describe_bars();
            count_bars_failure(&status_label(Some(reqwest::StatusCode::NOT_FOUND)));
            count_bars_failure(&status_label(Some(reqwest::StatusCode::NOT_FOUND)));
            count_bars_failure(&status_label(None));
        });
        let text = handle.render();
        assert!(
            text.contains(r#"saxo_bars_failures_total{status="404"} 2"#),
            "{text}"
        );
        assert!(
            text.contains(r#"saxo_bars_failures_total{status="no_response"} 1"#),
            "{text}"
        );
        assert!(
            text.contains(r#"saxo_bars_failures_total{status="timeout"} 0"#),
            "{text}"
        );
    }

    #[tokio::test]
    async fn bars_page_through_the_range() {
        let server = saxo_answering(200, TRADABLE).await;
        let page: Vec<String> = (0..1200)
            .map(|i| {
                let t = chrono::DateTime::parse_from_rfc3339("2026-11-10T09:10:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
                    - chrono::Duration::minutes(i);
                format!(
                    r#"{{"Time":"{}","Open":1,"High":1,"Low":1,"Close":1,"Volume":1}}"#,
                    t.format("%Y-%m-%dT%H:%M:%SZ")
                )
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/chart/v3/charts"))
            .and(query_param("Time", "2026-11-10T09:10:00.000000Z"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!(r#"{{"Data":[{}]}}"#, page.join(","))),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/chart/v3/charts"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"Data":[{"Time":"2026-11-09T12:00:00Z","Open":1,"High":1,"Low":1,"Close":1,"Volume":1}]}"#,
            ))
            .mount(&server)
            .await;
        let h = start(&server, Some(valid_token())).await;
        let (status, body) = h
            .bars("?ticker=ABC&mic=XSTO&from=2026-11-09T12:00:00Z&to=2026-11-10T09:10:00Z")
            .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["bars"].as_array().unwrap().len(), 1201);
        let chart_calls = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/chart/v3/charts")
            .count();
        assert_eq!(chart_calls, 2);
    }

    async fn saxo_answering(status: u16, body: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/trade/v1/infoprices"))
            .and(query_param("Uic", "4711"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn a_tradable_quote_returns_exact_decimal_strings() {
        let saxo = saxo_answering(200, TRADABLE).await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.get("?ticker=abc&mic=XSTO").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["ticker"], "ABC");
        assert_eq!(body["mic"], "XSTO");
        assert_eq!(body["uic"], 4711);
        assert_eq!(body["bid"], "67.30");
        assert_eq!(body["ask"], "67.40");
        assert_eq!(body["bid_size"], "1200");
        assert_eq!(body["ask_size"], "800");
        assert_eq!(body["bid_type"], "Tradable");
        assert_eq!(body["ask_type"], "Tradable");
        assert_eq!(body["market_state"], "Open");
        assert_eq!(body["delayed_minutes"], 0);
        assert_eq!(body["currency"], "SEK");
        assert_eq!(body["saxo_last_updated"], "2026-11-10T09:00:01.123Z");
        assert!(body["fetched_at"].as_str().unwrap().ends_with('Z'));
        assert!(body["saxo_ms"].is_u64());
    }

    #[tokio::test]
    async fn no_access_is_passed_through_with_200_and_null_prices() {
        let saxo = saxo_answering(200, NO_ACCESS).await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.get("?ticker=ABC&mic=XSTO").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["bid_type"], "NoAccess");
        assert_eq!(body["ask_type"], "NoAccess");
        assert_eq!(body["delayed_minutes"], 15);
        assert!(body["bid"].is_null());
        assert!(body["ask_size"].is_null());
    }

    #[tokio::test]
    async fn a_rate_limit_answers_503_with_the_wait_and_does_not_wait() {
        let saxo = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
            .expect(1)
            .mount(&saxo)
            .await;
        let h = start(&saxo, Some(valid_token())).await;
        let started = Instant::now();
        let (status, body) = h.get("?ticker=ABC&mic=XSTO").await;
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(status, 503);
        assert_eq!(body["retry_after_ms"], 1000);
    }

    #[tokio::test]
    async fn an_unauthorized_answer_is_a_bad_gateway_with_status_and_body() {
        let saxo = saxo_answering(401, r#"{"ErrorCode":"Unauthorized"}"#).await;
        let h = start(&saxo, Some(valid_token())).await;
        let (status, body) = h.get("?ticker=ABC&mic=XSTO").await;
        assert_eq!(status, 502);
        assert_eq!(body["saxo_status"], 401);
        assert_eq!(body["body"], r#"{"ErrorCode":"Unauthorized"}"#);
        assert_eq!(body["transient"], false);
    }

    #[tokio::test]
    async fn an_unknown_pair_is_404_and_queued_for_a_background_resolve() {
        let saxo = MockServer::start().await;
        let mut h = start(&saxo, Some(valid_token())).await;
        let (status, _) = h.get("?ticker=nope&mic=xcse").await;
        assert_eq!(status, 404);
        assert_eq!(
            h.unknown.try_recv().unwrap(),
            ("NOPE".to_string(), "XCSE".to_string())
        );
        assert!(saxo.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_parameters_are_400() {
        let saxo = MockServer::start().await;
        let h = start(&saxo, Some(valid_token())).await;
        for q in ["", "?ticker=ABC", "?mic=XSTO", "?ticker=&mic=XSTO"] {
            assert_eq!(h.get(q).await.0, 400, "{q}");
        }
    }

    #[tokio::test]
    async fn no_token_yet_or_an_expired_one_is_503() {
        let saxo = saxo_answering(200, TRADABLE).await;
        let h = start(&saxo, None).await;
        let (status, body) = h.get("?ticker=ABC&mic=XSTO").await;
        assert_eq!(status, 503);
        assert_eq!(body["retry_after_ms"], 1000);
        let _ = h.token.set(Arc::new(Mutex::new(SaxoToken {
            access_token: "old".into(),
            expires_at: Utc::now() - chrono::Duration::seconds(1),
        })));
        assert_eq!(h.get("?ticker=ABC&mic=XSTO").await.0, 503);
        assert!(saxo.received_requests().await.unwrap().is_empty());
    }

    /// During bootstrap there is no token and the Uic map is still empty: a
    /// registered company must get 503 with a retry hint, not 404.
    #[tokio::test]
    async fn bootstrap_without_token_and_empty_map_is_503_not_404() {
        let saxo = saxo_answering(200, TRADABLE).await;
        let mut h = start_with(&saxo, None, Arc::default()).await;
        let (status, body) = h.get("?ticker=ABC&mic=XSTO").await;
        assert_eq!(status, 503, "{body}");
        assert_eq!(body["error"], "no_token");
        assert_eq!(body["retry_after_ms"], 1000);
        assert!(h.unknown.try_recv().is_err());
        assert!(saxo.received_requests().await.unwrap().is_empty());
        assert_eq!(h.get("?ticker=ABC").await.0, 400);
    }

    /// Our own overhead: end-to-end time through the real HTTP server against
    /// a Saxo mock that answers at once, p99 over 1000 sequential requests.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn overhead_without_saxo_is_p99_under_5_ms() {
        let saxo = saxo_answering(200, TRADABLE).await;
        let h = start(&saxo, Some(valid_token())).await;
        for _ in 0..20 {
            assert_eq!(h.get("?ticker=ABC&mic=XSTO").await.0, 200);
        }
        let mut times: Vec<Duration> = Vec::with_capacity(1000);
        for _ in 0..1000 {
            let started = Instant::now();
            let resp = h
                .http
                .get(format!("{}/quote?ticker=ABC&mic=XSTO", h.base))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            let _ = resp.bytes().await.unwrap();
            times.push(started.elapsed());
        }
        times.sort();
        let p99 = times[989];
        assert!(p99 < Duration::from_millis(5), "p99 {p99:?}");
    }
}
