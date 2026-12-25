//! Live listener for MFN's Nordic news stream (NEX-170).
//!
//! # Unofficial endpoint
//!
//! `wss://mfn.se/all/s/nordic.json` is the WebSocket MFN's own website uses; it is
//! undocumented and may change without notice. It carries every Nordic release
//! as one JSON Feed document per message (usually one item) and has no replay.
//! The load balancer in front of it ends every connection 300 s after it was
//! opened, whatever is sent on it, so [`Listener`] opens the next connection at
//! [`Listener::rotate_after`] and lets the two overlap: normally at least one is
//! always open. The server can also close with code 3000 ("fast reconnect"), and
//! a connection is reset after 120 s without traffic, so [`Listener`] sends a
//! ping every [`Listener::ping_interval`] and drops a connection whose pings go
//! unanswered for two intervals. **Fallback:** the hourly `nordic-reports` poll reads the same
//! items from MFN's feed, so anything missed while disconnected is still
//! ingested, only later. MFN's `robots.txt` does not apply to WebSocket upgrades,
//! and the repository owner approved MFN JSON access anyway (2026-10-21).
//!
//! This first step only **logs**. It writes nothing and publishes nothing; the
//! poll stays the only writer.
//!
//! # Layout
//!
//! * [`process_message`] is pure: message in, relevant items out.
//! * [`dispose`] asks signal's database whether the poll already stored an item
//!   (the poll "cancels" the live path for it).
//! * [`Listener`] owns the connections, their keepalive, the rotation and the
//!   reconnect rules, and hands raw messages to a channel.

use super::announcement::is_announcement_class;
use super::calendar_release::parse_calendar_release;
use super::classification::classify;
use super::db::Company;
use super::events::{announcement_event, company_key, release_event, EventSink};
use super::feed::{parse_document, NewsItem};
use super::live_emit::{EmitJob, Emitter};
use super::live_insiders::{is_insider_release, InsiderJob, InsiderQueue};
use super::slack::NoticeKind;
use async_trait::async_trait;
use backon::{BackoffBuilder, ExponentialBackoff, ExponentialBuilder};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, Sink, SinkExt, Stream, StreamExt};
use metrics::{counter, gauge, histogram};
use model::generated::SpecialEvent;
use sqlx::PgPool;
use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use telemetry::trace::opentelemetry::trace::Status;
use telemetry::trace::opentelemetry::{Context as OtelContext, KeyValue};
use telemetry::trace::{span_between, span_from, OpenTelemetrySpanExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify};
use tokio::time::{sleep_until, Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::USER_AGENT;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tracing::{debug, info, info_span, warn, Instrument, Span};
use uuid::Uuid;

/// Default stream: all Nordic news.
pub const DEFAULT_WS_URL: &str = "wss://mfn.se/all/s/nordic.json";
/// Close code with which the server asks for a reconnect at once.
pub const FAST_RECONNECT_CODE: u16 = 3000;
/// No message and no ping/pong for this long means a dead connection. A second
/// guard behind the pong timeout of [`Listener::ping_interval`].
pub const DEAD_AFTER: Duration = Duration::from_secs(15 * 60);
/// How often a ping is sent to keep the connection open.
pub const PING_INTERVAL: Duration = Duration::from_secs(30);
/// The idle time after which MFN's side resets a connection.
pub const MFN_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// How long sending one ping may take.
const PING_SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// How many ping intervals a ping may stay without a pong.
const PONG_TIMEOUT_INTERVALS: u32 = 2;
/// A connection that stayed up this long resets the backoff.
pub const STABLE_AFTER: Duration = Duration::from_secs(60);
/// How many recent `news_id`s are remembered to drop duplicates.
pub const SEEN_CAPACITY: usize = 10_000;
/// How long a connection attempt may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the connection attempt of a rotation may take, so that it cannot run
/// past the end of the current connection.
const ROTATE_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Age at which the next connection is opened, before the load balancer ends the
/// current one at 300 s.
pub const ROTATE_AFTER: Duration = Duration::from_secs(270);
/// How long the old connection stays open after the next one is up.
pub const ROTATE_OVERLAP: Duration = Duration::from_secs(20);
/// Most connections open at once.
const MAX_CONNECTIONS: usize = 2;
/// How many connections in a row must end early, at ages within
/// [`EARLY_CUT_SPREAD`] of each other, before [`EarlyCuts`] reports them.
const EARLY_CUTS: usize = 3;
/// See [`EARLY_CUTS`].
const EARLY_CUT_SPREAD: Duration = Duration::from_secs(10);

// ── Registered companies ────────────────────────────────────────────────────

/// A company registered with an MFN slug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registered {
    pub ticker: String,
    pub exchange_mic: String,
    pub mfn_slug: String,
    /// Display name from the registry (`companies.name`).
    pub name: Option<String>,
}

impl Registered {
    /// As a registry row, for the shared event builders.
    pub fn as_company(&self) -> Company {
        Company {
            ticker: self.ticker.clone(),
            exchange_mic: self.exchange_mic.clone(),
            mfn_slug: Some(self.mfn_slug.clone()),
            name: self.name.clone(),
            isin: None,
        }
    }
}

/// Lookup of registered companies by MFN slug.
#[derive(Debug, Clone, Default)]
pub struct Companies {
    by_slug: HashMap<String, Registered>,
}

impl Companies {
    /// Builds the lookup.
    pub fn new(companies: Vec<Registered>) -> Self {
        Self {
            by_slug: companies
                .into_iter()
                .map(|c| (c.mfn_slug.clone(), c))
                .collect(),
        }
    }

    /// Number of registered companies.
    pub fn len(&self) -> usize {
        self.by_slug.len()
    }

    /// True if nobody is registered.
    pub fn is_empty(&self) -> bool {
        self.by_slug.is_empty()
    }

    /// The registered company that authored `item`: `author.slug`, or any entry
    /// of `author.slugs`, equals its `mfn_slug`.
    ///
    /// When the item lists tickers, the company's own `MIC:TICKER` must be among
    /// them: two MFN companies can share a name and a slug alias (Metso/Neles),
    /// and a registry row pointing at the wrong one must not claim its items.
    pub fn find(&self, item: &NewsItem) -> Option<&Registered> {
        let found = self.by_slug.get(&item.author_slug).or_else(|| {
            item.author_slugs
                .iter()
                .find_map(|s| self.by_slug.get(s.as_str()))
        })?;
        let listed = item.author_tickers.is_empty()
            || super::ingest::ticker_listed(
                &found.exchange_mic,
                &found.ticker,
                &item.author_tickers,
            );
        listed.then_some(found)
    }
}

// ── De-duplication ──────────────────────────────────────────────────────────

/// The last [`SEEN_CAPACITY`] `news_id`s, so an item that arrives twice (for
/// example around a reconnect) is handled once.
#[derive(Debug)]
pub struct SeenSet {
    ids: HashSet<Uuid>,
    order: VecDeque<Uuid>,
    capacity: usize,
}

impl SeenSet {
    /// A set remembering at most `capacity` ids.
    pub fn new(capacity: usize) -> Self {
        Self {
            ids: HashSet::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    /// Remembers `id`; true if it was not remembered before.
    pub fn insert(&mut self, id: Uuid) -> bool {
        if !self.ids.insert(id) {
            return false;
        }
        self.order.push_back(id);
        if self.order.len() > self.capacity {
            if let Some(old) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
        true
    }
}

// ── Items ───────────────────────────────────────────────────────────────────

/// The root span (`nordic_live.release`) of one item's trace. Cloned into everything
/// that carries the item on (publish tasks, the emit queue, Slack jobs); the span
/// ends, at the moment the last clone is dropped, so it covers the whole trace.
/// Two of these always compare equal, so items can still be compared in tests.
#[derive(Debug, Clone)]
pub struct ItemSpan(Span);

impl Default for ItemSpan {
    fn default() -> Self {
        ItemSpan(Span::none())
    }
}

impl PartialEq for ItemSpan {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Drop for ItemSpan {
    fn drop(&mut self) {
        self.0.in_scope(|| ());
    }
}

impl ItemSpan {
    /// The root span, to use as the explicit parent of the item's step spans.
    pub fn span(&self) -> &Span {
        &self.0
    }

    /// The OpenTelemetry context of the root span.
    pub fn context(&self) -> OtelContext {
        self.0.context()
    }

    /// Marks the root span as failed and records an `exception` event.
    pub fn fail(&self, message: &str) {
        fail_span(&self.0, message);
    }
}

pub(crate) fn fail_span(span: &Span, message: &str) {
    span.set_status(Status::error(message.to_string()));
    span.add_event(
        "exception",
        vec![KeyValue::new("exception.message", message.to_string())],
    );
}

/// A relevant item with everything the log line carries.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveItem {
    pub news_id: Uuid,
    pub ticker: String,
    pub exchange_mic: String,
    pub mfn_slug: String,
    pub publish_date: DateTime<Utc>,
    /// When the message was read from the socket.
    pub received_at: DateTime<Utc>,
    pub lang: Option<String>,
    pub tags: Vec<String>,
    pub source: Option<String>,
    /// `interim`, `annual`, or `None` for anything that is not a results release.
    pub report_kind: Option<&'static str>,
    /// `2026-Q3` or `2026`, from the classifier.
    pub fiscal_period: Option<String>,
    pub is_correction: bool,
    pub calendar_update: bool,
    /// The registry's name for the company.
    pub company_name: Option<String>,
    /// MFN's `author.name`.
    pub author_name: Option<String>,
    pub title: String,
    pub url: Option<String>,
    pub attachment_urls: Vec<String>,
    /// The event the poll would publish for this item (reports and
    /// corrections); `None` for news and calendar notices.
    pub event: Option<SpecialEvent>,
    /// The `company_announcement` event for this item (the poll's builder), or
    /// `None` for reports, corrections and calendar items.
    pub announcement: Option<SpecialEvent>,
    /// What happened to the announcement: `queued`, `dropped` or `disabled`.
    /// `None` for items that are not announcements.
    pub emit: Option<&'static str>,
    /// The release, when it is a managers' transaction of a company whose
    /// insiders come from MAR releases (see [`super::live_insiders`]); taken when
    /// it is queued.
    pub insider_release: Option<Box<NewsItem>>,
    /// What happened to the insider release: `queued`, `dropped` or `disabled`.
    /// `None` for items that are not managers' transactions.
    pub insider: Option<&'static str>,
    /// The item's trace; see [`ItemSpan`].
    pub span: ItemSpan,
    /// True for a release read from an Inderes newsroom
    /// ([`super::live_inderes`]) rather than from MFN.
    pub from_inderes: bool,
}

impl LiveItem {
    /// The Kafka key of this item's events, `ticker:exchange_mic`.
    pub fn key(&self) -> String {
        company_key(&Company {
            ticker: self.ticker.clone(),
            exchange_mic: self.exchange_mic.clone(),
            mfn_slug: None,
            name: None,
            isin: None,
        })
    }

    /// `received_at − publish_date` in milliseconds. Negative means clock skew
    /// and is kept as is.
    pub fn latency_ms(&self) -> i64 {
        (self.received_at - self.publish_date).num_milliseconds()
    }

    /// True if the item was published more than `max_age` before it was read,
    /// so it must not be posted to Slack (a catch-up after a long outage).
    pub fn is_stale(&self, max_age: Duration) -> bool {
        self.latency_ms() > i64::try_from(max_age.as_millis()).unwrap_or(i64::MAX)
    }

    /// `report_released` for results releases, `company_news` for the rest.
    pub fn event(&self) -> &'static str {
        if self.report_kind.is_some() {
            "report_released"
        } else {
            "company_news"
        }
    }

    /// True for results releases that go to Slack: not corrections, not company news.
    pub fn is_slack_candidate(&self) -> bool {
        self.report_kind.is_some() && !self.is_correction
    }

    /// The name shown in Slack: the registry name without a trailing
    /// ` (TICKER)` (the message adds the ticker itself), else MFN's author name,
    /// else the ticker.
    pub fn display_name(&self) -> String {
        let suffix = format!(" ({})", self.ticker);
        [self.company_name.as_deref(), self.author_name.as_deref()]
            .into_iter()
            .flatten()
            .map(|n| n.trim())
            .map(|n| n.strip_suffix(suffix.as_str()).unwrap_or(n).trim())
            .find(|n| !n.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.ticker.clone())
    }

    /// Logs the item once, as one structured event.
    pub fn log(&self) {
        self.log_with(None);
    }

    /// Like [`LiveItem::log`], with the `slack` field (`disabled` or `queued`)
    /// when Slack posting applies to this item.
    pub fn log_with(&self, slack: Option<&str>) {
        let tags = serde_json::to_string(&self.tags).unwrap_or_default();
        let attachments = serde_json::to_string(&self.attachment_urls).unwrap_or_default();
        info!(
            event = self.event(),
            news_id = %self.news_id,
            ticker = %self.ticker,
            exchange_mic = %self.exchange_mic,
            mfn_slug = %self.mfn_slug,
            publish_date = %self.publish_date.to_rfc3339(),
            received_at = %self.received_at.to_rfc3339(),
            latency_ms = self.latency_ms(),
            lang = self.lang.as_deref().unwrap_or(""),
            tags = %tags,
            source = self.source.as_deref().unwrap_or(""),
            report_kind = self.report_kind,
            is_correction = self.is_correction,
            calendar_update = self.calendar_update,
            title = %self.title,
            url = self.url.as_deref().unwrap_or(""),
            attachment_urls = %attachments,
            slack = slack.unwrap_or(""),
            emit = self.emit.unwrap_or(""),
            insider = self.insider.unwrap_or(""),
            "nordic-live item"
        );
    }
}

/// What one message contained.
#[derive(Debug, Default)]
pub struct Processed {
    /// Items in the message (parsed ones).
    pub items_seen: usize,
    /// New relevant items, in message order.
    pub relevant: Vec<LiveItem>,
    /// Relevant items dropped because their `news_id` was seen recently.
    pub duplicates: usize,
    /// Set when the whole message was not a usable JSON Feed document.
    pub malformed: Option<String>,
    /// One note per item that could not be parsed.
    pub bad_items: Vec<String>,
    /// The newest `publish_date` of every parsed item, registered company or
    /// not: the live watermark.
    pub newest_published: Option<DateTime<Utc>>,
}

/// Parses one WebSocket message and picks out the relevant new items. Pure
/// apart from updating `seen`. Messages with no items are fine.
pub fn process_message(
    msg: &str,
    received_at: DateTime<Utc>,
    companies: &Companies,
    seen: &mut SeenSet,
) -> Processed {
    let mut out = Processed::default();
    let doc = match parse_document(msg) {
        Ok(d) => d,
        Err(e) => {
            out.malformed = Some(e.to_string());
            return out;
        }
    };
    out.bad_items = doc.bad_items;
    pick_relevant(&mut out, doc.items, received_at, companies, seen, "socket");
    out
}

/// [`process_message`] for items that were not read from a socket message (the
/// catch-up's HTTP feed): the same filtering, de-duplication and classification.
pub fn process_items(
    items: Vec<NewsItem>,
    received_at: DateTime<Utc>,
    companies: &Companies,
    seen: &mut SeenSet,
) -> Processed {
    let mut out = Processed::default();
    pick_relevant(&mut out, items, received_at, companies, seen, "catch_up");
    out
}

fn pick_relevant(
    out: &mut Processed,
    items: Vec<NewsItem>,
    received_at: DateTime<Utc>,
    companies: &Companies,
    seen: &mut SeenSet,
    path: &'static str,
) {
    for item in items {
        out.items_seen += 1;
        out.newest_published = out.newest_published.max(Some(item.published_at));
        let Some(company) = companies.find(&item) else {
            continue;
        };
        if !seen.insert(item.news_id) {
            out.duplicates += 1;
            continue;
        }
        // The same rules as the hourly poll (NEX-166).
        let c = classify(&item);
        let event = release_event(&company.as_company(), &item, &c);
        let announcement = is_announcement_class(&c, parse_calendar_release(&item).is_some())
            .then(|| announcement_event(&company.as_company(), &item));
        let event_type = event
            .as_ref()
            .or(announcement.as_ref())
            .map(|e| e.event_type.clone())
            .unwrap_or_else(|| {
                if c.calendar_update {
                    "calendar_update".to_string()
                } else {
                    "company_news".to_string()
                }
            });
        let insider_release =
            is_insider_release(&company.exchange_mic, &item).then(|| Box::new(item.clone()));
        let span = release_span(
            &item,
            company,
            &event_type,
            c.fiscal_period.as_deref(),
            received_at,
            path,
        );
        out.relevant.push(LiveItem {
            news_id: item.news_id,
            ticker: company.ticker.clone(),
            exchange_mic: company.exchange_mic.clone(),
            mfn_slug: company.mfn_slug.clone(),
            publish_date: item.published_at,
            received_at,
            lang: item.lang,
            tags: item.tags,
            source: item.source,
            report_kind: c.report_kind.map(|k| k.as_str()),
            fiscal_period: c.fiscal_period,
            is_correction: c.is_correction,
            calendar_update: c.calendar_update,
            company_name: company.name.clone(),
            author_name: item.author_name,
            title: item.title,
            url: item.url,
            attachment_urls: item.attachment_urls,
            event,
            announcement,
            emit: None,
            insider_release,
            insider: None,
            span,
            from_inderes: false,
        });
    }
}

/// Starts the item's trace: the root span `nordic_live.release` at MFN's publish
/// instant, and its child `mfn.delivery` from then to `received_at`.
fn release_span(
    item: &NewsItem,
    company: &Registered,
    event_type: &str,
    fiscal_period: Option<&str>,
    received_at: DateTime<Utc>,
    path: &'static str,
) -> ItemSpan {
    let publish: std::time::SystemTime = item.published_at.into();
    let received: std::time::SystemTime = received_at.into();
    let mut attributes = vec![
        KeyValue::new("nexus.ticker", company.ticker.clone()),
        KeyValue::new("nexus.exchange_mic", company.exchange_mic.clone()),
        KeyValue::new("mfn.news_id", item.news_id.to_string()),
        KeyValue::new("nexus.event_type", event_type.to_string()),
        KeyValue::new("nordic_live.path", path),
        KeyValue::new(
            "nordic_live.publish_to_receive_ms",
            (received_at - item.published_at).num_milliseconds(),
        ),
    ];
    if let Some(lang) = &item.lang {
        attributes.push(KeyValue::new("nexus.lang", lang.clone()));
    }
    if let Some(period) = fiscal_period {
        attributes.push(KeyValue::new("nexus.fiscal_period", period.to_string()));
    }
    let root = span_from("nordic_live.release", publish, None, attributes);
    span_between(
        "mfn.delivery",
        publish,
        received,
        Some(&root.context()),
        [KeyValue::new("nexus.clock", "external")],
    )
    .in_scope(|| ());
    ItemSpan(root)
}

// ── The poll's "cancel" ─────────────────────────────────────────────────────

/// Answers whether the poll already stored an item.
#[async_trait]
pub trait IngestedCheck: Send + Sync {
    /// `Ok(true)` if `news_id` is stored. An error means "could not tell".
    async fn already_ingested(&self, news_id: Uuid) -> Result<bool, String>;
}

/// Looks the item up in signal's `special_events`.
pub struct SignalDb(pub PgPool);

#[async_trait]
impl IngestedCheck for SignalDb {
    async fn already_ingested(&self, news_id: Uuid) -> Result<bool, String> {
        let lookup = sqlx::query_scalar::<_, i32>(
            "SELECT 1 FROM special_events WHERE source = 'mfn' AND source_id = $1 LIMIT 1",
        )
        .bind(news_id.to_string())
        .fetch_optional(&self.0);
        match tokio::time::timeout(Duration::from_secs(5), lookup).await {
            Ok(Ok(row)) => Ok(row.is_some()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err("lookup timed out".to_string()),
        }
    }
}

/// What to do with a relevant item.
#[derive(Debug, Clone, PartialEq)]
pub enum Disposition {
    /// Not stored yet: log it.
    New(Box<LiveItem>),
    /// The poll got there first.
    AlreadyIngested(Uuid),
}

/// Applies the poll's cancel. Without a checker, or when the lookup fails, the
/// item is treated as new (logged at `warn` on failure): the live path must not
/// depend on the database being up.
pub async fn dispose(item: LiveItem, check: Option<&dyn IngestedCheck>) -> Disposition {
    let Some(check) = check else {
        item.span.0.set_attribute("nordic_live.disposition", "new");
        return Disposition::New(Box::new(item));
    };
    let step = info_span!(
        parent: item.span.span(),
        "nordic_live.ingested_check",
        nordic_live.disposition = tracing::field::Empty,
    );
    let already = async {
        match check.already_ingested(item.news_id).await {
            Ok(already) => already,
            Err(e) => {
                counter!("nordic_live_signal_check_failures_total").increment(1);
                warn!(news_id = %item.news_id, error = %e,
                      "signal database lookup failed, treating the item as new");
                false
            }
        }
    }
    .instrument(step.clone())
    .await;
    let disposition = if already { "already_ingested" } else { "new" };
    step.record("nordic_live.disposition", disposition);
    item.span
        .0
        .set_attribute("nordic_live.disposition", disposition);
    if already {
        Disposition::AlreadyIngested(item.news_id)
    } else {
        Disposition::New(Box::new(item))
    }
}

/// The Slack channel IDs of the two kinds of post. A kind without a channel is not posted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlackChannels {
    /// Where results releases go.
    pub reports: Option<String>,
    /// Where company announcements go.
    pub announcements: Option<String>,
}

impl SlackChannels {
    /// Channels from configuration; empty strings count as unset.
    pub fn new(reports: Option<String>, announcements: Option<String>) -> Self {
        let set = |c: Option<String>| c.filter(|c| !c.is_empty());
        Self {
            reports: set(reports),
            announcements: set(announcements),
        }
    }

    /// The channel for `kind`.
    pub fn for_kind(&self, kind: NoticeKind) -> Option<&str> {
        match kind {
            NoticeKind::Report => self.reports.as_deref(),
            NoticeKind::Announcement => self.announcements.as_deref(),
        }
    }
}

/// Logs a disposition: the item itself, or `already ingested by poll`.
pub fn report(d: &Disposition) {
    report_with(d, &SlackChannels::default())
}

/// [`report`] with the channels: results releases and announcements get
/// `slack = "disabled"` or `"queued"` by whether their kind has a channel; the
/// worker logs the outcome in its own `slack_post` event.
pub fn report_with(d: &Disposition, channels: &SlackChannels) {
    report_labelled(d, channels, false)
}

/// [`report_with`], where a `stale` item (too old to post, see
/// [`LiveItem::is_stale`]) is labelled `slack = "stale"` when its kind has a channel.
pub fn report_labelled(d: &Disposition, channels: &SlackChannels, stale: bool) {
    let label = |kind| {
        if channels.for_kind(kind).is_none() {
            "disabled"
        } else if stale {
            "stale"
        } else {
            "queued"
        }
    };
    match d {
        Disposition::New(item) if item.is_slack_candidate() => {
            item.log_with(Some(label(NoticeKind::Report)))
        }
        Disposition::New(item) if item.announcement.is_some() => {
            item.log_with(Some(label(NoticeKind::Announcement)))
        }
        Disposition::New(item) => item.log(),
        Disposition::AlreadyIngested(id) => info!(news_id = %id, "already ingested by poll"),
    }
}

// ── Publishing ──────────────────────────────────────────────────────────────

/// One `special.events` message for a new item, with the item's trace.
#[derive(Debug, Clone)]
pub struct Publication {
    /// Kafka key, `ticker:exchange_mic`.
    pub key: String,
    /// The event.
    pub event: SpecialEvent,
    /// The item's root span, for [`publish_live`].
    pub span: ItemSpan,
}

/// The `special.events` messages for new items, keyed like the poll's
/// (`ticker:exchange_mic`), each with its item's trace. Items the poll already
/// stored are skipped.
pub fn publications(dispositions: &[Disposition]) -> Vec<Publication> {
    dispositions
        .iter()
        .filter_map(|d| match d {
            Disposition::New(item) => item.event.clone().map(|event| Publication {
                key: item.key(),
                event,
                span: item.span.clone(),
            }),
            Disposition::AlreadyIngested(_) => None,
        })
        .collect()
}

/// The `special.events` messages for new items, keyed like the poll's
/// (`ticker:exchange_mic`). Items the poll already stored are skipped.
pub fn events_to_publish(dispositions: &[Disposition]) -> Vec<(String, SpecialEvent)> {
    publications(dispositions)
        .into_iter()
        .map(|p| (p.key, p.event))
        .collect()
}

/// Sets `nordic_live_events_published_total` to 0 for each result.
pub fn describe_publish_metrics() {
    for result in ["published", "failed"] {
        counter!("nordic_live_events_published_total", "result" => result).absolute(0);
    }
}

/// The producer span of one send to `special.events`, a child of the item's root
/// span. The sink records the partition and offset on it once the broker acknowledged.
pub fn send_span(root: &Span, destination: &str, key: &str) -> Span {
    info_span!(
        parent: root,
        "send",
        otel.name = %format!("send {destination}"),
        otel.kind = "producer",
        messaging.system = "kafka",
        messaging.destination.name = destination,
        messaging.kafka.message.key = key,
        messaging.kafka.partition = tracing::field::Empty,
        messaging.kafka.offset = tracing::field::Empty,
    )
}

/// Publishes one event to `special.events`, as a `send special.events` span under
/// `root` (the item's root span, or `Span::none()`). A failure is logged and
/// counted, not returned: the nightly poll publishes the same item again. The span
/// and `root` are marked as failed.
pub async fn publish_live(
    sink: &(dyn EventSink + Send + Sync),
    key: &str,
    event: &SpecialEvent,
    root: &Span,
) -> bool {
    let step = send_span(root, sink.destination(), key);
    match sink.send(key, event).instrument(step.clone()).await {
        Ok(()) => {
            counter!("nordic_live_events_published_total", "result" => "published").increment(1);
            info!(key, news_id = %event.source_id, event_type = %event.event_type,
                  "published to special.events");
            true
        }
        Err(e) => {
            let message = format!("{e:#}");
            fail_span(&step, &message);
            fail_span(root, &message);
            counter!("nordic_live_events_published_total", "result" => "failed").increment(1);
            warn!(key, news_id = %event.source_id, error = message,
                  "publishing to special.events failed; the poll will publish it");
            false
        }
    }
}

/// Counters for the periodic `items seen` line.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    pub seen: usize,
    pub relevant: usize,
}

impl Counters {
    /// The periodic liveness line.
    pub fn log(&self) {
        info!(
            "nordic-live: {} items seen, {} relevant",
            self.seen, self.relevant
        );
    }
}

/// Histogram buckets (seconds) for `nordic_live_pong_seconds`.
pub const PONG_BUCKETS: &[f64] = &[0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 5.0, 30.0, 60.0];

/// Parses `MFN_PING_INTERVAL`: seconds, as `30` or `30s`, above 0 and below
/// [`MFN_IDLE_TIMEOUT`].
pub fn parse_ping_interval(value: &str) -> Result<Duration, String> {
    let digits = value.strip_suffix('s').unwrap_or(value);
    digits
        .parse()
        .ok()
        .map(Duration::from_secs)
        .filter(|d| !d.is_zero() && *d < MFN_IDLE_TIMEOUT)
        .ok_or_else(|| {
            format!(
                "MFN_PING_INTERVAL must be 1s to {}s, got {value:?}",
                MFN_IDLE_TIMEOUT.as_secs() - 1
            )
        })
}

fn parse_seconds(name: &str, value: &str, min: u64, max: u64) -> Result<Duration, String> {
    value
        .strip_suffix('s')
        .unwrap_or(value)
        .parse()
        .ok()
        .filter(|secs| (min..=max).contains(secs))
        .map(Duration::from_secs)
        .ok_or_else(|| format!("{name} must be {min}s to {max}s, got {value:?}"))
}

/// Parses `MFN_ROTATE_AFTER`: seconds, as `270` or `270s`, from 60 to 280. The
/// upper bound leaves a rotation's connect attempt time to finish before the
/// load balancer's 300 s.
pub fn parse_rotate_after(value: &str) -> Result<Duration, String> {
    parse_seconds("MFN_ROTATE_AFTER", value, 60, 280)
}

/// Parses `MFN_ROTATE_OVERLAP`: seconds, as `20` or `20s`, from 1 to 60.
pub fn parse_rotate_overlap(value: &str) -> Result<Duration, String> {
    parse_seconds("MFN_ROTATE_OVERLAP", value, 1, 60)
}

/// Checks that `MFN_ROTATE_AFTER` is above `MFN_PING_INTERVAL`, so that every
/// connection is pinged before it is replaced.
pub fn check_rotate_after(rotate_after: Duration, ping_interval: Duration) -> Result<(), String> {
    if rotate_after > ping_interval {
        return Ok(());
    }
    Err(format!(
        "MFN_ROTATE_AFTER ({rotate_after:?}) must be above MFN_PING_INTERVAL ({ping_interval:?})"
    ))
}

/// Histogram buckets (seconds) for `nordic_live_release_latency_seconds`.
pub const LATENCY_BUCKETS: &[f64] = &[1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 300.0, 1800.0];

/// Registers every `nordic_live_*` series at zero so rates and alerts see them
/// before the first event. Call once after the recorder is installed.
pub fn describe_metrics() {
    for reason in ["server_close_3000", "error", "timeout", "other", "rotated"] {
        counter!("nordic_live_reconnects_total", "reason" => reason).absolute(0);
    }
    for outcome in ["handed_over", "open_failed"] {
        counter!("nordic_live_rotations_total", "outcome" => outcome).absolute(0);
    }
    for path in ["socket", "catch_up"] {
        counter!("nordic_live_duplicate_items_total", "path" => path).absolute(0);
    }
    gauge!("nordic_live_uncovered_seconds_total").set(0.0);
    for relevance in ["relevant", "other"] {
        counter!("nordic_live_items_total", "relevance" => relevance).absolute(0);
    }
    for event in ["report_released", "company_news"] {
        counter!("nordic_live_releases_total", "event" => event).absolute(0);
    }
    for name in [
        "nordic_live_messages_total",
        "nordic_live_message_parse_errors_total",
        "nordic_live_already_ingested_total",
        "nordic_live_negative_latency_total",
        "nordic_live_company_reload_failures_total",
        "nordic_live_signal_check_failures_total",
        "nordic_live_pings_sent_total",
        "nordic_live_pong_timeouts_total",
    ] {
        counter!(name).absolute(0);
    }
    let _ = histogram!("nordic_live_pong_seconds");
    gauge!("nordic_live_connected").set(0.0);
    super::classification::describe_metrics();
}

/// Counts the message's parsed items as relevant (registered company) or other.
fn record_items(p: &Processed) {
    let relevant = p.relevant.len() + p.duplicates;
    counter!("nordic_live_items_total", "relevance" => "relevant").increment(relevant as u64);
    counter!("nordic_live_items_total", "relevance" => "other")
        .increment(p.items_seen.saturating_sub(relevant) as u64);
}

/// Counts the message's (or catch-up batch's) items whose `news_id` was seen before.
fn record_duplicates(p: &Processed, path: &'static str) {
    counter!("nordic_live_duplicate_items_total", "path" => path).increment(p.duplicates as u64);
}

/// Records receive-time minus publish-time. Negative values (clock skew) are
/// clamped to 0 and counted separately.
fn record_latency(latency_ms: i64) {
    if latency_ms < 0 {
        counter!("nordic_live_negative_latency_total").increment(1);
    }
    histogram!("nordic_live_release_latency_seconds").record(latency_ms.max(0) as f64 / 1000.0);
}

/// Slack posts older than this are skipped (default `SLACK_MAX_AGE_MINUTES`).
pub const DEFAULT_SLACK_MAX_AGE: Duration = Duration::from_secs(15 * 60);

static NO_CHANNELS: SlackChannels = SlackChannels {
    reports: None,
    announcements: None,
};

/// What happens to relevant items beyond the log line.
#[derive(Clone, Copy)]
pub struct Handling<'a> {
    /// The poll's "already ingested" check, if any.
    pub check: Option<&'a dyn IngestedCheck>,
    /// The Slack channels of the two kinds of post.
    pub channels: &'a SlackChannels,
    /// Where announcements are queued for `special.events`, if emission is on.
    pub emitter: Option<&'a Emitter>,
    /// Releases and announcements older than this are never posted to Slack.
    pub slack_max_age: Duration,
    /// Where Finnish managers' transactions are queued for
    /// `insider.transactions`, if emission is on.
    pub insiders: Option<&'a InsiderQueue>,
}

impl Default for Handling<'_> {
    fn default() -> Self {
        Self {
            check: None,
            channels: &NO_CHANNELS,
            emitter: None,
            slack_max_age: DEFAULT_SLACK_MAX_AGE,
            insiders: None,
        }
    }
}

/// What handling a message or a catch-up batch produced.
pub struct Handled {
    /// Items seen and relevant.
    pub counters: Counters,
    /// One disposition per new relevant item.
    pub dispositions: Vec<Disposition>,
    /// The newest `publish_date` of any parsed item.
    pub newest_published: Option<DateTime<Utc>>,
}

/// Handles one message end to end: parse, filter, cancel-check, log. Returns
/// what happened, for the counters and for tests.
pub async fn handle_message(
    msg: &str,
    received_at: DateTime<Utc>,
    companies: &Companies,
    seen: &mut SeenSet,
    check: Option<&dyn IngestedCheck>,
) -> (Counters, Vec<Disposition>) {
    handle_message_with(
        msg,
        received_at,
        companies,
        seen,
        check,
        &SlackChannels::default(),
    )
    .await
}

/// [`handle_message`] that also tells the log lines whether Slack is on.
pub async fn handle_message_with(
    msg: &str,
    received_at: DateTime<Utc>,
    companies: &Companies,
    seen: &mut SeenSet,
    check: Option<&dyn IngestedCheck>,
    channels: &SlackChannels,
) -> (Counters, Vec<Disposition>) {
    let handling = Handling {
        check,
        channels,
        ..Handling::default()
    };
    let h = handle_message_full(msg, received_at, companies, seen, &handling).await;
    (h.counters, h.dispositions)
}

/// Handles one socket message with everything `nordic-live` does: queues each
/// item's announcement event on the emitter, and each Finnish managers'
/// transaction on the insider queue, right after parsing (before the
/// "already ingested" lookup, so neither that database nor Slack can delay or
/// suppress it), then looks up, logs and returns the dispositions.
pub async fn handle_message_full(
    msg: &str,
    received_at: DateTime<Utc>,
    companies: &Companies,
    seen: &mut SeenSet,
    h: &Handling<'_>,
) -> Handled {
    let parse_started = std::time::SystemTime::now();
    let processed = process_message(msg, received_at, companies, seen);
    trace_parse(&processed, parse_started);
    counter!("nordic_live_messages_total").increment(1);
    gauge!("nordic_live_last_message_timestamp_seconds")
        .set(received_at.timestamp_millis() as f64 / 1000.0);
    if processed.malformed.is_some() {
        counter!("nordic_live_message_parse_errors_total").increment(1);
    }
    if let Some(why) = &processed.malformed {
        let head: String = msg.chars().take(300).collect();
        warn!(error = %why, message = %head, "malformed nordic-live message, skipped");
    }
    for why in &processed.bad_items {
        let head: String = msg.chars().take(300).collect();
        warn!(error = %why, message = %head, "unusable item in nordic-live message, skipped");
    }
    record_items(&processed);
    record_duplicates(&processed, "socket");
    dispatch(processed, h, true).await
}

/// Handles items fetched by the catch-up through exactly the path of a socket
/// message (filter, de-duplicate, classify, emit, look up, log). `items` must
/// be oldest first so a company's events stay in order on Kafka. Their
/// receive-to-publish gap is not a release latency, so it is not recorded.
pub async fn handle_catchup_items(
    items: Vec<NewsItem>,
    received_at: DateTime<Utc>,
    companies: &Companies,
    seen: &mut SeenSet,
    h: &Handling<'_>,
) -> Handled {
    let parse_started = std::time::SystemTime::now();
    let processed = process_items(items, received_at, companies, seen);
    trace_parse(&processed, parse_started);
    record_duplicates(&processed, "catch_up");
    dispatch(processed, h, false).await
}

/// Handles releases read from a company's Inderes newsroom
/// ([`super::live_inderes`]) through the announcement path of a socket message:
/// each is always a `company_announcement` (never a report, correction or
/// calendar release, whatever its title says), de-duplicated against the
/// socket and the catch-up by id, queued on the emitter, looked up, logged and
/// returned for Slack. Its trace starts at Inderes's `publishedAt`. `items` must
/// be oldest first.
pub async fn handle_inderes_items(
    items: Vec<NewsItem>,
    received_at: DateTime<Utc>,
    company: &Registered,
    seen: &mut SeenSet,
    h: &Handling<'_>,
) -> Handled {
    let mut processed = Processed::default();
    for item in items {
        processed.items_seen += 1;
        if !seen.insert(item.news_id) {
            processed.duplicates += 1;
            super::live_inderes::count_item("duplicate");
            continue;
        }
        super::live_inderes::count_item("published");
        let announcement = announcement_event(&company.as_company(), &item);
        let span = release_span(
            &item,
            company,
            &announcement.event_type,
            None,
            received_at,
            "inderes",
        );
        processed.relevant.push(LiveItem {
            news_id: item.news_id,
            ticker: company.ticker.clone(),
            exchange_mic: company.exchange_mic.clone(),
            mfn_slug: company.mfn_slug.clone(),
            publish_date: item.published_at,
            received_at,
            lang: item.lang,
            tags: item.tags,
            source: item.source,
            report_kind: None,
            fiscal_period: None,
            is_correction: false,
            calendar_update: false,
            company_name: company.name.clone(),
            author_name: item.author_name,
            title: item.title,
            url: item.url,
            attachment_urls: item.attachment_urls,
            event: None,
            announcement: Some(announcement),
            emit: None,
            insider_release: None,
            insider: None,
            span,
            from_inderes: true,
        });
    }
    dispatch(processed, h, false).await
}

/// Records the parsing and classification of one message (or catch-up batch) as
/// `nordic_live.parse`, a child of the **first relevant item's** trace with
/// `nordic_live.items_in_message`. Parsing is shared work, so only that one trace
/// gets it; a message without relevant items gets no span at all.
fn trace_parse(processed: &Processed, started: std::time::SystemTime) {
    let Some(first) = processed.relevant.first() else {
        return;
    };
    span_between(
        "nordic_live.parse",
        started,
        std::time::SystemTime::now(),
        Some(&first.span.context()),
        [KeyValue::new(
            "nordic_live.items_in_message",
            i64::try_from(processed.items_seen).unwrap_or(i64::MAX),
        )],
    )
    .in_scope(|| ());
}

async fn dispatch(mut processed: Processed, h: &Handling<'_>, from_socket: bool) -> Handled {
    for item in &mut processed.relevant {
        if let Some(event) = item.announcement.clone() {
            item.emit = Some(match h.emitter {
                Some(e) => {
                    let mut job =
                        EmitJob::new(item.key(), event, item.received_at, item.span.clone());
                    if item.from_inderes {
                        job.inderes_published_at = Some(item.publish_date);
                    }
                    e.offer(job)
                }
                None => "disabled",
            });
        }
        if let Some(release) = item.insider_release.take() {
            item.insider = Some(match h.insiders {
                Some(q) => q.offer(InsiderJob::new(
                    Company {
                        ticker: item.ticker.clone(),
                        exchange_mic: item.exchange_mic.clone(),
                        mfn_slug: Some(item.mfn_slug.clone()),
                        name: item.company_name.clone(),
                        isin: None,
                    },
                    *release,
                    item.received_at,
                    item.span.clone(),
                )),
                None => "disabled",
            });
        }
    }
    let counters = Counters {
        seen: processed.items_seen,
        relevant: processed.relevant.len() + processed.duplicates,
    };
    if !from_socket {
        counter!("nordic_live_catchup_items_total").increment(processed.relevant.len() as u64);
    }
    let newest_published = processed.newest_published;
    let mut dispositions = Vec::new();
    for item in processed.relevant {
        if from_socket {
            record_latency(item.latency_ms());
        }
        let stale = item.is_stale(h.slack_max_age);
        let d = dispose(item, h.check).await;
        match &d {
            Disposition::New(item) => {
                counter!("nordic_live_releases_total", "event" => item.event()).increment(1)
            }
            Disposition::AlreadyIngested(_) => {
                counter!("nordic_live_already_ingested_total").increment(1)
            }
        }
        report_labelled(&d, h.channels, stale);
        dispositions.push(d);
    }
    Handled {
        counters,
        dispositions,
        newest_published,
    }
}

// ── Connection ──────────────────────────────────────────────────────────────

/// Reconnect delay: 10 ms, doubling, jittered. backon adds the jitter after
/// the cap (each wait is `d + d × rand[0,1)`), so the cap is 15 s and the
/// longest wait stays under the 30 s MFN's own site uses.
pub const fn reconnect_backoff() -> ExponentialBuilder {
    ExponentialBuilder::new()
        .with_min_delay(Duration::from_millis(10))
        .with_factor(2.0)
        .with_max_delay(Duration::from_secs(15))
        .without_max_times()
        .with_jitter()
}

/// A message read from the socket.
#[derive(Debug, Clone)]
pub struct Received {
    pub text: String,
    pub received_at: DateTime<Utc>,
}

/// What happened to the connections; the catch-up runs on
/// [`ConnEvent::Connected`], the rest is mainly for tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnEvent {
    /// A connection came up while none was open: at startup or after a gap.
    Connected,
    /// The next connection came up while the current one was still open: no gap.
    Rotated,
    /// Sent after [`ConnEvent::Connected`] when a gap ended, with its length.
    Uncovered(Duration),
    /// The only connection was closed with code 3000: reconnecting at once.
    FastReconnect,
    /// The only connection was lost, or connecting failed while none was open:
    /// waiting `delay` before reconnecting (zero if an attempt is already running).
    Backoff { reason: String, delay: Duration },
    /// Nothing heard for [`Listener::dead_after`].
    Dead,
}

/// Why a session failed, as the `reason` label of `nordic_live_reconnects_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailKind {
    Error,
    Timeout,
    Other,
}

impl FailKind {
    fn label(self) -> &'static str {
        match self {
            FailKind::Error => "error",
            FailKind::Timeout => "timeout",
            FailKind::Other => "other",
        }
    }
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

enum SessionEnd {
    FastReconnect,
    Failed(FailKind, String),
    /// Closed by us at the end of a rotation's overlap.
    Retired,
    ReceiverGone,
}

/// What the supervisor tells a running session.
#[derive(Default)]
struct Link {
    /// The next connection is up, so the end of this one is expected.
    superseded: AtomicBool,
    /// Asks the session to close its connection.
    retire: Notify,
}

impl Link {
    fn is_superseded(&self) -> bool {
        self.superseded.load(Ordering::Relaxed)
    }
}

/// The supervisor's record of one open connection.
struct Conn {
    id: u64,
    up_since: Instant,
    link: Arc<Link>,
    /// Reached [`Listener::rotate_after`], so its replacement was started.
    rotating: bool,
    /// Told to close; no longer counted as open.
    closing: bool,
}

/// Notices when connections end at about the same age before
/// [`Listener::rotate_after`], that is when MFN's limit became shorter.
#[derive(Debug, Default)]
struct EarlyCuts {
    ages: VecDeque<Duration>,
    reported: bool,
}

impl EarlyCuts {
    /// A connection reached the rotation age: the setting still fits.
    fn reached(&mut self) {
        *self = Self::default();
    }

    /// A connection ended at `age`, before the rotation age. True when this
    /// should be logged: once until [`EarlyCuts::reached`].
    fn cut(&mut self, age: Duration) -> bool {
        self.ages.push_back(age);
        if self.ages.len() > EARLY_CUTS {
            self.ages.pop_front();
        }
        let spread = self
            .ages
            .iter()
            .max()
            .zip(self.ages.iter().min())
            .map(|(max, min)| *max - *min);
        let report = !self.reported
            && self.ages.len() == EARLY_CUTS
            && spread.is_some_and(|s| s <= EARLY_CUT_SPREAD);
        self.reported |= report;
        report
    }

    /// The server asked for a reconnect: not a cut, so the row is broken.
    fn asked_to_reconnect(&mut self) {
        self.ages.clear();
    }
}

/// Keeps a WebSocket connection to MFN open and forwards its text messages. The
/// next connection is opened before the load balancer ends the current one.
pub struct Listener {
    pub url: String,
    pub user_agent: String,
    /// See [`DEAD_AFTER`].
    pub dead_after: Duration,
    /// See [`STABLE_AFTER`].
    pub stable_after: Duration,
    /// See [`PING_INTERVAL`]. Must not be zero.
    pub ping_interval: Duration,
    /// See [`ROTATE_AFTER`].
    pub rotate_after: Duration,
    /// See [`ROTATE_OVERLAP`].
    pub rotate_overlap: Duration,
    /// Delays between reconnects; tests seed its jitter.
    pub reconnect: ExponentialBuilder,
    /// Connection events, if someone wants them.
    pub events: Option<mpsc::UnboundedSender<ConnEvent>>,
}

/// The state of [`Listener::run`]: which connections are open and what happens next.
struct Supervisor<'a> {
    listener: &'a Listener,
    /// At most [`MAX_CONNECTIONS`], oldest first.
    conns: Vec<Conn>,
    next_id: u64,
    backoff: ExponentialBackoff,
    /// When to start the next connection attempt.
    connect_at: Option<Instant>,
    /// When to close the older of two connections.
    retire_at: Option<Instant>,
    /// Since when no connection has been open; `None` before the first one.
    gap_since: Option<Instant>,
    early_cuts: EarlyCuts,
}

impl<'a> Supervisor<'a> {
    fn new(listener: &'a Listener) -> Self {
        Self {
            listener,
            conns: Vec::new(),
            next_id: 0,
            backoff: listener.reconnect.build(),
            connect_at: Some(Instant::now()),
            retire_at: None,
            gap_since: None,
            early_cuts: EarlyCuts::default(),
        }
    }

    /// Connections that are open and not being closed by us.
    fn open(&self) -> usize {
        self.conns.iter().filter(|c| !c.closing).count()
    }

    fn set_gauge(&self) {
        gauge!("nordic_live_connected").set(self.open() as f64);
    }

    fn next_delay(&mut self) -> Duration {
        self.backoff.next().unwrap_or(Duration::from_secs(30))
    }

    /// When the only open connection is due to be replaced.
    fn rotate_at(&self) -> Option<Instant> {
        match self.conns.as_slice() {
            [conn] if !conn.closing && !conn.rotating => {
                Some(conn.up_since + self.listener.rotate_after)
            }
            _ => None,
        }
    }

    /// The next instant at which [`Supervisor::on_timer`] or a connection
    /// attempt has something to do.
    fn wake_at(&self, connecting: bool) -> Option<Instant> {
        let connect_at = self
            .connect_at
            .filter(|_| !connecting && self.conns.len() < MAX_CONNECTIONS);
        [connect_at, self.retire_at, self.rotate_at()]
            .into_iter()
            .flatten()
            .min()
    }

    /// Closes the old connection and starts a rotation when they are due.
    fn on_timer(&mut self, now: Instant) {
        if self.retire_at.is_some_and(|at| at <= now) {
            self.retire_at = None;
            for conn in self.conns.iter_mut().filter(|c| c.link.is_superseded()) {
                conn.closing = true;
                conn.link.retire.notify_one();
            }
            self.set_gauge();
        }
        if self.rotate_at().is_some_and(|at| at <= now) {
            self.early_cuts.reached();
            for conn in &mut self.conns {
                conn.rotating = true;
                if now - conn.up_since >= self.listener.stable_after {
                    self.backoff = self.listener.reconnect.build();
                }
            }
            self.connect_at = Some(now);
        }
    }

    /// True, once, when a connection attempt is due and there is room for it.
    fn take_connect(&mut self, now: Instant) -> bool {
        let due = self.conns.len() < MAX_CONNECTIONS && self.connect_at.is_some_and(|at| at <= now);
        if due {
            self.connect_at = None;
        }
        due
    }

    /// Records a new connection and returns its id and link.
    fn connected(&mut self, up_since: Instant) -> (u64, Arc<Link>) {
        let id = self.next_id;
        self.next_id += 1;
        if self.open() > 0 {
            for conn in self.conns.iter().filter(|c| !c.closing) {
                conn.link.superseded.store(true, Ordering::Relaxed);
            }
            self.retire_at = Some(up_since + self.listener.rotate_overlap);
            counter!("nordic_live_rotations_total", "outcome" => "handed_over").increment(1);
            info!(url = %self.listener.url, "connected to MFN, replacing the current connection");
            self.listener.emit(ConnEvent::Rotated);
        } else {
            info!(url = %self.listener.url, "connected to MFN");
            self.listener.emit(ConnEvent::Connected);
            if let Some(since) = self.gap_since.take() {
                let gap = up_since.saturating_duration_since(since);
                gauge!("nordic_live_uncovered_seconds_total").increment(gap.as_secs_f64());
                self.listener.emit(ConnEvent::Uncovered(gap));
            }
        }
        let link = Arc::new(Link::default());
        self.conns.push(Conn {
            id,
            up_since,
            link: link.clone(),
            rotating: false,
            closing: false,
        });
        self.set_gauge();
        (id, link)
    }

    fn connect_failed(&mut self, rotation: bool, kind: FailKind, reason: String) {
        if rotation {
            counter!("nordic_live_rotations_total", "outcome" => "open_failed").increment(1);
        }
        if self.open() == 0 {
            return self.lost(kind, reason, false);
        }
        let delay = self.next_delay();
        info!(%reason, ?delay, "opening the next MFN connection failed, keeping the current one");
        self.connect_at = Some(Instant::now() + delay);
    }

    /// No connection is open: reconnect after the backoff, unless an attempt is
    /// already running.
    fn lost(&mut self, kind: FailKind, reason: String, connecting: bool) {
        counter!("nordic_live_reconnects_total", "reason" => kind.label()).increment(1);
        let delay = if connecting {
            Duration::ZERO
        } else {
            self.next_delay()
        };
        warn!(%reason, ?delay, "MFN connection lost, backing off");
        self.listener.emit(ConnEvent::Backoff { reason, delay });
        self.connect_at = (!connecting).then(|| Instant::now() + delay);
    }

    /// Handles the end of connection `id`.
    fn ended(&mut self, id: u64, end: SessionEnd, connecting: bool) {
        let Some(at) = self.conns.iter().position(|c| c.id == id) else {
            return;
        };
        let conn = self.conns.remove(at);
        self.set_gauge();
        let now = Instant::now();
        let age = now - conn.up_since;
        if age >= self.listener.stable_after {
            self.backoff = self.listener.reconnect.build();
        }
        if age >= self.listener.rotate_after {
            self.early_cuts.reached();
        } else if matches!(end, SessionEnd::FastReconnect) {
            self.early_cuts.asked_to_reconnect();
        } else if self.early_cuts.cut(age) {
            warn!(
                ?age,
                rotate_after = ?self.listener.rotate_after,
                "MFN ended {EARLY_CUTS} connections in a row at about this age, before MFN_ROTATE_AFTER; lower it"
            );
        }
        if conn.link.is_superseded() {
            counter!("nordic_live_reconnects_total", "reason" => "rotated").increment(1);
            debug!(?age, "the replaced MFN connection ended");
            self.retire_at = None;
            return;
        }
        if self.open() > 0 {
            self.lost_beside_another(end, age);
            return;
        }
        self.gap_since = Some(now);
        match end {
            SessionEnd::FastReconnect => {
                counter!("nordic_live_reconnects_total", "reason" => "server_close_3000")
                    .increment(1);
                debug!("MFN closed the connection with 3000, reconnecting");
                self.listener.emit(ConnEvent::FastReconnect);
                self.connect_at = (!connecting).then_some(now);
            }
            SessionEnd::Failed(kind, reason) => self.lost(kind, reason, connecting),
            SessionEnd::Retired | SessionEnd::ReceiverGone => {}
        }
    }

    /// The newer connection ended while the older one is still open: the older
    /// one is kept and gets a new replacement after the backoff, also when the
    /// server asked for a reconnect at once, since nothing is uncovered meanwhile.
    fn lost_beside_another(&mut self, end: SessionEnd, age: Duration) {
        self.retire_at = None;
        for conn in self.conns.iter().filter(|c| !c.closing) {
            conn.link.superseded.store(false, Ordering::Relaxed);
        }
        let (label, reason) = match end {
            SessionEnd::Failed(kind, reason) => (kind.label(), reason),
            _ => ("server_close_3000", "closed with 3000".to_string()),
        };
        let delay = self.next_delay();
        counter!("nordic_live_reconnects_total", "reason" => label).increment(1);
        info!(%reason, ?age, ?delay, "the new MFN connection was lost, keeping the older one");
        self.connect_at = Some(Instant::now() + delay);
    }
}

impl Listener {
    /// A listener for `url` with the production timings.
    pub fn new(url: impl Into<String>, user_agent: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            user_agent: user_agent.into(),
            dead_after: DEAD_AFTER,
            stable_after: STABLE_AFTER,
            ping_interval: PING_INTERVAL,
            rotate_after: ROTATE_AFTER,
            rotate_overlap: ROTATE_OVERLAP,
            reconnect: reconnect_backoff(),
            events: None,
        }
    }

    fn emit(&self, e: ConnEvent) {
        if let Some(tx) = &self.events {
            let _ = tx.send(e);
        }
    }

    /// Runs until `tx` is closed. Never returns because of network trouble.
    ///
    /// Supervises at most two connections, which all send to `tx`: at
    /// [`Listener::rotate_after`] the next one is opened while the current one
    /// keeps reading, and the old one is closed [`Listener::rotate_overlap`]
    /// after the new one is up, unless it ended before.
    pub async fn run(&self, tx: mpsc::Sender<Received>) {
        let mut supervisor = Supervisor::new(self);
        let mut sessions = FuturesUnordered::new();
        let mut connecting: Option<BoxFuture<'_, _>> = None;
        let mut rotation = false;
        loop {
            let now = Instant::now();
            supervisor.on_timer(now);
            if connecting.is_none() && supervisor.take_connect(now) {
                rotation = supervisor.open() > 0;
                let timeout = if rotation {
                    ROTATE_CONNECT_TIMEOUT
                } else {
                    CONNECT_TIMEOUT
                };
                connecting = Some(self.connect(timeout).boxed());
            }
            let wake_at = supervisor.wake_at(connecting.is_some());
            tokio::select! {
                biased;
                _ = tx.closed() => return,
                opened = async {
                    match connecting.as_mut() {
                        Some(attempt) => attempt.await,
                        None => std::future::pending().await,
                    }
                } => {
                    connecting = None;
                    match opened {
                        Ok((ws, up_since)) => {
                            let (id, link) = supervisor.connected(up_since);
                            sessions.push(self.session(id, ws, up_since, link, &tx));
                        }
                        Err((kind, reason)) => supervisor.connect_failed(rotation, kind, reason),
                    }
                }
                Some((id, end)) = sessions.next() => {
                    if matches!(end, SessionEnd::ReceiverGone) {
                        return;
                    }
                    supervisor.ended(id, end, connecting.is_some());
                }
                _ = sleep_until(wake_at.unwrap_or(now)), if wake_at.is_some() => {}
            }
        }
    }

    /// Opens a connection; returns it with the instant it was upgraded.
    async fn connect(&self, timeout: Duration) -> Result<(Ws, Instant), (FailKind, String)> {
        let mut request = self
            .url
            .as_str()
            .into_client_request()
            .map_err(|e| (FailKind::Error, format!("bad url: {e}")))?;
        if let Ok(ua) = self.user_agent.parse() {
            request.headers_mut().insert(USER_AGENT, ua);
        }
        let connect = tokio_tungstenite::connect_async(request);
        match tokio::time::timeout(timeout, connect).await {
            Ok(Ok((ws, _))) => Ok((ws, Instant::now())),
            Ok(Err(e)) => Err((FailKind::Error, format!("connect failed: {e}"))),
            Err(_) => Err((FailKind::Timeout, "connect timed out".to_string())),
        }
    }

    /// Reads and pings connection `id` until it ends or is retired. A message
    /// still waiting for room in the channel is delivered before the connection
    /// is closed: with another one open no catch-up would bring it back.
    async fn session(
        &self,
        id: u64,
        ws: Ws,
        up_since: Instant,
        link: Arc<Link>,
        tx: &mpsc::Sender<Received>,
    ) -> (u64, SessionEnd) {
        let keepalive = Keepalive::new(up_since);
        let (mut sink, mut stream) = ws.split();
        let mut read = pin!(self.read(&mut stream, tx, &keepalive, &link));
        // Two futures, so that a slow ping send never delays reading and a full
        // channel never delays pinging.
        let end = tokio::select! {
            biased;
            end = &mut read => return (id, end),
            end = self.ping(&mut sink, &keepalive, &link) => end,
            _ = link.retire.notified() => SessionEnd::Retired,
        };
        let handing_over = {
            let mut state = keepalive.state();
            state.stopping = true;
            state.handing_over
        };
        if handing_over && matches!(read.await, SessionEnd::ReceiverGone) {
            return (id, SessionEnd::ReceiverGone);
        }
        if matches!(end, SessionEnd::Retired) {
            let close = sink.send(Message::Close(None));
            let _ = tokio::time::timeout(PING_SEND_TIMEOUT, close).await;
        }
        (id, end)
    }

    /// Forwards text messages and notes pongs until the connection ends or, once
    /// the session is stopping, until nothing more can be read at once.
    async fn read<S>(
        &self,
        stream: &mut S,
        tx: &mpsc::Sender<Received>,
        keepalive: &Keepalive,
        link: &Link,
    ) -> SessionEnd
    where
        S: Stream<Item = Result<Message, WsError>> + Unpin,
    {
        loop {
            // Any frame, including ping and pong, shows the peer is alive.
            let stopping = keepalive.state().stopping;
            let wait = if stopping {
                Duration::ZERO
            } else {
                self.dead_after
            };
            let next = match tokio::time::timeout(wait, stream.next()).await {
                Ok(n) => n,
                Err(_) if stopping => return SessionEnd::Retired,
                Err(_) => {
                    if link.is_superseded() {
                        debug!(silent_for = ?self.dead_after, "no message or ping from MFN, dropping the replaced connection");
                    } else {
                        warn!(silent_for = ?self.dead_after, "no message or ping from MFN, dropping the connection");
                    }
                    self.emit(ConnEvent::Dead);
                    return SessionEnd::Failed(
                        FailKind::Timeout,
                        "no message or ping/pong".to_string(),
                    );
                }
            };
            match next {
                None => {
                    return SessionEnd::Failed(FailKind::Error, "stream ended".to_string());
                }
                Some(Err(e)) => return SessionEnd::Failed(FailKind::Error, e.to_string()),
                Some(Ok(Message::Text(text))) => {
                    let received = Received {
                        text: text.to_string(),
                        received_at: Utc::now(),
                    };
                    keepalive.state().handing_over = true;
                    let sent = tx.send(received).await;
                    keepalive.handed_over();
                    if sent.is_err() {
                        return SessionEnd::ReceiverGone;
                    }
                }
                Some(Ok(Message::Pong(payload))) => keepalive.pong(&payload),
                Some(Ok(Message::Close(frame))) => {
                    return match frame {
                        Some(f) if u16::from(f.code) == FAST_RECONNECT_CODE => {
                            SessionEnd::FastReconnect
                        }
                        other => SessionEnd::Failed(
                            FailKind::Other,
                            format!("closed by server: {other:?}"),
                        ),
                    };
                }
                // Ping, binary and raw frames: tungstenite answers pings itself.
                Some(Ok(_)) => {}
            }
        }
    }

    /// Pings every [`Listener::ping_interval`]. Returns only when a ping cannot
    /// be sent or its pong does not come.
    async fn ping<S>(&self, sink: &mut S, keepalive: &Keepalive, link: &Link) -> SessionEnd
    where
        S: Sink<Message, Error = WsError> + Unpin,
    {
        let mut ticks = tokio::time::interval_at(
            keepalive.connected_at + self.ping_interval,
            self.ping_interval,
        );
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let timeout = self.ping_interval * PONG_TIMEOUT_INTERVALS;
        loop {
            let deadline = keepalive.state().deadline(timeout);
            tokio::select! {
                _ = ticks.tick() => {
                    let payload = keepalive.ping();
                    let send = sink.send(Message::Ping(payload));
                    match tokio::time::timeout(PING_SEND_TIMEOUT, send).await {
                        Ok(Ok(())) => counter!("nordic_live_pings_sent_total").increment(1),
                        Ok(Err(e)) => {
                            return SessionEnd::Failed(
                                FailKind::Error,
                                format!("sending a ping failed: {e}"),
                            )
                        }
                        Err(_) => {
                            return SessionEnd::Failed(
                                FailKind::Error,
                                "sending a ping timed out".to_string(),
                            )
                        }
                    }
                }
                _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    let since_last_pong = {
                        let state = keepalive.state();
                        state
                            .deadline(timeout)
                            .filter(|d| *d <= Instant::now())
                            .map(|_| state.last_pong.elapsed())
                    };
                    if let Some(since_last_pong) = since_last_pong {
                        if link.is_superseded() {
                            debug!(?since_last_pong, "no pong from MFN, dropping the replaced connection");
                        } else {
                            warn!(?since_last_pong, "no pong from MFN, dropping the connection");
                        }
                        counter!("nordic_live_pong_timeouts_total").increment(1);
                        return SessionEnd::Failed(FailKind::Timeout, "no pong".to_string());
                    }
                }
            }
        }
    }
}

/// What the two halves of a session know about the pings.
struct Keepalive {
    connected_at: Instant,
    state: Mutex<PingState>,
}

struct PingState {
    /// When the oldest ping without a pong was sent.
    unanswered_since: Option<Instant>,
    /// The connect time until the first pong.
    last_pong: Instant,
    /// The reader is waiting for room in the channel, so a pong may be unread.
    handing_over: bool,
    /// The session is ending: the reader stops once it would have to wait.
    stopping: bool,
}

impl PingState {
    fn deadline(&self, timeout: Duration) -> Option<Instant> {
        self.unanswered_since
            .filter(|_| !self.handing_over)
            .map(|since| since + timeout)
    }
}

impl Keepalive {
    fn new(connected_at: Instant) -> Self {
        Self {
            connected_at,
            state: Mutex::new(PingState {
                unanswered_since: None,
                last_pong: connected_at,
                handing_over: false,
                stopping: false,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, PingState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes a ping and returns its payload: the send time, echoed by the pong.
    fn ping(&self) -> Vec<u8> {
        let now = Instant::now();
        self.state().unanswered_since.get_or_insert(now);
        let nanos = u64::try_from((now - self.connected_at).as_nanos()).unwrap_or(u64::MAX);
        nanos.to_be_bytes().to_vec()
    }

    fn pong(&self, payload: &[u8]) {
        let now = Instant::now();
        {
            let mut state = self.state();
            state.unanswered_since = None;
            state.last_pong = now;
        }
        let round_trip = <[u8; 8]>::try_from(payload).ok().and_then(|bytes| {
            let sent = Duration::from_nanos(u64::from_be_bytes(bytes));
            (now - self.connected_at).checked_sub(sent)
        });
        if let Some(round_trip) = round_trip {
            histogram!("nordic_live_pong_seconds").record(round_trip.as_secs_f64());
        }
    }

    /// Gives an unanswered ping its full time again: its pong could not be read.
    fn handed_over(&self) {
        let mut state = self.state();
        state.handing_over = false;
        if let Some(since) = &mut state.unanswered_since {
            *since = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const GOMSPACE: &str = include_str!("../../tests/fixtures/mfn_ws_gomspace_report.json");
    const VOLVO: &str = include_str!("../../tests/fixtures/mfn_ws_volvo_report.json");

    #[test]
    fn a_ping_interval_is_above_zero_and_below_mfns_idle_timeout() {
        for bad in ["0s", "0", "120s", "121", "", "s", "30ms", "-1"] {
            let error = parse_ping_interval(bad).unwrap_err();
            assert!(error.contains("MFN_PING_INTERVAL"), "{error}");
        }
        assert_eq!(parse_ping_interval("119s"), Ok(Duration::from_secs(119)));
        assert_eq!(parse_ping_interval("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_ping_interval("30"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_ping_interval("30s"), Ok(PING_INTERVAL));
    }

    #[test]
    fn the_rotation_settings_are_bounded() {
        for bad in ["59", "281s", "0", "", "s", "270ms", "-1", "270 s"] {
            let error = parse_rotate_after(bad).unwrap_err();
            assert!(error.contains("MFN_ROTATE_AFTER"), "{error}");
        }
        assert_eq!(parse_rotate_after("60"), Ok(Duration::from_secs(60)));
        assert_eq!(parse_rotate_after("280s"), Ok(Duration::from_secs(280)));
        assert_eq!(parse_rotate_after("270"), Ok(ROTATE_AFTER));
        for bad in ["0", "0s", "61", "61s", "", "1ms", "-1"] {
            let error = parse_rotate_overlap(bad).unwrap_err();
            assert!(error.contains("MFN_ROTATE_OVERLAP"), "{error}");
        }
        assert_eq!(parse_rotate_overlap("1"), Ok(Duration::from_secs(1)));
        assert_eq!(parse_rotate_overlap("60s"), Ok(Duration::from_secs(60)));
        assert_eq!(parse_rotate_overlap("20s"), Ok(ROTATE_OVERLAP));
        assert!(ROTATE_CONNECT_TIMEOUT + Duration::from_secs(280) < Duration::from_secs(300));
    }

    #[test]
    fn a_connection_is_pinged_before_it_is_replaced() {
        let secs = Duration::from_secs;
        assert_eq!(check_rotate_after(ROTATE_AFTER, PING_INTERVAL), Ok(()));
        assert_eq!(check_rotate_after(secs(91), secs(90)), Ok(()));
        for rotate_after in [89, 90] {
            let error = check_rotate_after(secs(rotate_after), secs(90)).unwrap_err();
            assert!(error.contains("MFN_PING_INTERVAL"), "{error}");
        }
    }

    #[test]
    fn early_cuts_are_reported_once_until_a_connection_lives_long_enough() {
        let secs = Duration::from_secs;
        let mut cuts = EarlyCuts::default();
        assert!(!cuts.cut(secs(100)));
        assert!(!cuts.cut(secs(120)));
        assert!(!cuts.cut(secs(121)), "the three are 21 s apart");
        assert!(cuts.cut(secs(130)));
        assert!(!cuts.cut(secs(125)), "reported already");
        cuts.reached();
        assert!(!cuts.cut(secs(200)));
        assert!(!cuts.cut(secs(200)));
        cuts.asked_to_reconnect();
        assert!(!cuts.cut(secs(200)), "a 3000 close breaks the row");
        assert!(!cuts.cut(secs(200)));
        assert!(cuts.cut(secs(200)));
    }

    fn companies() -> Companies {
        Companies::new(vec![Registered {
            ticker: "GOMX".into(),
            exchange_mic: "FNSE".into(),
            mfn_slug: "gomspace-group".into(),
            name: None,
        }])
    }

    fn at(secs_after: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 8, 26, 6, 0, 0).unwrap() + chrono::Duration::seconds(secs_after)
    }

    #[test]
    fn finnish_tickers_match_and_a_namesake_entity_is_refused() {
        let companies = Companies::new(vec![
            Registered {
                ticker: "METSO".into(),
                exchange_mic: "XHEL".into(),
                mfn_slug: "metso-2".into(),
                name: None,
            },
            Registered {
                ticker: "WRONG".into(),
                exchange_mic: "XHEL".into(),
                // A misconfigured row on the old Metso / Neles slug.
                mfn_slug: "metso".into(),
                name: None,
            },
        ]);
        let item = |slug: &str, slugs: &[&str], tickers: &[&str]| NewsItem {
            news_id: Uuid::nil(),
            url: None,
            lang: Some("en".into()),
            tags: vec![],
            title: "t".into(),
            published_at: Utc::now(),
            author_slug: slug.into(),
            author_name: None,
            author_slugs: slugs.iter().map(|s| s.to_string()).collect(),
            author_tickers: tickers.iter().map(|s| s.to_string()).collect(),
            author_isins: vec![],
            source: None,
            attachment_urls: vec![],
            text: None,
        };
        let metso = item(
            "metso-2",
            &["metso-2", "metso-outotec", "outotec"],
            &["XHEL:METSO", "XLON:0MGI"],
        );
        assert_eq!(
            companies.find(&metso).map(|c| c.ticker.as_str()),
            Some("METSO")
        );
        // The Neles entity answers to the slug `metso` but lists XHEL:NELES.
        let neles = item(
            "neles",
            &["metso", "metso-corporation", "neles"],
            &["XHEL:NELES"],
        );
        assert!(companies.find(&neles).is_none());
        // First North Finland items match on their own MIC.
        let fnfi = Companies::new(vec![Registered {
            ticker: "ABC".into(),
            exchange_mic: "FNFI".into(),
            mfn_slug: "abc".into(),
            name: None,
        }]);
        assert!(fnfi.find(&item("abc", &["abc"], &["FNFI:ABC"])).is_some());
        assert!(fnfi.find(&item("abc", &["abc"], &["XHEL:ABC"])).is_none());
        // A WebSocket item without tickers is matched by slug alone, as before.
        assert!(fnfi.find(&item("abc", &["abc"], &[])).is_some());
    }

    /// The GomSpace fixture rewritten as business news (no report tags).
    fn as_news(msg: &str) -> String {
        let mut doc: serde_json::Value = serde_json::from_str(msg).unwrap();
        let item = &mut doc["items"][0];
        item["properties"]["tags"] = serde_json::json!([":regulatory"]);
        item["content"]["title"] = serde_json::json!("GomSpace signs a new customer contract");
        item["news_id"] = serde_json::json!("6e343aa5-f961-55a9-a00e-a94cf5d4d401");
        doc.to_string()
    }

    #[derive(Default)]
    struct VecSink {
        sent: std::sync::Mutex<Vec<(String, SpecialEvent)>>,
        fail: bool,
    }

    #[async_trait]
    impl EventSink for VecSink {
        async fn send(&self, key: &str, event: &SpecialEvent) -> anyhow::Result<()> {
            if self.fail {
                anyhow::bail!("broker unavailable");
            }
            self.sent
                .lock()
                .unwrap()
                .push((key.to_string(), event.clone()));
            Ok(())
        }
    }

    /// The GomSpace fixture with its tags, title, id and text replaced.
    fn variant(msg: &str, id: &str, tags: &[&str], title: &str, text: &str) -> String {
        let mut doc: serde_json::Value = serde_json::from_str(msg).unwrap();
        let item = &mut doc["items"][0];
        item["properties"]["tags"] = serde_json::json!(tags);
        item["content"]["title"] = serde_json::json!(title);
        item["content"]["text"] = serde_json::json!(text);
        item["news_id"] = serde_json::json!(id);
        doc.to_string()
    }

    const WARNING_ID: &str = "7e343aa5-f961-55a9-a00e-a94cf5d4d401";

    fn warning(id: &str) -> String {
        variant(
            GOMSPACE,
            id,
            &[":regulatory"],
            "GomSpace Group AB: Downward adjustment of guidance for 2026",
            "  The board lowers its outlook.  ",
        )
    }

    #[test]
    fn a_profit_warning_carries_exactly_the_event_the_poll_would_build() {
        let msg = warning(WARNING_ID);
        let mut seen = SeenSet::new(10);
        let p = process_message(&msg, at(3), &companies(), &mut seen);
        assert_eq!(p.relevant.len(), 1);
        let item = parse_document(&msg).unwrap().items.remove(0);
        let registered = companies().find(&item).unwrap().as_company();
        let expected = announcement_event(&registered, &item);
        let got = p.relevant[0]
            .announcement
            .as_ref()
            .expect("an announcement");
        assert_eq!(got, &expected);
        assert_eq!(got.event_type, "company_announcement");
        assert_eq!(got.text, "The board lowers its outlook.");
        assert_eq!(got.source_id, WARNING_ID);
        assert!(p.relevant[0].event.is_none());
        assert_eq!(p.relevant[0].key(), "GOMX:FNSE");
    }

    #[test]
    fn reports_corrections_and_calendar_releases_are_not_announcements() {
        let mut seen = SeenSet::new(10);
        let report = process_message(GOMSPACE, at(3), &companies(), &mut seen);
        assert!(report.relevant[0].announcement.is_none());
        let correction = variant(
            GOMSPACE,
            "8e343aa5-f961-55a9-a00e-a94cf5d4d401",
            &[":regulatory", "sub:report", "sub:report:interim"],
            "GomSpace Group AB: Correction: Interim report Q2 2026",
            "Corrected.",
        );
        let c = process_message(&correction, at(3), &companies(), &mut seen);
        assert!(c.relevant[0].is_correction && c.relevant[0].announcement.is_none());
        let calendar = variant(
            GOMSPACE,
            "9e343aa5-f961-55a9-a00e-a94cf5d4d401",
            &[":regulatory", "sub:ci", "sub:ci:calendar"],
            "Financial calendar 2026 for GomSpace Group AB",
            "27 May 2026 Interim report Q1 2026",
        );
        let cal = process_message(&calendar, at(3), &companies(), &mut seen);
        assert_eq!(cal.relevant.len(), 1);
        assert!(cal.relevant[0].announcement.is_none());
    }

    #[tokio::test]
    async fn the_reader_never_waits_on_a_full_queue_and_later_items_are_emitted() {
        let (emitter, mut rx) = Emitter::channel(1);
        let mut seen = SeenSet::new(10);
        let ids = [
            "7e343aa5-f961-55a9-a00e-a94cf5d4d401",
            "7e343aa5-f961-55a9-a00e-a94cf5d4d402",
            "7e343aa5-f961-55a9-a00e-a94cf5d4d403",
        ];
        let mut statuses = Vec::new();
        for (n, id) in ids.iter().enumerate() {
            if n == 2 {
                assert_eq!(rx.recv().await.unwrap().event.source_id, ids[0]);
            }
            let ds = handle_message_full(
                &warning(id),
                at(3),
                &companies(),
                &mut seen,
                &Handling {
                    emitter: Some(&emitter),
                    ..Handling::default()
                },
            )
            .await
            .dispositions;
            match &ds[0] {
                Disposition::New(i) => statuses.push(i.emit),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            statuses,
            vec![Some("queued"), Some("dropped"), Some("queued")]
        );
        assert_eq!(rx.recv().await.unwrap().event.source_id, ids[2]);
    }

    #[tokio::test]
    async fn emission_is_independent_of_the_ingested_check_and_can_be_off() {
        struct Always;
        #[async_trait]
        impl IngestedCheck for Always {
            async fn already_ingested(&self, _id: Uuid) -> Result<bool, String> {
                Ok(true)
            }
        }
        let (emitter, mut rx) = Emitter::channel(4);
        let mut seen = SeenSet::new(10);
        let ds = handle_message_full(
            &warning(WARNING_ID),
            at(3),
            &companies(),
            &mut seen,
            &Handling {
                check: Some(&Always),
                emitter: Some(&emitter),
                ..Handling::default()
            },
        )
        .await
        .dispositions;
        assert!(matches!(ds[0], Disposition::AlreadyIngested(_)));
        assert_eq!(rx.try_recv().unwrap().event.source_id, WARNING_ID);

        let ds = handle_message_full(
            &warning("7e343aa5-f961-55a9-a00e-a94cf5d4d409"),
            at(3),
            &companies(),
            &mut seen,
            &Handling::default(),
        )
        .await
        .dispositions;
        match &ds[0] {
            Disposition::New(i) => assert_eq!(i.emit, Some("disabled")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_report_carries_the_event_the_poll_would_publish() {
        let mut seen = SeenSet::new(10);
        let p = process_message(GOMSPACE, at(3), &companies(), &mut seen);
        let e = p.relevant[0].event.as_ref().expect("a report has an event");
        assert_eq!(e.event_type, "quarterly_report");
        assert_eq!(
            (e.ticker.as_str(), e.exchange_mic.as_str()),
            ("GOMX", "FNSE")
        );
        assert_eq!(e.source, "mfn");
        assert_eq!(e.source_id, "5e343aa5-f961-55a9-a00e-a94cf5d4d401");
        assert_eq!(e.report_kind, "interim");
        assert_eq!(
            e.occurred_at_unix_secs,
            p.relevant[0].publish_date.timestamp()
        );

        let news = process_message(&as_news(GOMSPACE), at(3), &companies(), &mut seen);
        assert_eq!(news.relevant.len(), 1);
        assert!(news.relevant[0].event.is_none(), "news is not published");
    }

    #[tokio::test]
    async fn only_new_items_with_an_event_are_published() {
        let mut seen = SeenSet::new(10);
        let report = process_message(GOMSPACE, at(3), &companies(), &mut seen)
            .relevant
            .remove(0);
        let news = process_message(&as_news(GOMSPACE), at(3), &companies(), &mut seen)
            .relevant
            .remove(0);
        let ds = vec![
            Disposition::New(Box::new(report.clone())),
            Disposition::New(Box::new(news)),
            Disposition::AlreadyIngested(report.news_id),
        ];
        let out = events_to_publish(&ds);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "GOMX:FNSE");

        let sink = VecSink::default();
        assert!(publish_live(&sink, &out[0].0, &out[0].1, &Span::none()).await);
        assert_eq!(sink.sent.lock().unwrap().len(), 1);

        let down = VecSink {
            fail: true,
            ..Default::default()
        };
        assert!(
            !publish_live(&down, &out[0].0, &out[0].1, &Span::none()).await,
            "a failure is reported, not raised"
        );
    }

    #[test]
    fn a_registered_report_is_a_report_released_event() {
        let mut seen = SeenSet::new(10);
        let p = process_message(GOMSPACE, at(3), &companies(), &mut seen);
        assert_eq!((p.items_seen, p.relevant.len(), p.duplicates), (1, 1, 0));
        let i = &p.relevant[0];
        assert_eq!(i.event(), "report_released");
        assert_eq!(i.report_kind, Some("interim"));
        assert_eq!(
            (
                i.ticker.as_str(),
                i.exchange_mic.as_str(),
                i.mfn_slug.as_str()
            ),
            ("GOMX", "FNSE", "gomspace-group")
        );
        assert_eq!(i.publish_date, at(0));
        assert_eq!(i.received_at, at(3));
        assert_eq!(i.latency_ms(), 3000);
        assert!(!i.is_correction && !i.calendar_update);
        assert_eq!(i.lang.as_deref(), Some("en"));
        assert_eq!(i.source.as_deref(), Some("cis"));
        assert!(i.tags.contains(&"sub:report:interim".to_string()));
        assert!(i.title.starts_with("Q2 Financial Reporting"));
        assert!(i.url.as_deref().unwrap().starts_with("https://mfn.se/"));
        // Only the PDFs, not the image.
        assert_eq!(i.attachment_urls.len(), 2);
        assert!(i.attachment_urls.iter().all(|u| u.ends_with(".pdf")));
    }

    #[test]
    fn negative_latency_is_kept() {
        let mut seen = SeenSet::new(10);
        let p = process_message(GOMSPACE, at(-5), &companies(), &mut seen);
        assert_eq!(p.relevant[0].latency_ms(), -5000);
    }

    #[test]
    fn other_companies_are_counted_but_not_relevant() {
        let mut seen = SeenSet::new(10);
        let p = process_message(VOLVO, at(0), &companies(), &mut seen);
        assert_eq!((p.items_seen, p.relevant.len(), p.duplicates), (1, 0, 0));
    }

    #[test]
    fn author_slugs_also_count() {
        let both = Companies::new(vec![Registered {
            ticker: "VOLV B".into(),
            exchange_mic: "XSTO".into(),
            mfn_slug: "volvo-group".into(),
            name: None,
        }]);
        // `author.slug` is "volvo"; the registered slug is only among `author.slugs`.
        let mut doc: serde_json::Value = serde_json::from_str(VOLVO).unwrap();
        doc["items"][0]["author"]["slugs"] = serde_json::json!(["volvo", "volvo-group"]);
        doc["items"][0]["author"]["slug"] = "volvo".into();
        let p = process_message(&doc.to_string(), at(0), &both, &mut SeenSet::new(10));
        assert_eq!(p.relevant.len(), 1);
        assert_eq!(p.relevant[0].mfn_slug, "volvo-group");
    }

    #[test]
    fn an_empty_items_array_and_a_missing_one_are_fine() {
        for msg in [
            r#"{"version":"x","items":[]}"#,
            r#"{"version":"x"}"#,
            r#"{"items":null}"#,
        ] {
            let p = process_message(msg, at(0), &companies(), &mut SeenSet::new(10));
            assert_eq!((p.items_seen, p.relevant.len()), (0, 0));
            assert!(p.malformed.is_none(), "{msg}");
        }
    }

    #[test]
    fn malformed_messages_and_items_are_reported_not_fatal() {
        for msg in ["not json at all", "[1,2,3]", r#"{"items": "oops"}"#, ""] {
            let p = process_message(msg, at(0), &companies(), &mut SeenSet::new(10));
            assert!(p.malformed.is_some(), "{msg:?}");
            assert!(p.relevant.is_empty());
        }
        // One good and two bad items in a single message: the good one survives.
        let good: serde_json::Value = serde_json::from_str(GOMSPACE).unwrap();
        let item = good["items"][0].clone();
        let mut no_id = item.clone();
        no_id.as_object_mut().unwrap().remove("news_id");
        let mut bad_date = item.clone();
        bad_date["content"]["publish_date"] = "yesterday".into();
        let msg = serde_json::json!({"items": [no_id, bad_date, item]}).to_string();
        let p = process_message(&msg, at(0), &companies(), &mut SeenSet::new(10));
        assert_eq!(p.relevant.len(), 1);
        assert_eq!(p.bad_items.len(), 2);
    }

    #[test]
    fn the_same_news_id_is_logged_once() {
        let mut seen = SeenSet::new(10);
        let first = process_message(GOMSPACE, at(1), &companies(), &mut seen);
        let again = process_message(GOMSPACE, at(2), &companies(), &mut seen);
        assert_eq!(
            (first.relevant.len(), again.relevant.len(), again.duplicates),
            (1, 0, 1)
        );
    }

    #[test]
    fn the_seen_set_forgets_the_oldest_beyond_its_capacity() {
        let mut s = SeenSet::new(3);
        let ids: Vec<Uuid> = (1..=4).map(Uuid::from_u128).collect();
        for id in &ids {
            assert!(s.insert(*id));
        }
        assert!(s.insert(ids[0]), "the oldest was forgotten");
        assert!(!s.insert(ids[3]), "the newest is still remembered");
    }

    #[test]
    fn backoff_doubles_from_10ms_with_jitter_and_stays_under_30s() {
        let delays: Vec<Duration> = reconnect_backoff().build().take(14).collect();
        for (i, d) in delays.iter().enumerate() {
            let base = Duration::from_millis(10 << i).min(Duration::from_secs(15));
            assert!(
                *d >= base && *d < base * 2,
                "delay {i} = {d:?}, base {base:?}"
            );
        }
        assert!(delays.iter().all(|d| *d < Duration::from_secs(30)));
    }

    #[test]
    fn a_seeded_backoff_is_repeatable() {
        let a: Vec<Duration> = reconnect_backoff()
            .with_jitter_seed(7)
            .build()
            .take(5)
            .collect();
        let b: Vec<Duration> = reconnect_backoff()
            .with_jitter_seed(7)
            .build()
            .take(5)
            .collect();
        assert_eq!(a, b);
    }

    struct Stub(Result<bool, String>);

    #[async_trait]
    impl IngestedCheck for Stub {
        async fn already_ingested(&self, _id: Uuid) -> Result<bool, String> {
            self.0.clone()
        }
    }

    #[tokio::test]
    async fn the_polls_cancel_and_its_failure_mode() {
        let companies = companies();
        let run = |stub: Option<Stub>| {
            let companies = companies.clone();
            async move {
                let mut seen = SeenSet::new(10);
                let check = stub.as_ref().map(|s| s as &dyn IngestedCheck);
                handle_message(GOMSPACE, at(1), &companies, &mut seen, check).await
            }
        };
        let (_, d) = run(Some(Stub(Ok(true)))).await;
        assert!(matches!(d.as_slice(), [Disposition::AlreadyIngested(_)]));
        let (_, d) = run(Some(Stub(Ok(false)))).await;
        assert!(matches!(d.as_slice(), [Disposition::New(_)]));
        // A failing lookup, or none at all, still logs the item.
        let (_, d) = run(Some(Stub(Err("db down".into())))).await;
        assert!(matches!(d.as_slice(), [Disposition::New(_)]));
        let (counters, d) = run(None).await;
        assert!(matches!(d.as_slice(), [Disposition::New(_)]));
        assert_eq!(
            counters,
            Counters {
                seen: 1,
                relevant: 1
            }
        );
    }

    /// Runs `f` against a fresh local recorder and returns the rendered metrics.
    async fn metered<F: std::future::Future>(f: F) -> String {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new()
            .set_buckets_for_metric(
                metrics_exporter_prometheus::Matcher::Full(
                    "nordic_live_release_latency_seconds".into(),
                ),
                LATENCY_BUCKETS,
            )
            .unwrap()
            .build_recorder();
        let handle = recorder.handle();
        let _guard = metrics::set_default_local_recorder(&recorder);
        f.await;
        handle.render()
    }

    /// The value of an exact series line such as `name{label="x"}`.
    fn value(text: &str, series: &str) -> f64 {
        text.lines()
            .find_map(|l| l.strip_prefix(series)?.strip_prefix(' '))
            .unwrap_or_else(|| panic!("series {series} not found in:\n{text}"))
            .parse()
            .unwrap()
    }

    async fn handle(msg: &str, received: DateTime<Utc>, check: Option<&dyn IngestedCheck>) {
        let mut seen = SeenSet::new(10);
        handle_message(msg, received, &companies(), &mut seen, check).await;
    }

    #[tokio::test]
    async fn counts_a_relevant_item() {
        let text = metered(handle(GOMSPACE, at(3), None)).await;
        assert_eq!(value(&text, "nordic_live_messages_total"), 1.0);
        assert_eq!(
            value(&text, "nordic_live_items_total{relevance=\"relevant\"}"),
            1.0
        );
        assert_eq!(
            value(&text, "nordic_live_items_total{relevance=\"other\"}"),
            0.0
        );
        assert_eq!(
            value(&text, "nordic_live_release_latency_seconds_count"),
            1.0
        );
        assert_eq!(value(&text, "nordic_live_release_latency_seconds_sum"), 3.0);
        assert_eq!(
            value(
                &text,
                "nordic_live_release_latency_seconds_bucket{le=\"2\"}"
            ),
            0.0
        );
        assert_eq!(
            value(
                &text,
                "nordic_live_release_latency_seconds_bucket{le=\"5\"}"
            ),
            1.0
        );
        assert!(
            value(&text, "nordic_live_last_message_timestamp_seconds") > 1.7e9,
            "{text}"
        );
        let released = text
            .lines()
            .filter(|l| l.starts_with("nordic_live_releases_total{"))
            .count();
        assert_eq!(released, 1, "one event label: {text}");
    }

    #[tokio::test]
    async fn counts_an_item_from_an_unregistered_company_as_other() {
        let text = metered(handle(VOLVO, at(3), None)).await;
        assert_eq!(value(&text, "nordic_live_messages_total"), 1.0);
        assert_eq!(
            value(&text, "nordic_live_items_total{relevance=\"other\"}"),
            1.0
        );
        assert!(
            !text.contains("nordic_live_release_latency_seconds"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn counts_a_malformed_message() {
        let text = metered(handle("not json", at(3), None)).await;
        assert_eq!(value(&text, "nordic_live_messages_total"), 1.0);
        assert_eq!(value(&text, "nordic_live_message_parse_errors_total"), 1.0);
    }

    #[tokio::test]
    async fn counts_an_item_the_poll_already_stored() {
        let stub = Stub(Ok(true));
        let text = metered(handle(GOMSPACE, at(3), Some(&stub))).await;
        assert_eq!(value(&text, "nordic_live_already_ingested_total"), 1.0);
        assert!(!text.contains("nordic_live_releases_total"), "{text}");
    }

    #[tokio::test]
    async fn counts_a_failed_signal_check_and_still_releases() {
        let stub = Stub(Err("db down".into()));
        let text = metered(handle(GOMSPACE, at(3), Some(&stub))).await;
        assert_eq!(value(&text, "nordic_live_signal_check_failures_total"), 1.0);
        assert!(text.contains("nordic_live_releases_total{event="), "{text}");
    }

    #[tokio::test]
    async fn negative_latency_is_clamped_to_zero_and_counted() {
        // Received 5 s before MFN's publish_date.
        let text = metered(handle(GOMSPACE, at(-5), None)).await;
        assert_eq!(value(&text, "nordic_live_negative_latency_total"), 1.0);
        assert_eq!(value(&text, "nordic_live_release_latency_seconds_sum"), 0.0);
        assert_eq!(
            value(
                &text,
                "nordic_live_release_latency_seconds_bucket{le=\"1\"}"
            ),
            1.0
        );
    }
}
