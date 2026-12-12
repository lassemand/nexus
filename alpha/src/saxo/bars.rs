//! Historical **1-minute** bars from Saxo's chart API (`GET /chart/v3/charts`,
//! `Horizon=1`), for the analyst's test runs (NEX-313). The version is
//! [`super::chart::DEFAULT_CHART_VERSION`] unless [`BarsClient::with_version`]
//! overrides it (saxo-stream passes `SAXO_CHART_VERSION`, the same value as
//! its daily client): `/chart/v1` answers 404 on the live gateway (NEX-336).
//!
//! The v3 answer is read like v1's: `Data` samples with `Time` and
//! `Open`/`High`/`Low`/`Close`/`Volume` (stocks) or the `…Bid`/`…Ask` fields;
//! other members (`ChartInfo`, `DataVersion`, `Interest`) are ignored. The
//! daily client reads the same v3 shape on the live gateway.
//!
//! Like [`super::quote::QuoteClient`] it holds no authentication: the caller
//! passes saxo-stream's current access token. It builds chart URLs only, never
//! retries and never sleeps; a 429 is returned to the caller with its wait.
//!
//! # Paging
//!
//! Saxo returns at most [`MAX_COUNT`] samples per request. The range is read
//! backwards (`Mode=UpTo`, newest page first) until a page reaches `from` or
//! Saxo returns fewer samples than asked for, which means there is nothing
//! older ([`MinuteBars::exhausted`]).
//!
//! # Prices are decimals
//!
//! Prices are parsed from the raw JSON number text and padded, never rounded,
//! to the instrument's decimals; they never pass through `f64`.
//!
//! # Bid/ask bars
//!
//! When every sample carries `OpenBid`/`HighBid`/`LowBid`/`CloseBid` and the
//! `Ask` counterparts the bars are [`PriceKind::BidAsk`]; otherwise they are
//! [`PriceKind::Trade`] built from `Open`/`High`/`Low`/`Close`.

use super::quote::{pad_to, raw_decimal, retry_after};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::value::RawValue;
use std::time::{Duration, Instant};
use thiserror::Error;

/// `Horizon` for 1-minute samples.
pub const MINUTE_HORIZON: u32 = 1;
/// Saxo's cap on samples per request.
pub const MAX_COUNT: u32 = 1200;
/// The longest range one call may ask for.
pub const MAX_RANGE: ChronoDuration = ChronoDuration::days(7);
/// Upper bound on pages per call; a week of minutes is at most nine pages.
pub const MAX_PAGES: u32 = 12;

const ERROR_BODY_BYTES: usize = 300;

/// Errors from the 1-minute chart read.
#[derive(Debug, Error)]
pub enum BarsError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("chart API returned {status}: {body}")]
    Status {
        status: reqwest::StatusCode,
        body: String,
    },
    #[error("chart API rate limited the request")]
    RateLimited { retry_after: Duration },
    #[error("invalid chart URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("undecodable chart response: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("the range could not be read completely: {0}")]
    Incomplete(&'static str),
}

impl BarsError {
    /// Whether retrying later can help.
    pub fn is_transient(&self) -> bool {
        match self {
            BarsError::Http(e) => super::is_transient_reqwest(e),
            BarsError::Status { status, .. } => super::is_transient_status(*status),
            BarsError::RateLimited { .. } => true,
            BarsError::Url(_) | BarsError::Decode(_) | BarsError::Incomplete(_) => false,
        }
    }
}

/// Which prices a bar carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceKind {
    /// Trade prices (`Open`, `High`, `Low`, `Close`).
    Trade,
    /// Separate bid and ask bars.
    BidAsk,
}

/// Open, high, low and close of one side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ohlc {
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
}

/// One 1-minute bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinuteBar {
    /// Start of the minute, UTC.
    pub time: DateTime<Utc>,
    /// Trade prices; `Some` for [`PriceKind::Trade`].
    pub trade: Option<Ohlc>,
    /// Bid prices; `Some` for [`PriceKind::BidAsk`].
    pub bid: Option<Ohlc>,
    /// Ask prices; `Some` for [`PriceKind::BidAsk`].
    pub ask: Option<Ohlc>,
    pub volume: u64,
}

/// The bars of a range and what Saxo's history allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinuteBars {
    /// Bars in `[from, to]`, oldest first.
    pub bars: Vec<MinuteBar>,
    /// What the bars carry.
    pub kind: PriceKind,
    /// Start of the oldest bar Saxo has, known only when [`Self::exhausted`].
    pub earliest_available: Option<DateTime<Utc>>,
    /// Saxo has nothing older than the oldest bar it returned.
    pub exhausted: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ChartResponse {
    #[serde(default)]
    data: Vec<RawSample>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawSample {
    time: String,
    open: Option<Box<RawValue>>,
    high: Option<Box<RawValue>>,
    low: Option<Box<RawValue>>,
    close: Option<Box<RawValue>>,
    open_bid: Option<Box<RawValue>>,
    high_bid: Option<Box<RawValue>>,
    low_bid: Option<Box<RawValue>>,
    close_bid: Option<Box<RawValue>>,
    open_ask: Option<Box<RawValue>>,
    high_ask: Option<Box<RawValue>>,
    low_ask: Option<Box<RawValue>>,
    close_ask: Option<Box<RawValue>>,
    volume: Option<Box<RawValue>>,
}

fn ohlc(
    o: &Option<Box<RawValue>>,
    h: &Option<Box<RawValue>>,
    l: &Option<Box<RawValue>>,
    c: &Option<Box<RawValue>>,
    decimals: Option<u32>,
) -> Option<Ohlc> {
    let p = |v| raw_decimal(v).map(|d| pad_to(d, decimals));
    Some(Ohlc {
        open: p(o)?,
        high: p(h)?,
        low: p(l)?,
        close: p(c)?,
    })
}

impl RawSample {
    fn into_bar(self, decimals: Option<u32>) -> Option<MinuteBar> {
        let time = DateTime::parse_from_rfc3339(&self.time)
            .ok()?
            .with_timezone(&Utc);
        let volume = match &self.volume {
            None => 0,
            Some(_) => {
                let v = raw_decimal(&self.volume)?;
                if v.is_sign_negative() {
                    return None;
                }
                u64::try_from(v.trunc()).ok()?
            }
        };
        let trade = ohlc(&self.open, &self.high, &self.low, &self.close, decimals);
        let bid = ohlc(
            &self.open_bid,
            &self.high_bid,
            &self.low_bid,
            &self.close_bid,
            decimals,
        );
        let ask = ohlc(
            &self.open_ask,
            &self.high_ask,
            &self.low_ask,
            &self.close_ask,
            decimals,
        );
        if trade.is_none() && (bid.is_none() || ask.is_none()) {
            return None;
        }
        Some(MinuteBar {
            time,
            trade,
            bid,
            ask,
            volume,
        })
    }
}

/// Parses one chart page into bars (unsorted). Unreadable samples are dropped.
/// The second value is the number of samples Saxo sent, readable or not.
pub fn parse_minute_page(
    body: &str,
    decimals: Option<u32>,
) -> Result<(Vec<MinuteBar>, usize), serde_json::Error> {
    let resp: ChartResponse = serde_json::from_str(body)?;
    let sent = resp.data.len();
    Ok((
        resp.data
            .into_iter()
            .filter_map(|s| s.into_bar(decimals))
            .collect(),
        sent,
    ))
}

/// Reads 1-minute bars; one keep-alive HTTP client, no throttle, no retry.
#[derive(Clone)]
pub struct BarsClient {
    http: reqwest::Client,
    api_base: String,
    version: String,
}

impl BarsClient {
    /// `api_base` is e.g. `https://gateway.saxobank.com/openapi`.
    pub fn new(http: reqwest::Client, api_base: impl Into<String>) -> Self {
        Self {
            http,
            api_base: api_base.into().trim_end_matches('/').to_string(),
            version: super::chart::DEFAULT_CHART_VERSION.to_string(),
        }
    }

    /// Use another chart API version (the default is
    /// [`super::chart::DEFAULT_CHART_VERSION`]).
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// The chart URL for one page ending at `up_to`, the only URL this client
    /// can build.
    pub fn page_url(&self, uic: u64, up_to: DateTime<Utc>) -> Result<url::Url, BarsError> {
        let mut url = url::Url::parse(&format!("{}/chart/{}/charts", self.api_base, self.version))?;
        url.query_pairs_mut()
            .append_pair("AssetType", "Stock")
            .append_pair("Uic", &uic.to_string())
            .append_pair("Horizon", &MINUTE_HORIZON.to_string())
            .append_pair("Mode", "UpTo")
            .append_pair("Time", &up_to.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string())
            .append_pair("Count", &MAX_COUNT.to_string());
        Ok(url)
    }

    async fn page(
        &self,
        uic: u64,
        up_to: DateTime<Utc>,
        access_token: &str,
        decimals: Option<u32>,
    ) -> Result<(Vec<MinuteBar>, usize), BarsError> {
        let url = self.page_url(uic, up_to)?;
        let started = Instant::now();
        let sent = self.http.get(url).bearer_auth(access_token).send().await;
        super::api_metrics::record(
            super::api_metrics::Endpoint::Chart,
            started,
            sent.as_ref().ok().map(|r| r.status()),
        );
        let resp = sent?;
        let status = resp.status();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(BarsError::RateLimited {
                retry_after: retry_after(resp.headers()),
            });
        }
        let body = resp.text().await?;
        if !status.is_success() {
            return Err(BarsError::Status {
                status,
                body: body.chars().take(ERROR_BODY_BYTES).collect(),
            });
        }
        Ok(parse_minute_page(&body, decimals)?)
    }

    /// The bars with start in `[from, to]`, oldest first. Pages backwards from
    /// `to`; see the module docs. `decimals` is the instrument's
    /// `DisplayAndFormat.Decimals`.
    pub async fn fetch_range(
        &self,
        uic: u64,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        access_token: &str,
        decimals: Option<u32>,
    ) -> Result<MinuteBars, BarsError> {
        let mut all: Vec<MinuteBar> = Vec::new();
        let mut exhausted = false;
        let mut cursor = to;
        let mut covered = false;
        for _ in 0..MAX_PAGES {
            let (bars, sent) = self.page(uic, cursor, access_token, decimals).await?;
            let oldest = bars.iter().map(|b| b.time).min();
            all.extend(bars);
            if sent < MAX_COUNT as usize {
                exhausted = true;
                covered = true;
                break;
            }
            match oldest {
                Some(t) if t > from => cursor = t - ChronoDuration::microseconds(1),
                Some(_) => {
                    covered = true;
                    break;
                }
                None => return Err(BarsError::Incomplete("a full page had no readable sample")),
            }
        }
        if !covered {
            return Err(BarsError::Incomplete(
                "the page limit was reached before `from`",
            ));
        }
        all.sort_by_key(|b| b.time);
        all.dedup_by_key(|b| b.time);
        let earliest = all.first().map(|b| b.time);
        let kind = if !all.is_empty() && all.iter().all(|b| b.bid.is_some() && b.ask.is_some()) {
            PriceKind::BidAsk
        } else {
            PriceKind::Trade
        };
        all.retain(|b| b.time >= from && b.time <= to);
        if kind == PriceKind::Trade {
            all.retain(|b| b.trade.is_some());
        }
        Ok(MinuteBars {
            bars: all,
            kind,
            earliest_available: if exhausted { earliest } else { None },
            exhausted,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn t(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 10, h, m, 0).unwrap()
    }

    fn client(server: &MockServer) -> BarsClient {
        BarsClient::new(reqwest::Client::new(), server.uri())
    }

    fn trade_sample(time: DateTime<Utc>) -> String {
        format!(
            r#"{{"Time":"{}","Open":67.3,"High":67.4,"Low":67.25,"Close":67.35,"Volume":10}}"#,
            time.format("%Y-%m-%dT%H:%M:%SZ")
        )
    }

    #[test]
    fn prices_are_padded_without_float_round_trip() {
        let body = format!(r#"{{"Data":[{}]}}"#, trade_sample(t(9, 0)));
        let (bars, sent) = parse_minute_page(&body, Some(3)).unwrap();
        assert_eq!(sent, 1);
        let p = bars[0].trade.as_ref().unwrap();
        assert_eq!(p.open.to_string(), "67.300");
        assert_eq!(p.low.to_string(), "67.250");
        assert_eq!(bars[0].volume, 10);
        let body = r#"{"Data":[{"Time":"2026-11-10T09:00:00Z","Open":0.30000000000000004,
            "High":1,"Low":1,"Close":1}]}"#;
        let (bars, _) = parse_minute_page(body, None).unwrap();
        assert_eq!(
            bars[0].trade.as_ref().unwrap().open.to_string(),
            "0.30000000000000004"
        );
        assert_eq!(bars[0].volume, 0);
    }

    #[tokio::test]
    async fn pages_backwards_until_the_range_is_covered() {
        let server = MockServer::start().await;
        let first: Vec<String> = (0..MAX_COUNT as i64)
            .map(|i| trade_sample(t(18, 0) - ChronoDuration::minutes(i)))
            .collect();
        let oldest_first = t(18, 0) - ChronoDuration::minutes(MAX_COUNT as i64 - 1);
        Mock::given(method("GET"))
            .and(path("/chart/v3/charts"))
            .and(query_param("Horizon", "1"))
            .and(query_param("Uic", "4711"))
            .and(query_param("Time", "2026-11-10T18:00:00.000000Z"))
            .and(header("Authorization", "Bearer tok"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!(r#"{{"Data":[{}]}}"#, first.join(","))),
            )
            .expect(1)
            .mount(&server)
            .await;
        let second_cursor = oldest_first - ChronoDuration::microseconds(1);
        Mock::given(method("GET"))
            .and(query_param(
                "Time",
                second_cursor.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"{{"Data":[{},{}]}}"#,
                trade_sample(oldest_first - ChronoDuration::minutes(1)),
                trade_sample(oldest_first - ChronoDuration::minutes(2)),
            )))
            .expect(1)
            .mount(&server)
            .await;
        let from = oldest_first - ChronoDuration::minutes(1);
        let r = client(&server)
            .fetch_range(4711, from, t(18, 0), "tok", Some(2))
            .await
            .unwrap();
        assert_eq!(r.bars.len(), MAX_COUNT as usize + 1);
        assert_eq!(r.bars[0].time, from);
        assert_eq!(r.bars.last().unwrap().time, t(18, 0));
        assert!(r.exhausted);
        assert_eq!(
            r.earliest_available,
            Some(oldest_first - ChronoDuration::minutes(2))
        );
        assert_eq!(r.kind, PriceKind::Trade);
    }

    #[tokio::test]
    async fn a_full_unreadable_page_and_the_page_cap_are_incomplete() {
        let server = MockServer::start().await;
        let junk: Vec<&str> = (0..MAX_COUNT).map(|_| r#"{"Time":"x"}"#).collect();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!(r#"{{"Data":[{}]}}"#, junk.join(","))),
            )
            .mount(&server)
            .await;
        let err = client(&server)
            .fetch_range(1, t(8, 0), t(10, 0), "tok", None)
            .await
            .unwrap_err();
        assert!(matches!(err, BarsError::Incomplete(_)));

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                r#"{{"Data":[{}]}}"#,
                (0..MAX_COUNT as i64)
                    .map(|i| trade_sample(t(18, 0) - ChronoDuration::minutes(i)))
                    .collect::<Vec<_>>()
                    .join(",")
            )))
            .mount(&server)
            .await;
        let from = t(18, 0) - ChronoDuration::days(6);
        let err = client(&server)
            .fetch_range(1, from, t(18, 0), "tok", None)
            .await;
        assert!(matches!(err, Err(BarsError::Incomplete(_))));
    }

    #[tokio::test]
    async fn the_version_defaults_to_v3_and_is_configurable() {
        let server = MockServer::start().await;
        for version in ["v3", "v4"] {
            Mock::given(method("GET"))
                .and(path(format!("/chart/{version}/charts")))
                .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"Data":[]}"#))
                .expect(1)
                .mount(&server)
                .await;
        }
        client(&server)
            .fetch_range(1, t(8, 0), t(10, 0), "tok", None)
            .await
            .unwrap();
        client(&server)
            .with_version("v4")
            .fetch_range(1, t(8, 0), t(10, 0), "tok", None)
            .await
            .unwrap();
        assert_eq!(
            client(&server).page_url(1, t(8, 0)).unwrap().path(),
            "/chart/v3/charts"
        );
    }

    /// A v3 answer as Saxo documents it for a stock: `ChartInfo` and
    /// `DataVersion` beside `Data`, and an `Interest` per sample.
    #[test]
    fn a_v3_page_is_read() {
        let body = r#"{"ChartInfo":{"ExchangeId":"SSE","FirstSampleTime":"2026-11-03T08:00:00.000000Z",
            "DelayedByMinutes":0,"Horizon":1},"Data":[{"Close":67.35,"High":67.4,"Interest":0,
            "Low":67.25,"Open":67.3,"Time":"2026-11-10T09:00:00.000000Z","Volume":1200}],
            "DataVersion":7}"#;
        let (bars, sent) = parse_minute_page(body, Some(2)).unwrap();
        assert_eq!(sent, 1);
        assert_eq!(bars[0].time, t(9, 0));
        let p = bars[0].trade.as_ref().unwrap();
        assert_eq!(
            (p.open.to_string(), p.high.to_string(), p.close.to_string()),
            ("67.30".into(), "67.40".into(), "67.35".into())
        );
        assert_eq!(bars[0].volume, 1200);
    }

    #[tokio::test]
    async fn bid_ask_bars_are_detected() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"Data":[{"Time":"2026-11-10T09:00:00Z",
                "OpenBid":1.1,"HighBid":1.2,"LowBid":1.0,"CloseBid":1.15,
                "OpenAsk":1.2,"HighAsk":1.3,"LowAsk":1.1,"CloseAsk":1.25}]}"#,
            ))
            .mount(&server)
            .await;
        let r = client(&server)
            .fetch_range(1, t(8, 0), t(10, 0), "tok", Some(2))
            .await
            .unwrap();
        assert_eq!(r.kind, PriceKind::BidAsk);
        assert_eq!(r.bars[0].bid.as_ref().unwrap().open.to_string(), "1.10");
        assert_eq!(r.bars[0].ask.as_ref().unwrap().high.to_string(), "1.30");
        assert!(r.bars[0].trade.is_none());
    }

    #[tokio::test]
    async fn a_rate_limit_and_other_errors_are_reported() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
            .expect(1)
            .mount(&server)
            .await;
        let err = client(&server)
            .fetch_range(1, t(8, 0), t(10, 0), "tok", None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, BarsError::RateLimited { retry_after } if retry_after == Duration::from_secs(1))
        );

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_string("nope"))
            .mount(&server)
            .await;
        let err = client(&server)
            .fetch_range(1, t(8, 0), t(10, 0), "tok", None)
            .await
            .unwrap_err();
        assert!(matches!(err, BarsError::Status { status, .. } if status.as_u16() == 404));
    }
}
