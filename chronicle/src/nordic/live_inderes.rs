//! The Inderes newsroom poller of `nordic-live` (NEX-362).
//!
//! Non-regulatory press releases of companies whose newsroom runs on Inderes
//! never reach MFN's feed or WebSocket. This task polls each configured
//! company's widget ([`super::inderes`]) and hands every new release to the main
//! loop as an [`InderesBatch`], which publishes it through the announcement path
//! of the socket (the emit queue, the producer, Slack) as an `mfn`
//! `company_announcement` whose `source_id` is the Inderes id, which is MFN's
//! `news_id`. signal and the analyst then treat it like any MFN release, and an
//! MFN copy of it is the same row and the same decision.
//!
//! * Each company is polled by a task of its own, so companies run
//!   concurrently with at most one request in flight per company, every
//!   [`PollIntervals::active`] (5 s) from 06:00 to 23:00 in its exchange's time
//!   zone on trading days and every [`PollIntervals::idle`] (60 s) otherwise.
//!   Their first polls are spread evenly across the interval so they do not
//!   all fire at once.
//! * A failing company backs off ([`next_delay`]: the interval doubled per
//!   failure in a row, at most [`MAX_BACKOFF`]); a 429 pauses every company
//!   for its `Retry-After` ([`RATE_LIMIT_PAUSE`] without one, at most
//!   [`MAX_BACKOFF`]), since the limit is per client; a token re-read after a
//!   refusal that is refused again is not re-read for [`REFUSED_TOKEN_RETRY`],
//!   and a failing loader is retried with the same backoff.
//! * Regulatory items (`STOCK_EXCHANGE_RELEASE`) come from MFN and are skipped;
//!   an item dated in the future is never published early (it may be under
//!   embargo); ids already handled are skipped in memory.
//! * The newest `publishedAt` per company is kept in `inderes_live_state`; a
//!   poll lists from it minus [`OVERLAP`]. A company's first poll sets it to now
//!   and publishes nothing: history is only published by [`backfill`].
//! * The poller never touches the socket: it runs in its own task and only
//!   sends finished items to the main loop.

use super::events::{announcement_event, EventSink};
use super::feed::NewsItem;
use super::inderes::{InderesApi, InderesError, ListItem, Publication};
use super::live::{publish_live, Registered};
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Timelike, Utc};
use metrics::{counter, gauge, histogram};
use model::session::{Day, Sessions};
use sqlx::{PgPool, Row};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn, Span};
use uuid::Uuid;

/// How far before the watermark a poll lists, for items Inderes shows late.
pub const OVERLAP: ChronoDuration = ChronoDuration::minutes(10);
/// How long the widget token is used before it is read again.
pub const TOKEN_MAX_AGE: ChronoDuration = ChronoDuration::hours(1);
/// Local hour polling at the active interval starts (inclusive).
pub const ACTIVE_FROM_HOUR: u32 = 6;
/// Local hour polling at the active interval ends (exclusive).
pub const ACTIVE_UNTIL_HOUR: u32 = 23;
/// Gap between two requests of the backfill: at most 2 per second.
pub const BACKFILL_GAP: Duration = Duration::from_millis(500);
/// How many 429s the backfill waits out before it counts releases as failed.
pub const BACKFILL_RATE_LIMIT_RETRIES: u32 = 10;
/// How often the companies and the exchange calendars are read again.
pub const RELOAD_EVERY: Duration = Duration::from_secs(10 * 60);
/// Capacity of the channel to the main loop.
pub const BATCH_CAPACITY: usize = 64;
/// The longest wait after failures or a 429 (the stale alert fires at 10 minutes).
pub const MAX_BACKOFF: Duration = Duration::from_secs(5 * 60);
/// How long every company pauses after a 429 without `Retry-After`.
pub const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(60);
/// How long a token that was read after a refusal and refused too is used
/// before the loader is asked again.
pub const REFUSED_TOKEN_RETRY: ChronoDuration = ChronoDuration::minutes(1);
/// The first wait before the loader is asked again after it failed.
const LOADER_RETRY: Duration = Duration::from_secs(5);

/// Histogram buckets (seconds) for `nordic_live_inderes_publish_to_emit_seconds`.
pub const PUBLISH_TO_EMIT_BUCKETS: &[f64] = &[
    1.0, 2.0, 3.0, 5.0, 7.5, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 900.0,
];

/// A company registered with an Inderes newsroom widget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InderesCompany {
    /// Ticker.
    pub ticker: String,
    /// ISO 10383 MIC.
    pub exchange_mic: String,
    /// The `PublicationArchive` widget that includes press releases.
    pub widget_id: String,
    /// The registry's display name.
    pub name: Option<String>,
    /// The MFN slug, when the company has one.
    pub mfn_slug: Option<String>,
}

impl InderesCompany {
    /// `ticker:exchange_mic`, the Kafka key and the state's identity.
    pub fn key(&self) -> String {
        format!("{}:{}", self.ticker, self.exchange_mic)
    }

    /// As a registered company of the live path (an empty slug without one).
    pub fn registered(&self) -> Registered {
        Registered {
            ticker: self.ticker.clone(),
            exchange_mic: self.exchange_mic.clone(),
            mfn_slug: self.mfn_slug.clone().unwrap_or_default(),
            name: self.name.clone(),
        }
    }
}

/// The companies with an `inderes_widget_id`, from chronicle's `companies`.
pub async fn load_companies(pool: &PgPool) -> sqlx::Result<Vec<InderesCompany>> {
    let rows = sqlx::query(
        "SELECT ticker, exchange_mic, inderes_widget_id, name, mfn_slug FROM companies \
         WHERE inderes_widget_id IS NOT NULL ORDER BY exchange_mic, ticker",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| InderesCompany {
            ticker: r.get("ticker"),
            exchange_mic: r.get("exchange_mic"),
            widget_id: r.get("inderes_widget_id"),
            name: r.get("name"),
            mfn_slug: r.get("mfn_slug"),
        })
        .collect())
}

/// One company's new releases, for the main loop.
#[derive(Debug, Clone)]
pub struct InderesBatch {
    /// The company.
    pub company: InderesCompany,
    /// The releases, oldest first, each language version its own item.
    pub items: Vec<NewsItem>,
    /// When they were read.
    pub received_at: DateTime<Utc>,
}

/// Outcomes of `nordic_live_inderes_polls_total`.
pub const POLL_OUTCOMES: &[&str] = &[
    "ok",
    "first",
    "unauthorized",
    "rate_limited",
    "error",
    "invalid",
];
/// Outcomes of `nordic_live_inderes_items_total`.
pub const ITEM_OUTCOMES: &[&str] = &[
    "published",
    "regulatory_skipped",
    "cision_skipped",
    "future",
    "duplicate",
    "invalid",
];

/// Registers every `nordic_live_inderes_*` counter at zero.
pub fn describe_inderes_metrics() {
    for outcome in POLL_OUTCOMES {
        counter!("nordic_live_inderes_polls_total", "outcome" => *outcome).absolute(0);
    }
    for outcome in ITEM_OUTCOMES {
        counter!("nordic_live_inderes_items_total", "outcome" => *outcome).absolute(0);
    }
    gauge!("nordic_live_inderes_companies").set(0.0);
}

/// Counts one item outcome.
pub fn count_item(outcome: &'static str) {
    counter!("nordic_live_inderes_items_total", "outcome" => outcome).increment(1);
}

/// Records `nordic_live_inderes_publish_to_emit_seconds` for a release
/// published at `published_at` and sent to Kafka now.
pub fn record_publish_to_emit(published_at: DateTime<Utc>, sent_at: DateTime<Utc>) {
    let seconds = (sent_at - published_at).num_milliseconds().max(0) as f64 / 1000.0;
    histogram!("nordic_live_inderes_publish_to_emit_seconds").record(seconds);
}

fn count_poll(outcome: &'static str) {
    counter!("nordic_live_inderes_polls_total", "outcome" => outcome).increment(1);
}

fn set_polling_hours(company: &InderesCompany, active: bool) {
    gauge!(
        "nordic_live_inderes_polling_hours",
        "ticker" => company.ticker.clone(),
        "exchange_mic" => company.exchange_mic.clone()
    )
    .set(if active { 1.0 } else { 0.0 });
}

fn mark_success(company: &InderesCompany, now: DateTime<Utc>) {
    gauge!(
        "nordic_live_inderes_last_success_timestamp_seconds",
        "ticker" => company.ticker.clone(),
        "exchange_mic" => company.exchange_mic.clone()
    )
    .set(now.timestamp_millis() as f64 / 1000.0);
}

/// The wait after `failures` failures in a row: `interval` doubled per failure,
/// at most [`MAX_BACKOFF`]; `interval` itself after a success.
pub fn next_delay(interval: Duration, failures: u32) -> Duration {
    let factor = 2u32.saturating_pow(failures.min(16));
    interval
        .saturating_mul(factor)
        .min(MAX_BACKOFF.max(interval))
}

#[derive(Debug, Default)]
struct TokenState {
    token: Option<String>,
    fetched_at: Option<DateTime<Utc>>,
    after_refusal: bool,
    loader_failures: u32,
    loader_retry_at: Option<DateTime<Utc>>,
}

/// The global widget token, shared by every company's task: read again after
/// [`TOKEN_MAX_AGE`] or a 401/403, never more than once for many companies
/// refused at the same time, and with a backoff when the loader fails.
#[derive(Debug, Default)]
pub struct Tokens {
    state: tokio::sync::Mutex<TokenState>,
}

impl Tokens {
    /// The current token, read from the loader when there is none or it is
    /// older than [`TOKEN_MAX_AGE`]. While the loader backs off after failing,
    /// fails at once without asking it.
    pub async fn get(
        &self,
        api: &dyn InderesApi,
        now: DateTime<Utc>,
    ) -> Result<String, InderesError> {
        let mut s = self.state.lock().await;
        let fresh = s
            .fetched_at
            .is_some_and(|at| now - at < TOKEN_MAX_AGE && now >= at);
        if let (Some(token), true) = (&s.token, fresh) {
            return Ok(token.clone());
        }
        if s.loader_retry_at.is_some_and(|at| now < at) {
            return Err(InderesError::Transport(
                "the widget loader failed, backing off".into(),
            ));
        }
        match api.token().await {
            Ok(token) => {
                s.token = Some(token.clone());
                s.fetched_at = Some(now);
                s.loader_failures = 0;
                s.loader_retry_at = None;
                Ok(token)
            }
            Err(e) => {
                s.loader_failures += 1;
                let wait = next_delay(LOADER_RETRY, s.loader_failures - 1);
                s.loader_retry_at = Some(now + ChronoDuration::from_std(wait).unwrap_or_default());
                warn!(error = %e, failures = s.loader_failures, retry_in = ?wait,
                      "reading the Inderes widget token failed");
                Err(e)
            }
        }
    }

    /// Called when `token` was refused. True if a retry with a token read anew
    /// is worth it: always for a token another task already replaced, and for
    /// the current one unless it was itself read after a refusal less than
    /// [`REFUSED_TOKEN_RETRY`] ago (then the refusal is not about the token's
    /// age, and asking again at once only multiplies the requests).
    pub async fn refused(&self, token: &str, now: DateTime<Utc>) -> bool {
        let mut s = self.state.lock().await;
        if s.token.as_deref() != Some(token) {
            return true;
        }
        let recent = s
            .fetched_at
            .is_some_and(|at| now - at < REFUSED_TOKEN_RETRY && now >= at);
        if s.after_refusal && recent {
            return false;
        }
        s.token = None;
        s.fetched_at = None;
        s.after_refusal = true;
        true
    }

    async fn accepted(&self, token: &str) {
        let mut s = self.state.lock().await;
        if s.token.as_deref() == Some(token) {
            s.after_refusal = false;
        }
    }
}

/// Runs `request` with the token; on a 401/403 reads the token again and
/// retries once (see [`Tokens::refused`] for when it does not).
pub async fn with_token<T, F, Fut>(
    api: &dyn InderesApi,
    tokens: &Tokens,
    now: DateTime<Utc>,
    request: F,
) -> Result<T, InderesError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<T, InderesError>>,
{
    let token = tokens.get(api, now).await?;
    let result = match request(token.clone()).await {
        Err(InderesError::Unauthorized(status)) => {
            if !tokens.refused(&token, now).await {
                return Err(InderesError::Unauthorized(status));
            }
            info!(status, "Inderes refused the widget token, reading it again");
            let token = tokens.get(api, now).await?;
            let retried = request(token.clone()).await;
            if !matches!(retried, Err(InderesError::Unauthorized(_))) {
                tokens.accepted(&token).await;
            }
            return retried;
        }
        other => other,
    };
    if !matches!(result, Err(InderesError::Unauthorized(_))) {
        tokens.accepted(&token).await;
    }
    result
}

/// What the poller remembers about one company.
#[derive(Debug, Default, Clone)]
pub struct CompanyState {
    /// The newest `publishedAt` handled, `None` before the first poll.
    pub watermark: Option<DateTime<Utc>>,
    /// Ids handled within the overlap, with their `publishedAt`.
    handled: HashMap<Uuid, DateTime<Utc>>,
    /// Future-dated ids already counted.
    future: HashSet<Uuid>,
    /// Cision-distributed entries already counted, with their `publishedAt`.
    cision: HashMap<String, DateTime<Utc>>,
    /// Whether an invalid response was logged for this company.
    warned_invalid: bool,
}

impl CompanyState {
    /// A company whose watermark was stored.
    pub fn resumed(watermark: DateTime<Utc>) -> Self {
        Self {
            watermark: Some(watermark),
            ..Self::default()
        }
    }

    fn handle(&mut self, id: Uuid, published_at: DateTime<Utc>) -> bool {
        self.handled.insert(id, published_at).is_none()
    }

    fn prune(&mut self) {
        if let Some(w) = self.watermark {
            let keep_from = w - OVERLAP * 2;
            self.handled.retain(|_, at| *at >= keep_from);
            self.cision.retain(|_, at| *at >= keep_from);
            self.future.retain(|id| !self.handled.contains_key(id));
        }
    }

    fn warn_invalid(&mut self, company: &InderesCompany, why: &str) {
        if !self.warned_invalid {
            self.warned_invalid = true;
            warn!(ticker = %company.ticker, exchange_mic = %company.exchange_mic, error = why,
                  "unexpected Inderes response shape, counted as invalid (logged once per company)");
        }
    }
}

/// What one poll of one company produced.
#[derive(Debug, Default)]
pub struct Polled {
    /// New releases, oldest first; empty on the first poll.
    pub items: Vec<NewsItem>,
    /// `ok`, `first`, `unauthorized`, `rate_limited`, `error` or `invalid`.
    pub outcome: &'static str,
    /// Whether the watermark moved and should be stored.
    pub watermark_moved: bool,
    /// Set after a 429: how long every company should pause.
    pub rate_limited: Option<Duration>,
}

impl Polled {
    fn failed(e: &InderesError) -> Self {
        Self {
            outcome: e.outcome(),
            rate_limited: rate_limit_pause(e),
            ..Self::default()
        }
    }

    /// True for `ok` and `first`.
    pub fn succeeded(&self) -> bool {
        matches!(self.outcome, "ok" | "first")
    }
}

fn rate_limit_pause(e: &InderesError) -> Option<Duration> {
    match e {
        InderesError::RateLimited(after) => {
            Some(after.unwrap_or(RATE_LIMIT_PAUSE).min(MAX_BACKOFF))
        }
        _ => None,
    }
}

/// Polls one company once at `now`: lists from the watermark minus
/// [`OVERLAP`], skips regulatory, future and handled items, fetches the text of
/// each new one and of its other language versions, and moves the watermark to
/// the newest handled `publishedAt`. A failed request ends the poll; the items
/// after it are tried again at the next one.
pub async fn poll_company(
    api: &dyn InderesApi,
    tokens: &Tokens,
    company: &InderesCompany,
    state: &mut CompanyState,
    lang: &str,
    now: DateTime<Utc>,
) -> Polled {
    let first = state.watermark.is_none();
    let since = state.watermark.unwrap_or(now) - OVERLAP;
    let listed = with_token(api, tokens, now, |token| async move {
        api.list(&token, &company.widget_id, lang, Some(since))
            .await
    })
    .await;
    let list = match listed {
        Ok(list) => list,
        Err(e) => {
            if let InderesError::Invalid(why) = &e {
                state.warn_invalid(company, why);
            } else {
                warn!(ticker = %company.ticker, exchange_mic = %company.exchange_mic,
                      error = %e, "Inderes list request failed, retrying at the next poll");
            }
            return Polled::failed(&e);
        }
    };
    for why in &list.invalid {
        count_item("invalid");
        state.warn_invalid(company, why);
    }
    for (cision_id, published_at) in &list.cision {
        let new = state
            .cision
            .insert(cision_id.clone(), *published_at)
            .is_none();
        if new && !first {
            count_item("cision_skipped");
        }
    }

    if first {
        for item in &list.items {
            state.handle(item.id, item.published_at);
        }
        state.watermark = Some(now);
        info!(ticker = %company.ticker, exchange_mic = %company.exchange_mic,
              skipped = list.items.len(), "first Inderes poll: watermark set to now, no history published");
        return Polled {
            outcome: "first",
            watermark_moved: true,
            ..Polled::default()
        };
    }

    let mut out = Polled {
        outcome: "ok",
        ..Polled::default()
    };
    let mut newest = state.watermark;
    let mut listed: Vec<&ListItem> = list
        .items
        .iter()
        .filter(|i| i.published_at >= since)
        .collect();
    listed.sort_by_key(|i| i.published_at);
    for item in listed {
        if state.handled.contains_key(&item.id) {
            continue;
        }
        if item.published_at > now {
            if state.future.insert(item.id) {
                count_item("future");
                info!(ticker = %company.ticker, news_id = %item.id,
                      published_at = %item.published_at.to_rfc3339(),
                      "Inderes item dated in the future, not published before its time");
            }
            continue;
        }
        if item.is_regulatory() {
            count_item("regulatory_skipped");
            state.handle(item.id, item.published_at);
            newest = newest.max(Some(item.published_at));
            continue;
        }
        match fetch_release(api, tokens, company, state, item.id, now).await {
            Ok(release) => {
                out.items.extend(release.items);
                for (id, at) in release.handled {
                    state.handle(id, at);
                }
                state.handle(item.id, item.published_at);
                newest = newest.max(Some(item.published_at));
            }
            Err(e) => {
                warn!(ticker = %company.ticker, news_id = %item.id, error = %e,
                      "Inderes publication request failed, retrying at the next poll");
                out.outcome = e.outcome();
                out.rate_limited = rate_limit_pause(&e);
                break;
            }
        }
    }
    if newest > state.watermark {
        state.watermark = newest;
        out.watermark_moved = true;
    }
    state.prune();
    out
}

/// A release read in full: its MFN items and every id it handled.
#[derive(Debug, Default)]
struct Release {
    items: Vec<NewsItem>,
    handled: Vec<(Uuid, DateTime<Utc>)>,
}

/// Fetches a release and its other language versions not handled yet, as MFN
/// items. A release or translation whose text has an unexpected shape, or that
/// answers a permanent 4xx (deleted, or a draft translation), is counted
/// `invalid` and handled (not retried), so it never holds the watermark back.
/// Fails only on a request error worth retrying (transport, 5xx, 401/403,
/// 429), and then handles nothing, so the whole release is read again at the
/// next poll.
async fn fetch_release(
    api: &dyn InderesApi,
    tokens: &Tokens,
    company: &InderesCompany,
    state: &mut CompanyState,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<Release, InderesError> {
    let slug = company.mfn_slug.clone().unwrap_or_default();
    let mut out = Release::default();
    let main = match fetch_publication(api, tokens, now, id).await {
        Ok(p) => p,
        Err(InderesError::Invalid(why)) => {
            count_item("invalid");
            state.warn_invalid(company, &why);
            return Ok(out);
        }
        Err(e) if e.is_permanent() => {
            count_item("invalid");
            warn!(ticker = %company.ticker, news_id = %id, error = %e,
                  "Inderes release cannot be read, skipped");
            return Ok(out);
        }
        Err(e) => return Err(e),
    };
    let translations = main.translations.clone();
    if let Some(item) = publishable(main, now) {
        out.items.push(item.into_news_item(&slug));
    }
    for (lang, other) in translations {
        if state.handled.contains_key(&other) {
            count_item("duplicate");
            continue;
        }
        match fetch_publication(api, tokens, now, other).await {
            Ok(p) if p.published_at > now => {
                if state.future.insert(other) {
                    count_item("future");
                }
            }
            Ok(p) => {
                out.handled.push((other, p.published_at));
                if let Some(p) = publishable(p, now) {
                    out.items.push(p.into_news_item(&slug));
                }
            }
            Err(InderesError::Invalid(why)) => {
                count_item("invalid");
                state.warn_invalid(company, &format!("translation {lang}: {why}"));
                out.handled.push((other, now));
            }
            Err(e) if e.is_permanent() => {
                count_item("invalid");
                warn!(ticker = %company.ticker, news_id = %other, lang, error = %e,
                      "Inderes translation cannot be read, skipped");
                out.handled.push((other, now));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

fn publishable(p: Publication, now: DateTime<Utc>) -> Option<Publication> {
    if p.is_regulatory() {
        count_item("regulatory_skipped");
        return None;
    }
    if p.published_at > now {
        count_item("future");
        return None;
    }
    Some(p)
}

async fn fetch_publication(
    api: &dyn InderesApi,
    tokens: &Tokens,
    now: DateTime<Utc>,
    id: Uuid,
) -> Result<Publication, InderesError> {
    with_token(api, tokens, now, |token| async move {
        api.publication(&token, id).await
    })
    .await
}

/// The poll intervals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollIntervals {
    /// From 06:00 to 23:00 local time on the exchange's trading days.
    pub active: Duration,
    /// Otherwise.
    pub idle: Duration,
}

impl Default for PollIntervals {
    fn default() -> Self {
        Self {
            active: Duration::from_secs(5),
            idle: Duration::from_secs(60),
        }
    }
}

/// True from 06:00 to 23:00 in the exchange's time zone on its trading days.
/// When the calendar does not know the date or the MIC, weekdays count as
/// trading days (the fast interval is the safe side).
pub fn in_polling_hours(sessions: &Sessions, mic: &str, now: DateTime<Utc>) -> bool {
    let tz = sessions.get(mic).map(|(e, _)| e.timezone).or_else(|| {
        model::exchange::timezone(mic).and_then(|name| name.parse::<chrono_tz::Tz>().ok())
    });
    let Some(tz) = tz else {
        return true;
    };
    let local = now.with_timezone(&tz);
    if !(ACTIVE_FROM_HOUR..ACTIVE_UNTIL_HOUR).contains(&local.hour()) {
        return false;
    }
    match sessions.day(mic, local.date_naive()) {
        Day::Trading(_) => true,
        Day::Closed => false,
        Day::Unknown => local.weekday().num_days_from_monday() < 5,
    }
}

/// The interval after a poll of a company on `mic` at `now`.
pub fn interval(
    intervals: PollIntervals,
    sessions: &Sessions,
    mic: &str,
    now: DateTime<Utc>,
) -> Duration {
    if in_polling_hours(sessions, mic, now) {
        intervals.active
    } else {
        intervals.idle
    }
}

/// The stored watermarks, by `ticker:exchange_mic`.
pub async fn load_watermarks(pool: &PgPool) -> sqlx::Result<HashMap<String, DateTime<Utc>>> {
    let rows = sqlx::query("SELECT ticker, exchange_mic, watermark FROM inderes_live_state")
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                format!(
                    "{}:{}",
                    r.get::<String, _>("ticker"),
                    r.get::<String, _>("exchange_mic")
                ),
                r.get("watermark"),
            )
        })
        .collect())
}

/// Stores a company's watermark, never moving it back.
pub async fn store_watermark(
    pool: &PgPool,
    company: &InderesCompany,
    watermark: DateTime<Utc>,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO inderes_live_state (ticker, exchange_mic, watermark, updated_at) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (ticker, exchange_mic) DO UPDATE \
           SET watermark = GREATEST(inderes_live_state.watermark, EXCLUDED.watermark), \
               updated_at = EXCLUDED.updated_at",
    )
    .bind(&company.ticker)
    .bind(&company.exchange_mic)
    .bind(watermark)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

/// Settings of [`run_poller`].
#[derive(Debug, Clone)]
pub struct PollerConfig {
    /// The intervals.
    pub intervals: PollIntervals,
    /// The `lang` parameter of the list request.
    pub lang: String,
}

/// Loads the exchange calendars from signal's database; `None` keeps the last.
pub type SessionsLoader =
    Box<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = Option<Sessions>> + Send>> + Send>;

/// What every company's task shares.
struct Shared {
    api: Box<dyn InderesApi>,
    pool: PgPool,
    tokens: Tokens,
    sessions: std::sync::RwLock<Sessions>,
    paused_until: std::sync::Mutex<Option<tokio::time::Instant>>,
    config: PollerConfig,
    out: mpsc::Sender<InderesBatch>,
}

impl Shared {
    fn pause(&self, pause: Duration) {
        let until = tokio::time::Instant::now() + pause;
        let mut p = self
            .paused_until
            .lock()
            .expect("pause lock is never poisoned");
        if p.is_none_or(|at| at < until) {
            *p = Some(until);
        }
        warn!(pause = ?pause, "Inderes rate limited this client, pausing every company");
    }

    fn paused_until(&self) -> Option<tokio::time::Instant> {
        let p = *self
            .paused_until
            .lock()
            .expect("pause lock is never poisoned");
        p.filter(|at| *at > tokio::time::Instant::now())
    }

    fn polling_hours(&self, mic: &str) -> bool {
        let sessions = self
            .sessions
            .read()
            .expect("sessions lock is never poisoned");
        in_polling_hours(&sessions, mic, Utc::now())
    }
}

/// The start offset of company `index` of `count`: spread evenly across `interval`.
pub fn start_offset(index: usize, count: usize, interval: Duration) -> Duration {
    if count == 0 {
        return Duration::ZERO;
    }
    let count = u32::try_from(count).unwrap_or(u32::MAX);
    let index = u32::try_from(index).unwrap_or(u32::MAX).min(count);
    interval / count * index
}

/// One company's loop: polls, hands new items to the main loop, stores the
/// watermark and waits [`next_delay`], or longer while every company pauses
/// after a 429. Ends when the main loop is gone.
async fn run_company(
    shared: std::sync::Arc<Shared>,
    company: InderesCompany,
    mut state: CompanyState,
    offset: Duration,
) {
    tokio::time::sleep(offset).await;
    let mut failures: u32 = 0;
    loop {
        while let Some(until) = shared.paused_until() {
            tokio::time::sleep_until(until).await;
        }
        let polled = poll_company(
            shared.api.as_ref(),
            &shared.tokens,
            &company,
            &mut state,
            &shared.config.lang,
            Utc::now(),
        )
        .await;
        count_poll(polled.outcome);
        if polled.succeeded() {
            mark_success(&company, Utc::now());
            failures = 0;
        } else {
            failures = failures.saturating_add(1);
        }
        if let Some(pause) = polled.rate_limited {
            shared.pause(pause);
        }
        if !polled.items.is_empty() {
            let batch = InderesBatch {
                company: company.clone(),
                items: polled.items,
                received_at: Utc::now(),
            };
            if shared.out.send(batch).await.is_err() {
                return;
            }
        }
        if polled.watermark_moved {
            if let Some(w) = state.watermark {
                if let Err(e) = store_watermark(&shared.pool, &company, w, Utc::now()).await {
                    warn!(ticker = %company.ticker, error = %e,
                          "storing the Inderes watermark failed, kept in memory");
                }
            }
        }
        let active = shared.polling_hours(&company.exchange_mic);
        set_polling_hours(&company, active);
        let interval = if active {
            shared.config.intervals.active
        } else {
            shared.config.intervals.idle
        };
        let wait = next_delay(interval, failures);
        if failures > 0 {
            info!(ticker = %company.ticker, exchange_mic = %company.exchange_mic, failures,
                  next_poll_in = ?wait, outcome = polled.outcome, "Inderes poll failed, backing off");
        }
        if shared.out.is_closed() {
            return;
        }
        tokio::time::sleep(wait).await;
    }
}

/// Polls every configured company until `out` closes. Each company has a task
/// of its own ([`run_company`]), so companies run concurrently with at most
/// one request in flight each; first polls are spread evenly across the active
/// interval ([`start_offset`]). Companies and calendars are read again every
/// [`RELOAD_EVERY`]: a company that loses its widget id (or whose id changes)
/// has its task stopped, a new one starts with a first poll (or its stored
/// watermark).
pub async fn run_poller(
    api: Box<dyn InderesApi>,
    pool: PgPool,
    load_sessions: SessionsLoader,
    config: PollerConfig,
    out: mpsc::Sender<InderesBatch>,
) {
    let shared = std::sync::Arc::new(Shared {
        api,
        pool,
        tokens: Tokens::default(),
        sessions: std::sync::RwLock::new(Sessions::default()),
        paused_until: std::sync::Mutex::new(None),
        config,
        out,
    });
    let mut tasks: HashMap<String, (InderesCompany, tokio::task::JoinHandle<()>)> = HashMap::new();
    loop {
        if shared.out.is_closed() {
            break;
        }
        if let Some(s) = load_sessions().await {
            *shared
                .sessions
                .write()
                .expect("sessions lock is never poisoned") = s;
        }
        match (
            load_companies(&shared.pool).await,
            load_watermarks(&shared.pool).await,
        ) {
            (Ok(loaded), Ok(stored)) => {
                if loaded.len() != tasks.len() {
                    info!(companies = loaded.len(), "Inderes newsrooms to poll");
                }
                tasks.retain(|key, (company, handle)| {
                    let keep = loaded.iter().any(|c| c == company) && !handle.is_finished();
                    if !keep {
                        handle.abort();
                        set_polling_hours(company, false);
                        info!(key, "stopped polling an Inderes newsroom");
                    }
                    keep
                });
                let count = loaded.len();
                for (index, company) in loaded.into_iter().enumerate() {
                    if tasks.contains_key(&company.key()) {
                        continue;
                    }
                    let state = stored
                        .get(&company.key())
                        .map(|w| CompanyState::resumed(*w))
                        .unwrap_or_default();
                    let offset = start_offset(index, count, shared.config.intervals.active);
                    let handle =
                        tokio::spawn(run_company(shared.clone(), company.clone(), state, offset));
                    tasks.insert(company.key(), (company, handle));
                }
                gauge!("nordic_live_inderes_companies").set(tasks.len() as f64);
            }
            (Err(e), _) | (_, Err(e)) => {
                warn!(error = %e, "loading Inderes companies failed, keeping the old list");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(RELOAD_EVERY) => {}
            _ = shared.out.closed() => break,
        }
    }
    for (_, (_, handle)) in tasks {
        handle.abort();
    }
}

/// What [`backfill`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BackfillSummary {
    /// Entries listed.
    pub listed: usize,
    /// Events sent to `special.events`.
    pub published: usize,
    /// Regulatory entries skipped.
    pub regulatory: usize,
    /// Cision-distributed entries skipped (MFN carries them under its own id).
    pub cision: usize,
    /// Entries or texts that could not be read.
    pub failed: usize,
}

/// Publishes a company's whole Inderes history, oldest first: one list request
/// without `startDate`, then the text of each non-regulatory release and its
/// other language versions, one request every `gap` (at most 2 per second with
/// [`BACKFILL_GAP`]), each sent to `sink` as soon as it is read. Old releases
/// start no analyst work (NEX-358), and signal dedupes by id.
pub async fn backfill(
    api: &dyn InderesApi,
    company: &InderesCompany,
    lang: &str,
    sink: &(dyn EventSink + Send + Sync),
    gap: Duration,
) -> Result<BackfillSummary, InderesError> {
    let tokens = Tokens::default();
    let mut summary = BackfillSummary::default();
    let list = with_token(api, &tokens, Utc::now(), |token| async move {
        api.list(&token, &company.widget_id, lang, None).await
    })
    .await?;
    summary.listed = list.items.len() + list.cision.len();
    summary.cision = list.cision.len();
    summary.failed += list.invalid.len();
    let mut items: Vec<&ListItem> = list.items.iter().collect();
    items.sort_by_key(|i| i.published_at);
    let mut done: HashSet<Uuid> = HashSet::new();
    let registered = company.registered().as_company();
    let slug = company.mfn_slug.clone().unwrap_or_default();
    let mut pending: Vec<Uuid> = Vec::new();
    let mut rate_limited = 0;
    for item in items {
        if item.is_regulatory() {
            summary.regulatory += 1;
            continue;
        }
        if item.published_at > Utc::now() {
            continue;
        }
        pending.push(item.id);
        while let Some(id) = pending.pop() {
            if !done.insert(id) {
                continue;
            }
            tokio::time::sleep(gap).await;
            match fetch_publication(api, &tokens, Utc::now(), id).await {
                Ok(p) if p.is_regulatory() => summary.regulatory += 1,
                Ok(p) if p.published_at > Utc::now() => {}
                Ok(p) => {
                    pending.extend(p.translations.iter().map(|(_, id)| *id));
                    let item = p.into_news_item(&slug);
                    let event = announcement_event(&registered, &item);
                    if publish_live(sink, &company.key(), &event, &Span::none()).await {
                        summary.published += 1;
                    } else {
                        summary.failed += 1;
                    }
                }
                Err(e) => match rate_limit_pause(&e) {
                    Some(pause) if rate_limited < BACKFILL_RATE_LIMIT_RETRIES => {
                        rate_limited += 1;
                        warn!(ticker = %company.ticker, pause = ?pause,
                              "Inderes backfill rate limited, waiting");
                        tokio::time::sleep(pause).await;
                        done.remove(&id);
                        pending.push(id);
                    }
                    _ => {
                        summary.failed += 1;
                        warn!(ticker = %company.ticker, news_id = %id, error = %e,
                              "Inderes backfill: release not read");
                    }
                },
            }
        }
    }
    Ok(summary)
}

#[cfg(test)]
#[path = "live_inderes_tests.rs"]
mod tests;
