//! Historical 1-minute bars from `saxo-stream`'s internal `GET /bars`
//! (NEX-313). Read-only: this module can only build that one path.

use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::Url;
use rust_decimal::Decimal;
use serde::Deserialize;

/// How long one bars request may take before it counts as failed. The
/// endpoint itself gives up after five seconds.
pub const BARS_TIMEOUT: Duration = Duration::from_secs(15);

/// Which prices a response carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceKind {
    /// Trade bars: `high` and `low`.
    Trade,
    /// Bid/ask bars: `ask_high` and `bid_low`.
    BidAsk,
}

impl PriceKind {
    /// The value stored in `test_trades.price_kind`.
    pub fn as_str(self) -> &'static str {
        match self {
            PriceKind::Trade => "trade",
            PriceKind::BidAsk => "bid_ask",
        }
    }
}

/// One minute. `entry` is the price a buy is simulated at, `exit` the price a
/// sell is: the minute's high (ask high) and low (bid low).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bar {
    /// The start of the minute, UTC.
    pub time: DateTime<Utc>,
    /// The high, or the ask high for bid/ask bars.
    pub entry: Option<Decimal>,
    /// The low, or the bid low for bid/ask bars.
    pub exit: Option<Decimal>,
}

/// The minute bars of a range, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bars {
    /// Which prices the bars carry.
    pub kind: PriceKind,
    /// The bars, sorted by time.
    pub bars: Vec<Bar>,
}

/// Why no bars could be had.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BarsError {
    /// Saxo does not keep minute bars that far back for the instrument.
    #[error("the range starts before the available history (earliest {earliest_available:?})")]
    BeforeHistory {
        /// The oldest bar Saxo has, when it said.
        earliest_available: Option<DateTime<Utc>>,
    },
    /// The request failed or the answer was unusable; it may work later.
    #[error("{0}")]
    Unavailable(String),
}

/// Where historical minute bars come from.
#[async_trait]
pub trait BarSource: Send + Sync {
    /// The bars of `ticker` on `mic` from `from` to `to`, both inclusive.
    async fn bars(
        &self,
        ticker: &str,
        mic: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Bars, BarsError>;
}

#[derive(Deserialize)]
struct BodyBar {
    time: String,
    high: Option<String>,
    low: Option<String>,
    ask_high: Option<String>,
    bid_low: Option<String>,
}

#[derive(Deserialize)]
struct Body {
    price_kind: String,
    bars: Vec<BodyBar>,
}

#[derive(Deserialize)]
struct Refusal {
    reason: Option<String>,
    earliest_available: Option<String>,
}

/// The error body of a failed `GET /bars`: saxo-stream names the cause of a
/// Saxo failure (`Saxo chart API 404 Not Found`) in `cause`.
#[derive(Deserialize)]
struct Failure {
    cause: Option<String>,
}

/// Why a non-2xx `GET /bars` gave no bars: saxo-stream's `cause` when the body
/// has one, else the HTTP status.
fn failure_reason(status: reqwest::StatusCode, body: &str) -> String {
    match serde_json::from_str::<Failure>(body) {
        Ok(Failure { cause: Some(cause) }) if !cause.trim().is_empty() => cause,
        _ => format!("saxo-stream HTTP {}", status.as_u16()),
    }
}

fn decimal(text: &Option<String>) -> Result<Option<Decimal>, BarsError> {
    text.as_deref()
        .map(|t| Decimal::from_str(t).map_err(|e| BarsError::Unavailable(format!("{t}: {e}"))))
        .transpose()
}

fn instant(text: &str) -> Result<DateTime<Utc>, BarsError> {
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| BarsError::Unavailable(format!("bar time {text}: {e}")))
}

/// Reads a `GET /bars` body.
fn parse(body: Body) -> Result<Bars, BarsError> {
    let kind = match body.price_kind.as_str() {
        "trade" => PriceKind::Trade,
        "bid_ask" => PriceKind::BidAsk,
        other => {
            return Err(BarsError::Unavailable(format!(
                "unknown price_kind {other}"
            )))
        }
    };
    let mut bars = Vec::with_capacity(body.bars.len());
    for bar in &body.bars {
        let (entry, exit) = match kind {
            PriceKind::Trade => (decimal(&bar.high)?, decimal(&bar.low)?),
            PriceKind::BidAsk => (decimal(&bar.ask_high)?, decimal(&bar.bid_low)?),
        };
        bars.push(Bar {
            time: instant(&bar.time)?,
            entry,
            exit,
        });
    }
    bars.sort_by_key(|bar| bar.time);
    Ok(Bars { kind, bars })
}

/// A [`BarSource`] over HTTP against `SAXO_QUOTES_URL`, the service that also
/// answers `GET /quote`.
#[derive(Debug, Clone)]
pub struct HttpBarSource {
    client: reqwest::Client,
    base: Url,
}

impl HttpBarSource {
    /// A client for the endpoint at `base`, like
    /// `http://saxo-quotes.chronicle.svc.cluster.local:8080`.
    pub fn new(base: &str) -> Result<HttpBarSource, String> {
        let base = Url::parse(base).map_err(|e| format!("SAXO_QUOTES_URL: {e}"))?;
        let client = reqwest::Client::builder()
            .timeout(BARS_TIMEOUT)
            .pool_idle_timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(HttpBarSource { client, base })
    }

    /// The only URL this client ever requests:
    /// `<base>/bars?ticker=&mic=&from=&to=`.
    pub fn bars_url(&self, ticker: &str, mic: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Url {
        let mut url = self.base.clone();
        url.set_path("/bars");
        url.set_query(None);
        url.query_pairs_mut()
            .append_pair("ticker", ticker)
            .append_pair("mic", mic)
            .append_pair("from", &from.to_rfc3339_opts(SecondsFormat::Secs, true))
            .append_pair("to", &to.to_rfc3339_opts(SecondsFormat::Secs, true));
        url
    }
}

#[async_trait]
impl BarSource for HttpBarSource {
    async fn bars(
        &self,
        ticker: &str,
        mic: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Bars, BarsError> {
        let response = self
            .client
            .get(self.bars_url(ticker, mic, from, to))
            .send()
            .await
            .map_err(|e| BarsError::Unavailable(format!("transport: {e}")))?;
        let status = response.status();
        if status.as_u16() == 422 {
            let refusal: Refusal = response
                .json()
                .await
                .map_err(|e| BarsError::Unavailable(format!("HTTP 422: {e}")))?;
            if refusal.reason.as_deref() == Some("before_available_history") {
                let earliest_available = refusal
                    .earliest_available
                    .as_deref()
                    .and_then(|t| instant(t).ok());
                return Err(BarsError::BeforeHistory { earliest_available });
            }
            return Err(BarsError::Unavailable("HTTP 422".to_owned()));
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(BarsError::Unavailable(failure_reason(status, &body)));
        }
        let body: Body = response
            .json()
            .await
            .map_err(|e| BarsError::Unavailable(format!("malformed bars: {e}")))?;
        parse(body)
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("instant")
            .with_timezone(&Utc)
    }

    fn dec(text: &str) -> Decimal {
        Decimal::from_str(text).expect("decimal")
    }

    #[tokio::test]
    async fn trade_bars_give_high_for_entry_and_low_for_exit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bars"))
            .and(query_param("ticker", "AAA"))
            .and(query_param("mic", "XSTO"))
            .and(query_param("from", "2026-11-10T08:00:00Z"))
            .and(query_param("to", "2026-11-10T08:30:00Z"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ticker": "AAA", "mic": "XSTO", "price_kind": "trade",
                "bars": [
                    {"time": "2026-11-10T08:01:00Z", "open": "10", "high": "10.50", "low": "9.90", "close": "10", "volume": 5},
                    {"time": "2026-11-10T08:00:00Z", "open": "10", "high": "10.20", "low": "9.80", "close": "10", "volume": 5}
                ],
                "earliest_available": null
            })))
            .mount(&server)
            .await;
        let source = HttpBarSource::new(&server.uri()).expect("client");
        let bars = source
            .bars(
                "AAA",
                "XSTO",
                at("2026-11-10T08:00:00Z"),
                at("2026-11-10T08:30:00Z"),
            )
            .await
            .expect("bars");
        assert_eq!(bars.kind, PriceKind::Trade);
        assert_eq!(bars.bars[0].time, at("2026-11-10T08:00:00Z"), "sorted");
        assert_eq!(bars.bars[0].entry, Some(dec("10.20")));
        assert_eq!(bars.bars[0].exit, Some(dec("9.80")));
        let requests = server.received_requests().await.expect("recorded");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method.as_str(), "GET");
    }

    #[tokio::test]
    async fn bid_ask_bars_give_ask_high_for_entry_and_bid_low_for_exit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "price_kind": "bid_ask",
                "bars": [{"time": "2026-11-10T08:00:00Z", "bid_high": "10", "bid_low": "9.70",
                          "ask_high": "10.40", "ask_low": "10", "volume": 0}]
            })))
            .mount(&server)
            .await;
        let source = HttpBarSource::new(&server.uri()).expect("client");
        let bars = source
            .bars(
                "AAA",
                "XSTO",
                at("2026-11-10T08:00:00Z"),
                at("2026-11-10T08:05:00Z"),
            )
            .await
            .expect("bars");
        assert_eq!(bars.kind, PriceKind::BidAsk);
        assert_eq!(bars.bars[0].entry, Some(dec("10.40")));
        assert_eq!(bars.bars[0].exit, Some(dec("9.70")));
    }

    #[tokio::test]
    async fn history_that_is_not_there_is_told_apart_from_a_failure() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(422).set_body_json(serde_json::json!({
                "reason": "before_available_history", "earliest_available": "2026-10-01T07:00:00Z"
            })))
            .mount(&server)
            .await;
        let source = HttpBarSource::new(&server.uri()).expect("client");
        let error = source
            .bars(
                "AAA",
                "XSTO",
                at("2026-01-10T08:00:00Z"),
                at("2026-01-10T09:00:00Z"),
            )
            .await
            .expect_err("no history");
        assert_eq!(
            error,
            BarsError::BeforeHistory {
                earliest_available: Some(at("2026-10-01T07:00:00Z"))
            }
        );
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let source = HttpBarSource::new(&server.uri()).expect("client");
        assert!(matches!(
            source
                .bars(
                    "AAA",
                    "XSTO",
                    at("2026-11-10T08:00:00Z"),
                    at("2026-11-10T09:00:00Z")
                )
                .await,
            Err(BarsError::Unavailable(_))
        ));
    }

    /// NEX-336: a Saxo failure behind `/bars` is reported by its cause, not as
    /// a bare HTTP 502.
    #[tokio::test]
    async fn a_saxo_failure_is_named_by_its_cause() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(502).set_body_json(serde_json::json!({
                "error": "saxo_error", "body": "chart API returned 404 Not Found: <!DOCTYPE html>",
                "transient": false, "saxo_status": 404, "cause": "Saxo chart API 404 Not Found"
            })))
            .mount(&server)
            .await;
        let source = HttpBarSource::new(&server.uri()).expect("client");
        let error = source
            .bars(
                "AAA",
                "XSTO",
                at("2026-11-10T08:00:00Z"),
                at("2026-11-10T09:00:00Z"),
            )
            .await
            .expect_err("Saxo failed");
        assert_eq!(
            error,
            BarsError::Unavailable("Saxo chart API 404 Not Found".into())
        );
        assert_eq!(
            failure_reason(reqwest::StatusCode::BAD_GATEWAY, "<html>"),
            "saxo-stream HTTP 502"
        );
    }

    #[test]
    fn the_client_only_builds_the_bars_path() {
        let source = HttpBarSource::new("http://saxo-quotes:8080/anything?x=1").expect("client");
        let url = source.bars_url(
            "A B",
            "XSTO",
            at("2026-11-10T08:00:00Z"),
            at("2026-11-10T09:00:00Z"),
        );
        assert_eq!(
            url.as_str(),
            "http://saxo-quotes:8080/bars?ticker=A+B&mic=XSTO&from=2026-11-10T08%3A00%3A00Z&to=2026-11-10T09%3A00%3A00Z"
        );
    }
}
