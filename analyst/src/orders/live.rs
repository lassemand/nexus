//! Live order announcements (NEX-351): decide on each with the company's
//! active limits and hand the decision to the trade runner, before anything
//! touches the database or the network.
//!
//! The hot path is synchronous: classify the event against the in-memory
//! [`LimitsBook`], parse it ([`parse_order`]), decide ([`decide`]), check it
//! against the language versions seen in the last [`LANGUAGE_WINDOW`], and
//! hand it to the runner, whose `hand_off` reads the entry quote from the
//! quote book at once. Only then is the decision written, in its own task.
//!
//! Two announcements are language versions of one only when they are by the
//! same company, in different languages, published within
//! [`LANGUAGE_WINDOW`] of each other, and have no conflicting values (the same
//! currency with different amounts). The first version decides and trades;
//! a later version is stored as `language_version` with no trade, except that
//! a first version that is `undetermined` is upgraded once by a later version
//! that has a value: the decision and the existing trade row change together,
//! and the trade keeps its entry. A `buy` is never withdrawn.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use model::generated::SpecialEvent;
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{PgPool, Row};
use telemetry::trace::OpenTelemetrySpanExt;
use tracing::{error, info, info_span, warn, Instrument, Span};

use super::decide::{decide, Decision, FxRate, LimitSize, LimitUnit};
use super::limits::{ActiveLimits, LimitsBook};
use super::money::{Currency, Money};
use super::parse::{parse_order, NoCapacity, NoValue, OrderInput as ParseInput, OrderKind, Parsed};
use crate::clock::Clock;
use crate::decision::DecisionKind;
use crate::handoff::{
    decision_channel, DecisionHandle, DecisionSlot, OrderTrade, Persisted, TradeHandOff,
    TradeSignal,
};
use crate::metrics;
use crate::release::{with_retry, Receipt, RetryPolicy};
use crate::spans::{record_failure, trace_id_of};

/// Announcements of one company in different languages published this close
/// together are language versions of one announcement.
pub const LANGUAGE_WINDOW: Duration = Duration::from_secs(120);
/// How long a decided news id is remembered in memory against redelivery
/// (the database's unique news id is the guard after that).
pub const SEEN_FOR: Duration = Duration::from_secs(24 * 3600);

/// A decision on an order announcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderDecision {
    /// The value is at or above the company's limit: a trade.
    Buy,
    /// Below the limit, or a kind never bought: a shadow trade.
    NoBuy,
    /// No readable or convertible value: a shadow trade.
    Undetermined,
    /// The company has no active limits: a shadow trade held for `HOLD`.
    NoLimits,
    /// Older than `MAX_RELEASE_AGE` when consumed: no trade.
    Stale,
    /// Another language version of an announcement already decided: no trade.
    LanguageVersion,
}

impl OrderDecision {
    /// Every decision, for the metrics.
    pub const ALL: [OrderDecision; 6] = [
        OrderDecision::Buy,
        OrderDecision::NoBuy,
        OrderDecision::Undetermined,
        OrderDecision::NoLimits,
        OrderDecision::Stale,
        OrderDecision::LanguageVersion,
    ];

    /// The value stored in `order_decisions.decision`.
    pub fn as_str(&self) -> &'static str {
        match self {
            OrderDecision::Buy => "buy",
            OrderDecision::NoBuy => "no_buy",
            OrderDecision::Undetermined => "undetermined",
            OrderDecision::NoLimits => "no_limits",
            OrderDecision::Stale => "stale",
            OrderDecision::LanguageVersion => "language_version",
        }
    }

    /// True for the decisions that are traded (`buy`) or shadow-traded.
    pub fn traded(&self) -> bool {
        matches!(
            self,
            OrderDecision::Buy
                | OrderDecision::NoBuy
                | OrderDecision::Undetermined
                | OrderDecision::NoLimits
        )
    }
}

/// A company announcement that passed the filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderInput {
    /// MFN's news id.
    pub news_id: String,
    /// The company's ticker.
    pub ticker: String,
    /// The company's exchange.
    pub exchange_mic: String,
    /// The language tag.
    pub lang: String,
    /// The title (`SpecialEvent.description`).
    pub title: String,
    /// The release's URL (`SpecialEvent.url`), when the event carried one.
    pub url: Option<String>,
    /// The body (`SpecialEvent.text`).
    pub text: String,
    /// When MFN published it.
    pub published_at: DateTime<Utc>,
    /// The listing currency, when known (what `kr` means).
    pub home_currency: Option<Currency>,
}

/// Whether the order path acts on an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderClassified {
    /// An announcement of an enabled company to read.
    Process(Box<OrderInput>),
    /// Not for the order path; the reason labels `analyst_order_events_total`.
    Ignore(&'static str),
}

/// Lets through only `company_announcement` events from `mfn` of a company
/// enabled for order trading. Reads only the in-memory book.
pub fn classify(event: &SpecialEvent, book: &LimitsBook) -> OrderClassified {
    if event.event_type != "company_announcement" {
        return OrderClassified::Ignore("event_type");
    }
    if event.source != "mfn" {
        return OrderClassified::Ignore("source");
    }
    let news_id = event.source_id.trim();
    if news_id.is_empty() {
        return OrderClassified::Ignore("no_news_id");
    }
    let (ticker, mic) = (event.ticker.trim(), event.exchange_mic.trim());
    if ticker.is_empty() || mic.is_empty() {
        return OrderClassified::Ignore("invalid");
    }
    let Some(published_at) = Utc
        .timestamp_opt(event.occurred_at_unix_secs, 0)
        .single()
        .filter(|_| event.occurred_at_unix_secs > 0)
    else {
        return OrderClassified::Ignore("invalid");
    };
    let Some(home_currency) = book.enabled(ticker, mic) else {
        return OrderClassified::Ignore("not_enabled");
    };
    OrderClassified::Process(Box::new(OrderInput {
        news_id: news_id.to_owned(),
        ticker: ticker.to_owned(),
        exchange_mic: mic.to_owned(),
        lang: event.lang.trim().to_owned(),
        title: event.description.clone(),
        url: Some(event.url.trim().to_owned()).filter(|u| !u.is_empty()),
        text: event.text.clone(),
        published_at,
        home_currency,
    }))
}

/// One `order_decisions` row to write: everything the decision was made on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOrderDecision {
    /// MFN's news id.
    pub news_id: String,
    /// The ticker.
    pub ticker: String,
    /// The exchange.
    pub exchange_mic: String,
    /// The language tag.
    pub lang: String,
    /// The title.
    pub title: String,
    /// The release's URL, for the dashboard's link.
    pub url: Option<String>,
    /// When MFN published it.
    pub published_at: DateTime<Utc>,
    /// When the analyst consumed it.
    pub received_at: DateTime<Utc>,
    /// When it was decided.
    pub decided_at: DateTime<Utc>,
    /// The decision.
    pub decision: OrderDecision,
    /// Why, as a code (`below_limit`, `no_fx_rate`, ...).
    pub reason: String,
    /// The order's kind, as the parser read it.
    pub kind: Option<OrderKind>,
    /// The order's value, as the parser read it.
    pub value: Option<Money>,
    /// Why the parser read no value.
    pub parse_reason: Option<NoValue>,
    /// The order's capacity in MW, as the parser read it.
    pub capacity_mw: Option<Decimal>,
    /// Why the parser read no capacity.
    pub capacity_reason: Option<NoCapacity>,
    /// The sentence the value came from, or the capacity for limits in MW.
    pub evidence: Option<String>,
    /// The limits applied.
    pub limits: Option<ActiveLimits>,
    /// The limit the value was compared with (money limits).
    pub limit_value: Option<Decimal>,
    /// The limit the capacity was compared with (capacity limits).
    pub limit_capacity_mw: Option<Decimal>,
    /// The value in the limits' currency.
    pub converted_value: Option<Decimal>,
    /// The fixed rate used for the conversion.
    pub fx_rate: Option<FxRate>,
    /// How long the trade is held.
    pub hold_minutes: Option<i32>,
    /// The announcement's trace.
    pub trace_id: Option<String>,
}

impl NewOrderDecision {
    /// The unit of the limits applied.
    pub fn limit_unit(&self) -> Option<LimitUnit> {
        self.limits.as_ref().map(|l| l.limits.unit())
    }

    /// The parser's reason stored in `parse_reason`: why there is no
    /// capacity under capacity limits, else why there is no value.
    pub fn parse_reason_code(&self) -> Option<&'static str> {
        match self.limit_unit() {
            Some(LimitUnit::CapacityMw) => self.capacity_reason.map(|r| r.as_str()),
            _ => self.parse_reason.map(|r| r.as_str()),
        }
    }

    /// True when the parser read the order's size in the limits' unit: its
    /// capacity under capacity limits, else its value.
    pub fn size_read(&self) -> bool {
        match self.limit_unit() {
            Some(LimitUnit::CapacityMw) => self.capacity_mw.is_some(),
            _ => self.value.is_some(),
        }
    }

    fn limit_currency(&self) -> Option<String> {
        self.limits
            .as_ref()
            .and_then(|l| l.limits.currency())
            .map(|c| c.as_str().to_owned())
    }
}

/// How writing a decision went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    /// The row was inserted with this id.
    Inserted(i64),
    /// The news id was decided already (a redelivery): nothing was written.
    Duplicate,
}

/// How an upgrade went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upgraded {
    /// The first version's decision and trade were changed.
    Upgraded,
    /// The first version was no longer `undetermined` (or already upgraded):
    /// only the later version was stored.
    AlreadySettled,
    /// The later version was decided already (a redelivery).
    Duplicate,
}

/// A decision read back at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentDecision {
    /// The row id.
    pub id: i64,
    /// MFN's news id.
    pub news_id: String,
    /// The ticker.
    pub ticker: String,
    /// The exchange.
    pub exchange_mic: String,
    /// The language tag.
    pub lang: String,
    /// When MFN published it.
    pub published_at: DateTime<Utc>,
    /// The decision as stored.
    pub decision: String,
    /// The value, when read.
    pub value: Option<Money>,
    /// The capacity in MW, when read.
    pub capacity_mw: Option<Decimal>,
    /// True once it was upgraded.
    pub upgraded: bool,
    /// True for a `language_version` row.
    pub is_version: bool,
}

/// What the order path writes, so its hot path can be tested without a
/// database.
#[async_trait]
pub trait OrderStore: Send + Sync {
    /// Inserts a decision; a `language_version` row names `language_version_of`.
    async fn insert(
        &self,
        decision: &NewOrderDecision,
        language_version_of: Option<i64>,
    ) -> Result<Stored, sqlx::Error>;
    /// Upgrades the `undetermined` decision `first` with `upgraded` and stores
    /// `version` as its language version, in one transaction that also changes
    /// the decision and `shadow` of `first`'s trade row.
    async fn upgrade(
        &self,
        first: i64,
        upgraded: &NewOrderDecision,
        version: &NewOrderDecision,
    ) -> Result<Upgraded, sqlx::Error>;
    /// Decisions on announcements published at or after `since`.
    async fn recent(&self, since: DateTime<Utc>) -> Result<Vec<RecentDecision>, sqlx::Error>;
}

/// [`OrderStore`] on the analyst's database.
#[derive(Debug, Clone)]
pub struct PgOrderStore {
    pool: PgPool,
}

impl PgOrderStore {
    /// The store on `pool`.
    pub fn new(pool: PgPool) -> PgOrderStore {
        PgOrderStore { pool }
    }
}

const INSERT_DECISION: &str = "INSERT INTO order_decisions
     (news_id, ticker, exchange_mic, lang, title, published_at, received_at, decided_at, decision,
      reason, kind, value_amount, value_currency, parse_reason, evidence, limit_version_id,
      limit_version, limit_currency, limit_value, converted_value, fx_rate, fx_rate_as_of,
      fx_rate_source, hold_minutes, language_version_of, trace_id, url, capacity_mw, limit_unit,
      limit_capacity_mw)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19,
             $20, $21, $22, $23, $24, $25, $26, $27, $28, $29, $30)
     ON CONFLICT (news_id) DO NOTHING RETURNING id";

fn bind_decision<'q>(
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    d: &'q NewOrderDecision,
    decision: &'q str,
    language_version_of: Option<i64>,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    query
        .bind(&d.news_id)
        .bind(&d.ticker)
        .bind(&d.exchange_mic)
        .bind(&d.lang)
        .bind(&d.title)
        .bind(d.published_at)
        .bind(d.received_at)
        .bind(d.decided_at)
        .bind(decision)
        .bind(&d.reason)
        .bind(d.kind.map(|k| k.as_str()))
        .bind(d.value.map(|v| v.amount))
        .bind(d.value.map(|v| v.currency.as_str().to_owned()))
        .bind(d.parse_reason_code())
        .bind(&d.evidence)
        .bind(d.limits.as_ref().map(|l| l.version_id))
        .bind(d.limits.as_ref().map(|l| l.version))
        .bind(d.limit_currency())
        .bind(d.limit_value)
        .bind(d.converted_value)
        .bind(d.fx_rate.as_ref().map(|r| r.rate))
        .bind(d.fx_rate.as_ref().map(|r| r.as_of))
        .bind(d.fx_rate.as_ref().map(|r| r.source.clone()))
        .bind(d.hold_minutes)
        .bind(language_version_of)
        .bind(&d.trace_id)
        .bind(&d.url)
        .bind(d.capacity_mw)
        .bind(d.limit_unit().map(|u| u.as_str()))
        .bind(d.limit_capacity_mw)
}

#[async_trait]
impl OrderStore for PgOrderStore {
    async fn insert(
        &self,
        decision: &NewOrderDecision,
        language_version_of: Option<i64>,
    ) -> Result<Stored, sqlx::Error> {
        let label = if language_version_of.is_some() {
            OrderDecision::LanguageVersion.as_str()
        } else {
            decision.decision.as_str()
        };
        let id: Option<i64> = bind_decision(
            sqlx::query(INSERT_DECISION),
            decision,
            label,
            language_version_of,
        )
        .fetch_optional(&self.pool)
        .await?
        .map(|row| row.try_get("id"))
        .transpose()?;
        Ok(id.map_or(Stored::Duplicate, Stored::Inserted))
    }

    async fn upgrade(
        &self,
        first: i64,
        upgraded: &NewOrderDecision,
        version: &NewOrderDecision,
    ) -> Result<Upgraded, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let row: Option<(String, Option<DateTime<Utc>>)> = sqlx::query_as(
            "SELECT decision, upgraded_at FROM order_decisions WHERE id = $1 FOR UPDATE",
        )
        .bind(first)
        .fetch_optional(&mut *tx)
        .await?;
        let settled = !matches!(&row, Some((decision, None)) if decision == "undetermined");
        if !settled {
            let d = upgraded;
            sqlx::query(
                "UPDATE order_decisions SET decision = $2, reason = $3, kind = $4,
                     value_amount = $5, value_currency = $6, parse_reason = $7, evidence = $8,
                     limit_version_id = $9, limit_version = $10, limit_currency = $11,
                     limit_value = $12, converted_value = $13, fx_rate = $14, fx_rate_as_of = $15,
                     fx_rate_source = $16, upgraded_from = decision, upgraded_at = $17,
                     upgraded_by = $18, capacity_mw = $19, limit_unit = $20,
                     limit_capacity_mw = $21
                 WHERE id = $1",
            )
            .bind(first)
            .bind(d.decision.as_str())
            .bind(&d.reason)
            .bind(d.kind.map(|k| k.as_str()))
            .bind(d.value.map(|v| v.amount))
            .bind(d.value.map(|v| v.currency.as_str().to_owned()))
            .bind(d.parse_reason_code())
            .bind(&d.evidence)
            .bind(d.limits.as_ref().map(|l| l.version_id))
            .bind(d.limits.as_ref().map(|l| l.version))
            .bind(d.limit_currency())
            .bind(d.limit_value)
            .bind(d.converted_value)
            .bind(d.fx_rate.as_ref().map(|r| r.rate))
            .bind(d.fx_rate.as_ref().map(|r| r.as_of))
            .bind(d.fx_rate.as_ref().map(|r| r.source.clone()))
            .bind(d.decided_at)
            .bind(&version.news_id)
            .bind(d.capacity_mw)
            .bind(d.limit_unit().map(|u| u.as_str()))
            .bind(d.limit_capacity_mw)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE sim_trades SET decision = $2, shadow = ($2 <> 'buy'),
                     version = version + 1, updated_at = now()
                 WHERE order_decision_id = $1",
            )
            .bind(first)
            .bind(upgraded.decision.as_str())
            .execute(&mut *tx)
            .await?;
        }
        let inserted = bind_decision(
            sqlx::query(INSERT_DECISION),
            version,
            OrderDecision::LanguageVersion.as_str(),
            Some(first),
        )
        .fetch_optional(&mut *tx)
        .await?;
        if inserted.is_none() {
            tx.rollback().await?;
            return Ok(Upgraded::Duplicate);
        }
        tx.commit().await?;
        Ok(if settled {
            Upgraded::AlreadySettled
        } else {
            Upgraded::Upgraded
        })
    }

    async fn recent(&self, since: DateTime<Utc>) -> Result<Vec<RecentDecision>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, news_id, ticker, exchange_mic, lang, published_at, decision, value_amount,
                    value_currency, capacity_mw, upgraded_at IS NOT NULL AS upgraded,
                    language_version_of IS NOT NULL AS is_version
             FROM order_decisions WHERE published_at >= $1 ORDER BY published_at, id",
        )
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                let amount: Option<Decimal> = row.try_get("value_amount")?;
                let currency: Option<String> = row.try_get("value_currency")?;
                Ok(RecentDecision {
                    id: row.try_get("id")?,
                    news_id: row.try_get("news_id")?,
                    ticker: row.try_get("ticker")?,
                    exchange_mic: row.try_get("exchange_mic")?,
                    lang: row.try_get("lang")?,
                    published_at: row.try_get("published_at")?,
                    decision: row.try_get("decision")?,
                    value: match (amount, currency.as_deref().and_then(Currency::new)) {
                        (Some(amount), Some(currency)) => Some(Money { amount, currency }),
                        _ => None,
                    },
                    capacity_mw: row.try_get("capacity_mw")?,
                    upgraded: row.try_get("upgraded")?,
                    is_version: row.try_get("is_version")?,
                })
            })
            .collect()
    }
}

/// A decision of the last [`LANGUAGE_WINDOW`], to recognise its language
/// versions.
#[derive(Debug, Clone)]
struct Recent {
    lang: String,
    published_at: DateTime<Utc>,
    decision: OrderDecision,
    value: Option<Money>,
    capacity: Option<Decimal>,
    upgraded: bool,
    row: DecisionHandle,
}

/// What the parser read of an order's size, to tell its language versions
/// apart, and whether the limits could use it.
#[derive(Debug, Clone, Copy, Default)]
struct Read {
    value: Option<Money>,
    capacity: Option<Decimal>,
    sized: bool,
}

/// What a new announcement is to the ones decided before it.
#[derive(Debug)]
enum Twin {
    /// Not a language version of any: decided and traded on its own.
    Alone,
    /// A language version that upgrades the first version's `undetermined`.
    Upgrade(DecisionHandle),
    /// A language version that changes nothing.
    Version(DecisionHandle),
}

#[derive(Debug, Default)]
struct Tracker {
    recent: HashMap<(String, String), Vec<Recent>>,
    seen: HashMap<String, DateTime<Utc>>,
}

fn conflicting(a: Option<Money>, b: Option<Money>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a.currency == b.currency && a.amount != b.amount)
}

fn conflicting_capacity(a: Option<Decimal>, b: Option<Decimal>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a != b)
}

impl Tracker {
    fn prune(&mut self, now: DateTime<Utc>) {
        let window = ChronoDuration::from_std(LANGUAGE_WINDOW).unwrap_or(ChronoDuration::MAX);
        let seen_for = ChronoDuration::from_std(SEEN_FOR).unwrap_or(ChronoDuration::MAX);
        for entries in self.recent.values_mut() {
            entries.retain(|e| now - e.published_at <= window * 2);
        }
        self.recent.retain(|_, entries| !entries.is_empty());
        self.seen.retain(|_, at| now - *at <= seen_for);
    }

    /// Marks `news_id` as seen; false if it was seen already.
    fn first_sight(&mut self, news_id: &str, now: DateTime<Utc>) -> bool {
        self.seen.insert(news_id.to_owned(), now).is_none()
    }

    fn twin(&mut self, input: &OrderInput, decision: OrderDecision, read: Read) -> Twin {
        let window = ChronoDuration::from_std(LANGUAGE_WINDOW).unwrap_or(ChronoDuration::MAX);
        let key = (input.ticker.clone(), input.exchange_mic.clone());
        let entries = self.recent.entry(key).or_default();
        let found = entries.iter_mut().find(|e| {
            !e.lang.is_empty()
                && !input.lang.is_empty()
                && !e.lang.eq_ignore_ascii_case(&input.lang)
                && (input.published_at - e.published_at).abs() <= window
                && !conflicting(e.value, read.value)
                && !conflicting_capacity(e.capacity, read.capacity)
        });
        match found {
            Some(first) => {
                if first.decision == OrderDecision::Undetermined
                    && !first.upgraded
                    && read.sized
                    && decision != OrderDecision::Undetermined
                {
                    first.upgraded = true;
                    first.decision = decision;
                    first.value = read.value;
                    first.capacity = read.capacity;
                    Twin::Upgrade(first.row.clone())
                } else {
                    Twin::Version(first.row.clone())
                }
            }
            None => Twin::Alone,
        }
    }

    fn remember(
        &mut self,
        input: &OrderInput,
        decision: OrderDecision,
        read: Read,
        row: DecisionHandle,
    ) {
        self.recent
            .entry((input.ticker.clone(), input.exchange_mic.clone()))
            .or_default()
            .push(Recent {
                lang: input.lang.clone(),
                published_at: input.published_at,
                decision,
                value: read.value,
                capacity: read.capacity,
                upgraded: false,
                row,
            });
    }
}

/// What remains to be done after the hot path: the write.
#[derive(Debug)]
pub struct Pending {
    decision: NewOrderDecision,
    action: Action,
    slot: Option<DecisionSlot>,
}

impl Pending {
    /// The decision as made.
    pub fn decision(&self) -> &NewOrderDecision {
        &self.decision
    }
}

#[derive(Debug)]
enum Action {
    Insert,
    Upgrade(DecisionHandle),
    Version(DecisionHandle),
}

/// What processing an announcement came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderProcessed {
    /// Not an order: counted only.
    NotAnOrder,
    /// Seen already: nothing was done.
    Duplicate,
    /// Older than `REPLAY_MAX_AGE` when consumed: counted, nothing written.
    TooOld,
    /// Decided and stored.
    Decided(OrderDecision),
    /// A language version that upgraded the first version's decision.
    Upgraded(OrderDecision),
    /// A language version stored with no trade.
    LanguageVersion,
    /// The database could not be written (it is in the log).
    Failed,
}

/// Decides on order announcements and hands each to the trade runner.
pub struct OrderProcessor {
    book: LimitsBook,
    store: Arc<dyn OrderStore>,
    hand_off: Arc<dyn TradeHandOff>,
    clock: Arc<dyn Clock>,
    max_age: Duration,
    replay_max_age: Duration,
    default_hold: Duration,
    tracker: Mutex<Tracker>,
    retry: RetryPolicy,
}

fn reason_of(decision: &Decision) -> String {
    match decision {
        Decision::Buy { .. } => "at_or_above_limit".to_owned(),
        Decision::NoBuy { reason } => reason.as_str().to_owned(),
        Decision::Undetermined { reason } => reason.as_str().to_owned(),
    }
}

impl OrderProcessor {
    /// A processor reading `book`, writing through `store` and handing trades
    /// to `hand_off`. An announcement published more than `max_age` before it
    /// is consumed is `stale`; a company without limits trades for
    /// `default_hold` (`HOLD`).
    pub fn new(
        book: LimitsBook,
        store: Arc<dyn OrderStore>,
        hand_off: Arc<dyn TradeHandOff>,
        clock: Arc<dyn Clock>,
        max_age: Duration,
        default_hold: Duration,
    ) -> OrderProcessor {
        OrderProcessor {
            book,
            store,
            hand_off,
            clock,
            max_age,
            replay_max_age: crate::replay::DEFAULT_REPLAY_MAX_AGE,
            default_hold,
            tracker: Mutex::new(Tracker::default()),
            retry: RetryPolicy::default(),
        }
    }

    /// Sets `REPLAY_MAX_AGE`: an announcement older than this when consumed
    /// writes no row and opens no trade.
    pub fn with_replay_max_age(mut self, replay_max_age: Duration) -> OrderProcessor {
        self.replay_max_age = replay_max_age;
        self
    }

    /// Replaces the retry policy (tests use short pauses).
    pub fn with_retry_policy(mut self, retry: RetryPolicy) -> OrderProcessor {
        self.retry = retry;
        self
    }

    /// The clock the processor reads.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// The in-memory book it reads.
    pub fn book(&self) -> &LimitsBook {
        &self.book
    }

    fn tracker(&self) -> std::sync::MutexGuard<'_, Tracker> {
        self.tracker.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Reads the decisions of the last [`SEEN_FOR`] back into memory, so a
    /// redelivery or a language version arriving after a restart is still
    /// recognised. Run once at startup, before consuming.
    pub async fn load_recent(&self) -> Result<usize, sqlx::Error> {
        let now = self.clock.now();
        let since = now - ChronoDuration::from_std(SEEN_FOR).unwrap_or(ChronoDuration::MAX);
        let rows = self.store.recent(since).await?;
        let window = ChronoDuration::from_std(LANGUAGE_WINDOW).unwrap_or(ChronoDuration::MAX);
        let mut tracker = self.tracker();
        for row in &rows {
            tracker.seen.insert(row.news_id.clone(), now);
            if row.is_version || now - row.published_at > window * 2 {
                continue;
            }
            let decision = OrderDecision::ALL
                .into_iter()
                .find(|d| d.as_str() == row.decision)
                .unwrap_or(OrderDecision::Stale);
            tracker
                .recent
                .entry((row.ticker.clone(), row.exchange_mic.clone()))
                .or_default()
                .push(Recent {
                    lang: row.lang.clone(),
                    published_at: row.published_at,
                    decision,
                    value: row.value,
                    capacity: row.capacity_mw,
                    upgraded: row.upgraded,
                    row: DecisionHandle::ready(Persisted {
                        id: row.id,
                        kind: DecisionKind::NoBuy,
                    }),
                });
        }
        Ok(rows.len())
    }

    /// The hot path: parses, decides and hands the trade over, synchronously
    /// and without the database or the network. `Err` when there is nothing
    /// to write: [`OrderProcessed::NotAnOrder`] or
    /// [`OrderProcessed::Duplicate`] (seen already).
    pub fn decide(&self, input: &OrderInput, receipt: Receipt) -> Result<Pending, OrderProcessed> {
        if crate::replay::too_old(receipt.at, input.published_at, self.replay_max_age) {
            metrics::order_event("ignored_too_old");
            return Err(OrderProcessed::TooOld);
        }
        let first = {
            let mut tracker = self.tracker();
            tracker.prune(receipt.at);
            tracker.first_sight(&input.news_id, receipt.at)
        };
        if !first {
            metrics::order_event("duplicate");
            return Err(OrderProcessed::Duplicate);
        }
        let limits = self.book.get(&input.ticker, &input.exchange_mic);
        let home = input
            .home_currency
            .or_else(|| limits.as_ref().and_then(|l| l.limits.currency()))
            .unwrap_or(Currency::EUR);
        let decide_span = info_span!("analyst.order_decide");
        let parsed = decide_span.in_scope(|| {
            parse_order(&ParseInput {
                title: &input.title,
                text: &input.text,
                lang: Some(input.lang.as_str()).filter(|l| !l.is_empty()),
                home_currency: home,
            })
        });
        let Parsed::Order(order) = &parsed else {
            metrics::order_event("not_an_order");
            return Err(OrderProcessed::NotAnOrder);
        };
        let decided_at = self.clock.now();
        let age = (receipt.at - input.published_at)
            .to_std()
            .unwrap_or_default();
        let default_hold = i32::try_from(self.default_hold.as_secs() / 60).unwrap_or(i32::MAX);
        let mut new = NewOrderDecision {
            news_id: input.news_id.clone(),
            ticker: input.ticker.clone(),
            exchange_mic: input.exchange_mic.clone(),
            lang: input.lang.clone(),
            title: input.title.clone(),
            url: input.url.clone(),
            published_at: input.published_at,
            received_at: receipt.at,
            decided_at,
            decision: OrderDecision::NoLimits,
            reason: String::new(),
            kind: Some(order.kind),
            value: order.value,
            parse_reason: order.reason,
            capacity_mw: order.capacity.map(|c| c.mw),
            capacity_reason: order.capacity_reason,
            evidence: order.evidence.clone(),
            limits: limits.clone(),
            limit_value: None,
            limit_capacity_mw: None,
            converted_value: None,
            fx_rate: None,
            hold_minutes: Some(default_hold),
            trace_id: trace_id_of(&Span::current()),
        };
        if age > self.max_age {
            new.decision = OrderDecision::Stale;
            new.reason = "stale".to_owned();
        } else if let Some(active) = &limits {
            let l = &active.limits;
            let decision = decide(l, &parsed);
            let limit = l.limit_for(order.kind);
            match &l.size {
                LimitSize::Money(money) => {
                    new.limit_value = limit;
                    new.converted_value = order.value.and_then(|v| l.convert(v));
                    new.fx_rate = order
                        .value
                        .filter(|v| v.currency != money.currency)
                        .and_then(|v| {
                            money
                                .fx_rates
                                .iter()
                                .find(|r| r.from == v.currency)
                                .cloned()
                        });
                }
                LimitSize::CapacityMw(_) => {
                    new.limit_capacity_mw = limit;
                    new.evidence = order.capacity_evidence.clone();
                }
            }
            new.hold_minutes = i32::try_from(l.hold_minutes).ok();
            new.reason = reason_of(&decision);
            new.decision = match decision {
                Decision::Buy { .. } => OrderDecision::Buy,
                Decision::NoBuy { .. } => OrderDecision::NoBuy,
                Decision::Undetermined { .. } => OrderDecision::Undetermined,
            };
        } else {
            new.reason = "no_limits".to_owned();
        }
        let twin = if new.decision.traded() {
            let read = Read {
                value: order.value,
                capacity: new.capacity_mw,
                sized: limits
                    .as_ref()
                    .is_some_and(|l| l.limits.size_of(order).is_ok()),
            };
            self.tracker().twin(input, new.decision, read)
        } else {
            Twin::Alone
        };
        let pending = match twin {
            Twin::Upgrade(first) => Pending {
                decision: new,
                action: Action::Upgrade(first),
                slot: None,
            },
            Twin::Version(first) => Pending {
                decision: new,
                action: Action::Version(first),
                slot: None,
            },
            Twin::Alone => {
                let slot = if new.decision.traded() {
                    Some(self.hand_over(input, &new, receipt))
                } else {
                    None
                };
                Pending {
                    decision: new,
                    action: Action::Insert,
                    slot,
                }
            }
        };
        metrics::order_publish_to_decision(
            (decided_at - input.published_at).num_milliseconds() as f64 / 1000.0,
        );
        Ok(pending)
    }

    /// Hands the trade to the runner, whose `hand_off` reads the entry quote
    /// at once, and remembers the decision for its language versions.
    fn hand_over(
        &self,
        input: &OrderInput,
        new: &NewOrderDecision,
        receipt: Receipt,
    ) -> DecisionSlot {
        let (slot, handle) = decision_channel();
        let hold = Duration::from_secs(
            u64::try_from(new.hold_minutes.unwrap_or(0))
                .unwrap_or(0)
                .max(1)
                * 60,
        );
        let hand_off_span = info_span!("analyst.hand_off", nexus.decision = new.decision.as_str());
        hand_off_span.in_scope(|| {
            self.hand_off.hand_off(TradeSignal {
                news_id: new.news_id.clone(),
                ticker: new.ticker.clone(),
                exchange_mic: new.exchange_mic.clone(),
                lang: new.lang.clone(),
                fiscal_period: None,
                decision: if new.decision == OrderDecision::Buy {
                    DecisionKind::Buy
                } else {
                    DecisionKind::NoBuy
                },
                baseline: false,
                published_at: new.published_at,
                received_at: new.received_at,
                decided_at: new.decided_at,
                context: Span::current().context(),
                persisted: handle.clone(),
                order: Some(OrderTrade {
                    decision: new.decision,
                    hold,
                    received: receipt.started,
                }),
            });
        });
        let mut tracker = self.tracker();
        tracker.remember(
            input,
            new.decision,
            Read {
                value: new.value,
                capacity: new.capacity_mw,
                sized: false,
            },
            handle,
        );
        slot
    }

    /// Writes what [`OrderProcessor::decide`] decided. Run it in its own task,
    /// inside the announcement's span.
    pub async fn write(&self, pending: Pending) -> OrderProcessed {
        let Pending {
            decision,
            action,
            slot,
        } = pending;
        let consumer = Span::current();
        let write_span = info_span!("analyst.order_decision_write");
        let result = match action {
            Action::Insert => {
                let written = with_retry("order_decision_write", self.retry, || {
                    self.store.insert(&decision, None)
                })
                .instrument(write_span.clone())
                .await;
                match written {
                    Ok(Stored::Inserted(id)) => {
                        if let Some(slot) = &slot {
                            slot.set(Persisted {
                                id,
                                kind: DecisionKind::NoBuy,
                            });
                        }
                        metrics::order_decision(decision.decision.as_str());
                        metrics::order_value(decision.size_read());
                        OrderProcessed::Decided(decision.decision)
                    }
                    Ok(Stored::Duplicate) => {
                        metrics::order_event("duplicate");
                        OrderProcessed::Duplicate
                    }
                    Err(error) => {
                        record_failure(&write_span, "database", &error.to_string());
                        error!(news_id = %decision.news_id, %error, "the order decision could not be written");
                        OrderProcessed::Failed
                    }
                }
            }
            action @ (Action::Upgrade(_) | Action::Version(_)) => {
                let (is_upgrade, mut first) = match action {
                    Action::Upgrade(first) => (true, first),
                    Action::Version(first) => (false, first),
                    Action::Insert => unreachable!("matched above"),
                };
                let Some(persisted) = first.wait().await else {
                    error!(news_id = %decision.news_id, "the first language version was never stored; this version is not written");
                    return OrderProcessed::Failed;
                };
                let written = if is_upgrade {
                    with_retry("order_decision_upgrade", self.retry, || {
                        self.store.upgrade(persisted.id, &decision, &decision)
                    })
                    .instrument(write_span.clone())
                    .await
                    .map(Some)
                } else {
                    with_retry("order_decision_write", self.retry, || {
                        self.store.insert(&decision, Some(persisted.id))
                    })
                    .instrument(write_span.clone())
                    .await
                    .map(|stored| match stored {
                        Stored::Inserted(_) => Some(Upgraded::AlreadySettled),
                        Stored::Duplicate => Some(Upgraded::Duplicate),
                    })
                };
                match written {
                    Ok(Some(Upgraded::Upgraded)) => {
                        metrics::order_decision(OrderDecision::LanguageVersion.as_str());
                        metrics::order_event("upgraded");
                        metrics::order_value_upgraded();
                        info!(news_id = %decision.news_id, first = persisted.id, decision = decision.decision.as_str(), "an undetermined order decision was upgraded by a language version");
                        OrderProcessed::Upgraded(decision.decision)
                    }
                    Ok(Some(Upgraded::AlreadySettled)) => {
                        metrics::order_decision(OrderDecision::LanguageVersion.as_str());
                        OrderProcessed::LanguageVersion
                    }
                    Ok(Some(Upgraded::Duplicate)) | Ok(None) => {
                        metrics::order_event("duplicate");
                        OrderProcessed::Duplicate
                    }
                    Err(error) => {
                        record_failure(&write_span, "database", &error.to_string());
                        error!(news_id = %decision.news_id, %error, "the order language version could not be written");
                        OrderProcessed::Failed
                    }
                }
            }
        };
        let label = match &result {
            OrderProcessed::Decided(d) => d.as_str(),
            OrderProcessed::Upgraded(_) | OrderProcessed::LanguageVersion => "language_version",
            OrderProcessed::Duplicate => "duplicate",
            OrderProcessed::TooOld => "too_old",
            OrderProcessed::NotAnOrder => "not_an_order",
            OrderProcessed::Failed => "failed",
        };
        consumer.record("nexus.decision", label);
        if matches!(result, OrderProcessed::Decided(_)) {
            metrics::order_event("decided");
            info!(
                ticker = %decision.ticker,
                exchange_mic = %decision.exchange_mic,
                news_id = %decision.news_id,
                decision = decision.decision.as_str(),
                reason = %decision.reason,
                value = decision.value.map(|v| format!("{} {}", v.amount.normalize(), v.currency)).unwrap_or_default(),
                converted = decision.converted_value.map(|v| v.normalize().to_string()).unwrap_or_default(),
                limit = decision.limit_value.map(|v| v.normalize().to_string()).unwrap_or_default(),
                "order decision"
            );
        }
        if matches!(result, OrderProcessed::Failed) {
            warn!(news_id = %decision.news_id, "the order decision is only in the log");
        }
        result
    }

    /// [`OrderProcessor::decide`] and then [`OrderProcessor::write`].
    pub async fn process(&self, input: &OrderInput, receipt: Receipt) -> OrderProcessed {
        match self.decide(input, receipt) {
            Ok(pending) => self.write(pending).await,
            Err(skipped) => skipped,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    fn at(s: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_780_000_000 + s, 0)
            .single()
            .expect("instant")
    }

    fn input(news: &str, lang: &str, s: i64) -> OrderInput {
        OrderInput {
            news_id: news.into(),
            ticker: "AAA".into(),
            exchange_mic: "XSTO".into(),
            lang: lang.into(),
            title: String::new(),
            url: None,
            text: String::new(),
            published_at: at(s),
            home_currency: Some(Currency::SEK),
        }
    }

    fn sek(msek: i64) -> Option<Money> {
        Some(Money {
            amount: Decimal::from(msek * 1_000_000),
            currency: Currency::SEK,
        })
    }

    fn handle() -> DecisionHandle {
        DecisionHandle::ready(Persisted {
            id: 1,
            kind: DecisionKind::NoBuy,
        })
    }

    fn read(value: Option<Money>) -> Read {
        Read {
            value,
            capacity: None,
            sized: value.is_some(),
        }
    }

    fn mw(capacity: &str) -> Read {
        Read {
            value: None,
            capacity: Some(Decimal::from_str(capacity).expect("mw")),
            sized: true,
        }
    }

    #[test]
    fn language_versions_with_different_capacities_are_different_orders() {
        let mut t = Tracker::default();
        t.remember(
            &input("a", "da", 0),
            OrderDecision::Buy,
            mw("300"),
            handle(),
        );
        assert!(matches!(
            t.twin(&input("b", "en", 30), OrderDecision::Buy, mw("300")),
            Twin::Version(_)
        ));
        assert!(matches!(
            t.twin(&input("c", "en", 40), OrderDecision::Buy, mw("450")),
            Twin::Alone
        ));
        let mut t = Tracker::default();
        t.remember(
            &input("a", "da", 0),
            OrderDecision::Undetermined,
            Read::default(),
            handle(),
        );
        assert!(matches!(
            t.twin(&input("b", "en", 30), OrderDecision::Buy, mw("300")),
            Twin::Upgrade(_)
        ));
    }

    fn tracker_with(first: OrderDecision, value: Option<Money>) -> Tracker {
        let mut tracker = Tracker::default();
        tracker.remember(
            &input("a", "sv", 0),
            first,
            Read {
                value,
                ..Read::default()
            },
            handle(),
        );
        tracker
    }

    #[test]
    fn another_language_within_the_window_is_a_version() {
        let mut t = tracker_with(OrderDecision::Buy, sek(20));
        assert!(matches!(
            t.twin(&input("b", "en", 90), OrderDecision::Buy, read(sek(20))),
            Twin::Version(_)
        ));
        let mut t = tracker_with(OrderDecision::Buy, sek(20));
        assert!(
            matches!(
                t.twin(
                    &input("b", "en", 90),
                    OrderDecision::Undetermined,
                    read(None)
                ),
                Twin::Version(_)
            ),
            "a buy is never withdrawn"
        );
    }

    #[test]
    fn the_same_language_or_too_far_apart_or_conflicting_values_are_separate() {
        let mut t = tracker_with(OrderDecision::Buy, sek(20));
        assert!(matches!(
            t.twin(&input("b", "sv", 30), OrderDecision::Buy, read(sek(20))),
            Twin::Alone
        ));
        assert!(matches!(
            t.twin(&input("c", "en", 121), OrderDecision::Buy, read(sek(20))),
            Twin::Alone
        ));
        assert!(matches!(
            t.twin(&input("d", "en", 60), OrderDecision::Buy, read(sek(35))),
            Twin::Alone
        ));
        let eur = Some(Money {
            amount: Decimal::from_str("2000000").expect("decimal"),
            currency: Currency::EUR,
        });
        assert!(
            matches!(
                t.twin(&input("e", "en", 60), OrderDecision::Buy, read(eur)),
                Twin::Version(_)
            ),
            "different currencies cannot be compared, so they do not conflict"
        );
    }

    #[test]
    fn an_undetermined_first_version_is_upgraded_once() {
        let mut t = tracker_with(OrderDecision::Undetermined, None);
        assert!(matches!(
            t.twin(&input("b", "en", 30), OrderDecision::Buy, read(sek(20))),
            Twin::Upgrade(_)
        ));
        assert!(matches!(
            t.twin(&input("c", "fi", 40), OrderDecision::NoBuy, read(sek(20))),
            Twin::Version(_)
        ));
        let mut t = tracker_with(OrderDecision::Undetermined, None);
        assert!(
            matches!(
                t.twin(
                    &input("b", "en", 30),
                    OrderDecision::Undetermined,
                    read(None)
                ),
                Twin::Version(_)
            ),
            "no value: nothing to upgrade with"
        );
    }

    #[test]
    fn redeliveries_are_seen() {
        let mut t = Tracker::default();
        assert!(t.first_sight("a", at(0)));
        assert!(!t.first_sight("a", at(5)));
        t.prune(at(2 * 24 * 3600));
        assert!(t.first_sight("a", at(2 * 24 * 3600)));
    }

    struct NoStore;

    #[async_trait]
    impl OrderStore for NoStore {
        async fn insert(
            &self,
            _decision: &NewOrderDecision,
            _of: Option<i64>,
        ) -> Result<Stored, sqlx::Error> {
            Ok(Stored::Duplicate)
        }

        async fn upgrade(
            &self,
            _first: i64,
            _upgraded: &NewOrderDecision,
            _version: &NewOrderDecision,
        ) -> Result<Upgraded, sqlx::Error> {
            Ok(Upgraded::Duplicate)
        }

        async fn recent(&self, _since: DateTime<Utc>) -> Result<Vec<RecentDecision>, sqlx::Error> {
            Ok(Vec::new())
        }
    }

    #[test]
    fn announcements_that_are_not_traded_are_pruned_too() {
        let processor = OrderProcessor::new(
            LimitsBook::new(),
            Arc::new(NoStore),
            Arc::new(crate::handoff::NoopHandOff),
            Arc::new(crate::clock::ManualClock::new(at(0))),
            Duration::from_secs(900),
            Duration::from_secs(7200),
        );
        let receipt = |s: i64| Receipt {
            at: at(s),
            started: std::time::Instant::now(),
        };
        let mut not_an_order = input("report", "sv", 0);
        not_an_order.title = "Bolaget offentliggör delårsrapport".into();
        not_an_order.text = "Delårsrapport januari-september.".into();
        assert_eq!(
            processor.decide(&not_an_order, receipt(0)).err(),
            Some(OrderProcessed::NotAnOrder)
        );
        assert!(processor.tracker().seen.contains_key("report"));
        let later = 2 * 24 * 3600;
        let mut other = not_an_order.clone();
        other.news_id = "other".into();
        other.published_at = at(later);
        let _ = processor.decide(&other, receipt(later));
        let tracker = processor.tracker();
        assert!(
            !tracker.seen.contains_key("report"),
            "pruned without a trade"
        );
        assert!(tracker.seen.contains_key("other"));
    }

    /// NEX-362: a non-regulatory order press release read from an Inderes
    /// newsroom arrives as nordic-live builds it (source `mfn`, the Inderes id
    /// as news id, no tags, no URL) and is decided like an MFN one; MFN's copy
    /// of the same release (same id) is a duplicate, so one decision.
    #[test]
    fn an_inderes_order_press_release_is_decided_once_like_an_mfn_one() {
        let book = LimitsBook::new();
        book.set(
            HashMap::new(),
            [(("VWS".to_owned(), "XCSE".to_owned()), Some(Currency::DKK))]
                .into_iter()
                .collect(),
        );
        let inderes = SpecialEvent {
            ticker: "VWS".into(),
            exchange_mic: "XCSE".into(),
            event_type: "company_announcement".into(),
            occurred_at_unix_secs: at(0).timestamp(),
            description: "Vestas wins 68 MW order for landmark hybrid energy project in Denmark"
                .into(),
            source: "mfn".into(),
            source_id: "de87850d-9e3a-4d04-94eb-0b0180d81865".into(),
            lang: "en".into(),
            text: "Vestas has received a 68 MW order to supply and install wind turbines for a \
                   hybrid energy project in Denmark. The order includes a 20-year service \
                   agreement. Delivery is planned to begin in the second quarter of 2027."
                .into(),
            ..SpecialEvent::default()
        };
        let OrderClassified::Process(input) = classify(&inderes, &book) else {
            panic!("an Inderes release passes like an MFN one");
        };
        assert_eq!(input.url, None);

        let processor = OrderProcessor::new(
            book.clone(),
            Arc::new(NoStore),
            Arc::new(crate::handoff::NoopHandOff),
            Arc::new(crate::clock::ManualClock::new(at(5))),
            Duration::from_secs(900),
            Duration::from_secs(7200),
        );
        let receipt = |s: i64| Receipt {
            at: at(s),
            started: std::time::Instant::now(),
        };
        let pending = processor
            .decide(&input, receipt(5))
            .expect("an order is decided");
        assert_eq!(pending.decision().news_id, inderes.source_id);

        let mfn_copy = SpecialEvent {
            url: "https://mfn.se/ind/a/vestas-wind-systems/x-de87850d".into(),
            ..inderes
        };
        let OrderClassified::Process(copy) = classify(&mfn_copy, &book) else {
            panic!("MFN's copy passes too");
        };
        assert_eq!(
            processor.decide(&copy, receipt(30)).err(),
            Some(OrderProcessed::Duplicate)
        );
    }

    fn event(event_type: &str, source: &str, ticker: &str) -> SpecialEvent {
        SpecialEvent {
            ticker: ticker.into(),
            event_type: event_type.into(),
            occurred_at_unix_secs: 1_780_000_000,
            description: "AAA erhåller order värd 20 MSEK".into(),
            exchange_mic: "XSTO".into(),
            source: source.into(),
            source_id: "n1".into(),
            lang: "sv".into(),
            text: "AAA har erhållit en order.".into(),
            ..SpecialEvent::default()
        }
    }

    #[test]
    fn only_announcements_of_enabled_companies_pass() {
        let book = LimitsBook::new();
        book.set(
            HashMap::new(),
            [(("AAA".to_owned(), "XSTO".to_owned()), Some(Currency::SEK))]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            classify(&event("quarterly_report", "mfn", "AAA"), &book),
            OrderClassified::Ignore("event_type")
        );
        assert_eq!(
            classify(&event("company_announcement", "nasdaq", "AAA"), &book),
            OrderClassified::Ignore("source")
        );
        assert_eq!(
            classify(&event("company_announcement", "mfn", "BBB"), &book),
            OrderClassified::Ignore("not_enabled")
        );
        match classify(&event("company_announcement", "mfn", "AAA"), &book) {
            OrderClassified::Process(input) => {
                assert_eq!(input.title, "AAA erhåller order värd 20 MSEK");
                assert_eq!(input.home_currency, Some(Currency::SEK));
                assert_eq!(input.url, None, "an event without a URL");
            }
            other => panic!("{other:?}"),
        }
        let mut linked = event("company_announcement", "mfn", "AAA");
        linked.url = " https://mfn.se/a/aaa/order ".into();
        match classify(&linked, &book) {
            OrderClassified::Process(input) => {
                assert_eq!(input.url.as_deref(), Some("https://mfn.se/a/aaa/order"));
            }
            other => panic!("{other:?}"),
        }
    }
}
