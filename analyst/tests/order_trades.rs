//! Live order announcements (NEX-351) decided with the in-memory limits and
//! traded by the shared trade runner, with tokio's time paused: a quote book
//! fed by hand, a scripted request source, an in-memory trade store and an
//! in-memory order store that records when it is first called.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use analyst::orders::day::DayRow;
use analyst::orders::decide::Limits;
use analyst::orders::limits::ActiveLimits;
use analyst::orders::live::{
    NewOrderDecision, OrderDecision, OrderInput, OrderProcessed, OrderProcessor, OrderStore,
    RecentDecision, Stored, Upgraded,
};
use analyst::orders::Unit;
use analyst::orders::{Currency, OrderKind};
use analyst::quote_book::key;
use analyst::release::Receipt;
use analyst::{
    Clock, NewTrade, Quote, QuoteError, SessionsCache, TradeHandOff, TradeRunner, TradeSignal,
    TradeStatus, TradeStore,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use common::trading::{dec, quote, rig, sto, Rig};

#[derive(Default)]
struct FakeOrders {
    rows: Mutex<Vec<(i64, NewOrderDecision, Option<i64>)>>,
    upgrades: Mutex<Vec<(i64, OrderDecision)>>,
    first_call: Mutex<Option<Instant>>,
}

impl FakeOrders {
    fn touch(&self) {
        let mut first = self.first_call.lock().expect("lock");
        first.get_or_insert_with(Instant::now);
    }

    fn rows(&self) -> Vec<(i64, NewOrderDecision, Option<i64>)> {
        self.rows.lock().expect("lock").clone()
    }
}

#[async_trait]
impl OrderStore for FakeOrders {
    async fn insert(
        &self,
        decision: &NewOrderDecision,
        language_version_of: Option<i64>,
    ) -> Result<Stored, sqlx::Error> {
        self.touch();
        let mut rows = self.rows.lock().expect("lock");
        if rows.iter().any(|(_, d, _)| d.news_id == decision.news_id) {
            return Ok(Stored::Duplicate);
        }
        let id = i64::try_from(rows.len()).expect("small") + 1;
        rows.push((id, decision.clone(), language_version_of));
        Ok(Stored::Inserted(id))
    }

    async fn upgrade(
        &self,
        first: i64,
        upgraded: &NewOrderDecision,
        version: &NewOrderDecision,
    ) -> Result<Upgraded, sqlx::Error> {
        self.touch();
        self.upgrades
            .lock()
            .expect("lock")
            .push((first, upgraded.decision));
        self.insert(version, Some(first)).await?;
        Ok(Upgraded::Upgraded)
    }

    async fn recent(&self, _since: DateTime<Utc>) -> Result<Vec<RecentDecision>, sqlx::Error> {
        Ok(self
            .rows()
            .into_iter()
            .map(|(id, d, of)| RecentDecision {
                id,
                news_id: d.news_id,
                ticker: d.ticker,
                exchange_mic: d.exchange_mic,
                lang: d.lang,
                published_at: d.published_at,
                decision: d.decision.as_str().to_owned(),
                value: d.value,
                upgraded: false,
                is_version: of.is_some(),
            })
            .collect())
    }

    async fn day_rows(&self, since: NaiveDate) -> Result<Vec<DayRow>, sqlx::Error> {
        Ok(self
            .rows()
            .into_iter()
            .filter(|(_, d, of)| {
                of.is_none()
                    && matches!(d.decision, OrderDecision::Buy | OrderDecision::NoBuy)
                    && d.reaction_date.is_some_and(|day| day >= since)
            })
            .map(|(_, d, _)| DayRow {
                ticker: d.ticker,
                exchange_mic: d.exchange_mic,
                day: d.reaction_date.expect("filtered"),
                version_id: d.limits.as_ref().map(|l| l.version_id),
                news_id: d.news_id,
                counted: d
                    .converted_value
                    .filter(|_| d.kind == Some(OrderKind::Firm)),
                bought: d.decision == OrderDecision::Buy,
            })
            .collect())
    }
}

/// The runner's hand-off, timed: when it returns, the entry quote was read.
struct Timed {
    runner: TradeRunner,
    done: Arc<Mutex<Option<Instant>>>,
}

impl TradeHandOff for Timed {
    fn hand_off(&self, signal: TradeSignal) {
        self.runner.hand_off(signal);
        self.done
            .lock()
            .expect("lock")
            .get_or_insert_with(Instant::now);
    }
}

struct World {
    rig: Rig,
    store: Arc<FakeOrders>,
    processor: OrderProcessor,
    handed: Arc<Mutex<Option<Instant>>>,
}

const HOLD_MINUTES: u32 = 15;

fn limits() -> ActiveLimits {
    ActiveLimits {
        version_id: 7,
        version: 2,
        origin: "agent".into(),
        limits: Limits::new(
            Unit::Currency(Currency::SEK),
            dec("20000000"),
            None,
            HOLD_MINUTES,
            Vec::new(),
        ),
    }
}

fn processor(
    rig: &Rig,
    store: Arc<FakeOrders>,
    handed: Arc<Mutex<Option<Instant>>>,
) -> OrderProcessor {
    OrderProcessor::new(
        analyst::orders::limits::LimitsBook::new(),
        store,
        Arc::new(Timed {
            runner: rig.runner.clone(),
            done: handed,
        }),
        rig.clock.clone(),
        Duration::from_secs(15 * 60),
        Duration::from_secs(30 * 60),
    )
    .with_sessions(SessionsCache::new(common::trading::sessions()))
}

fn world(
    start: DateTime<Utc>,
    with_limits: bool,
    mics: &[&str],
    script: impl Fn(DateTime<Utc>) -> Result<Quote, QuoteError> + Send + Sync + 'static,
) -> World {
    let rig = rig(start, Duration::ZERO, 8, script);
    let store = Arc::new(FakeOrders::default());
    let handed = Arc::new(Mutex::new(None));
    let processor = processor(&rig, Arc::clone(&store), Arc::clone(&handed));
    let mut active = HashMap::new();
    let mut enabled = HashMap::new();
    for mic in mics {
        let company = ("AAA".to_owned(), (*mic).to_owned());
        if with_limits {
            active.insert(company.clone(), limits());
        }
        enabled.insert(company, Some(Currency::SEK));
    }
    processor.book().set(active, enabled);
    rig.book
        .set_standing(mics.iter().map(|mic| key("AAA", mic)).collect());
    World {
        rig,
        store,
        processor,
        handed,
    }
}

fn flat(
    bid: &'static str,
    ask: &'static str,
) -> impl Fn(DateTime<Utc>) -> Result<Quote, QuoteError> + Send + Sync {
    move |_| Ok(quote(bid, ask))
}

fn stream_up(w: &World, at: DateTime<Utc>) {
    w.rig.book.on_connected();
    w.rig.book.on_heartbeat(true);
    let mut q = quote("99.50", "100.00");
    q.saxo_last_updated = Some((at - ChronoDuration::seconds(20)).to_rfc3339());
    w.rig.book.apply(&key("AAA", "XSTO"), q, 1);
}

fn keep_alive(w: &World) -> tokio::task::JoinHandle<()> {
    let book = Arc::clone(&w.rig.book);
    tokio::spawn(async move {
        loop {
            book.on_heartbeat(true);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
}

fn announcement(
    news: &str,
    lang: &str,
    msek: Option<u32>,
    at: DateTime<Utc>,
    mic: &str,
) -> OrderInput {
    let (title, text) = match msek {
        Some(msek) => (
            format!("AAA erhåller order värd {msek} MSEK"),
            format!("AAA har erhållit en order från en kund. Ordervärdet uppgår till {msek} MSEK."),
        ),
        None => (
            "AAA erhåller order värd 230 MSEK och en beställning värd 235 MSEK".to_owned(),
            "AAA har erhållit två order från en kund i Europa.".to_owned(),
        ),
    };
    OrderInput {
        news_id: news.into(),
        ticker: "AAA".into(),
        exchange_mic: mic.into(),
        lang: lang.into(),
        title,
        url: None,
        text,
        published_at: at - ChronoDuration::milliseconds(800),
        home_currency: Some(Currency::SEK),
    }
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(5)).await;
}

async fn process(w: &World, input: &OrderInput) -> OrderProcessed {
    let receipt = Receipt::now(w.rig.clock.as_ref());
    w.processor.process(input, receipt).await
}

#[tokio::test(start_paused = true)]
async fn the_entry_price_is_read_before_any_database_call_and_within_the_budget() {
    let at = sto(11, 10, 11, 0, 0);
    let w = world(at, true, &["XSTO"], flat("1", "1"));
    stream_up(&w, at);
    let alive = keep_alive(&w);
    let input = announcement("n1", "sv", Some(25), at, "XSTO");
    let receipt = Receipt::now(w.rig.clock.as_ref());
    let pending = w.processor.decide(&input, receipt).expect("decided");
    let handed = w.handed.lock().expect("lock").expect("handed over");
    assert!(
        w.store.first_call.lock().expect("lock").is_none(),
        "no database call before the price is read"
    );
    let to_price = handed - receipt.started;
    assert!(to_price < Duration::from_millis(50), "{to_price:?}");
    assert_eq!(pending.decision().decision, OrderDecision::Buy);
    assert_eq!(
        w.processor.write(pending).await,
        OrderProcessed::Decided(OrderDecision::Buy)
    );
    let first_call = w.store.first_call.lock().expect("lock").expect("written");
    assert!(handed <= first_call);
    settle().await;
    let trade = w.rig.store.trade();
    assert_eq!(trade.order_decision_id, Some(1));
    assert_eq!(trade.decision_id, None);
    assert_eq!(trade.entry_at, Some(at), "the quote held at the decision");
    assert_eq!(trade.entry_ask, Some(dec("100.00")));
    assert_eq!(trade.entry_quote_source.as_deref(), Some("stream"));
    assert!(!trade.shadow);
    assert_eq!(trade.hold_minutes, Decimal::from(HOLD_MINUTES));
    assert_eq!(
        trade.exit_target_at,
        Some(at + ChronoDuration::minutes(i64::from(HOLD_MINUTES))),
        "the limits' hold, not HOLD"
    );
    assert!(w.rig.quotes.times().is_empty(), "no request");
    tokio::time::sleep(Duration::from_secs(20 * 60)).await;
    assert_eq!(w.rig.store.trade().status(), TradeStatus::Closed);
    assert!(
        w.rig.sink.messages().is_empty(),
        "an order trade is never sent on analyst.trades"
    );
    let stored = &w.store.rows()[0].1;
    assert_eq!(stored.limit_value, Some(dec("20000000")));
    assert_eq!(stored.converted_value, Some(dec("25000000")));
    assert_eq!(stored.limits.as_ref().map(|l| l.version_id), Some(7));
    assert!(stored
        .evidence
        .as_deref()
        .is_some_and(|e| e.contains("25 MSEK")));
    alive.abort();
}

use rust_decimal::Decimal;

#[tokio::test(start_paused = true)]
async fn a_re_sent_old_announcement_writes_no_row_and_opens_no_trade() {
    let at = sto(11, 10, 11, 0, 0);
    let w = world(at, true, &["XSTO"], flat("99.50", "100.00"));
    for (index, days) in [8, 30, 200].into_iter().enumerate() {
        let mut old = announcement(&format!("old{index}"), "sv", Some(50), at, "XSTO");
        old.published_at = at - ChronoDuration::days(days);
        let receipt = Receipt::now(w.rig.clock.as_ref());
        assert!(matches!(
            w.processor.decide(&old, receipt),
            Err(OrderProcessed::TooOld)
        ));
    }
    settle().await;
    assert!(w.store.rows().is_empty());
    assert!(w.rig.store.trades().is_empty());

    let mut week = announcement("week", "sv", Some(50), at, "XSTO");
    week.published_at = at - ChronoDuration::days(6);
    assert_eq!(
        process(&w, &week).await,
        OrderProcessed::Decided(OrderDecision::Stale),
        "between the two limits it is still recorded as stale"
    );
}

#[tokio::test(start_paused = true)]
async fn every_decision_has_its_trade_or_none() {
    let at = sto(11, 10, 11, 0, 0);
    let w = world(at, true, &["XSTO"], flat("99.50", "100.00"));
    assert_eq!(
        process(&w, &announcement("below", "sv", Some(10), at, "XSTO")).await,
        OrderProcessed::Decided(OrderDecision::NoBuy)
    );
    assert_eq!(
        process(&w, &announcement("unclear", "sv", None, at, "XSTO")).await,
        OrderProcessed::Decided(OrderDecision::Undetermined)
    );
    let mut stale = announcement("stale", "sv", Some(50), at, "XSTO");
    stale.published_at = at - ChronoDuration::minutes(20);
    assert_eq!(
        process(&w, &stale).await,
        OrderProcessed::Decided(OrderDecision::Stale)
    );
    let mut report = announcement("report", "sv", Some(50), at, "XSTO");
    report.title = "AAA offentliggör delårsrapport".into();
    report.text = "Delårsrapport januari-september.".into();
    assert_eq!(process(&w, &report).await, OrderProcessed::NotAnOrder);
    settle().await;
    let trades = w.rig.store.trades();
    assert_eq!(trades.len(), 2, "no_buy and undetermined are shadow-traded");
    assert!(trades.iter().all(|t| t.shadow));
    let decisions: Vec<&str> = w
        .store
        .rows()
        .iter()
        .map(|(_, d, _)| d.decision.as_str())
        .collect::<Vec<_>>()
        .into_iter()
        .collect();
    assert_eq!(decisions, ["no_buy", "undetermined", "stale"]);
}

#[tokio::test(start_paused = true)]
async fn a_company_without_limits_is_shadow_traded_for_hold() {
    let at = sto(11, 10, 11, 0, 0);
    let w = world(at, false, &["XSTO"], flat("99.50", "100.00"));
    assert_eq!(
        process(&w, &announcement("n1", "sv", Some(90), at, "XSTO")).await,
        OrderProcessed::Decided(OrderDecision::NoLimits)
    );
    settle().await;
    let trade = w.rig.store.trade();
    assert!(trade.shadow);
    assert_eq!(trade.hold_minutes, Decimal::from(30));
}

#[tokio::test(start_paused = true)]
async fn a_redelivery_gives_no_second_decision_also_after_a_restart() {
    let at = sto(11, 10, 11, 0, 0);
    let w = world(at, true, &["XSTO"], flat("99.50", "100.00"));
    let input = announcement("n1", "sv", Some(25), at, "XSTO");
    assert_eq!(
        process(&w, &input).await,
        OrderProcessed::Decided(OrderDecision::Buy)
    );
    assert_eq!(process(&w, &input).await, OrderProcessed::Duplicate);
    let handed = Arc::new(Mutex::new(None));
    let restarted = processor(&w.rig, Arc::clone(&w.store), handed);
    restarted.book().set(
        [(("AAA".to_owned(), "XSTO".to_owned()), limits())]
            .into_iter()
            .collect(),
        [(("AAA".to_owned(), "XSTO".to_owned()), Some(Currency::SEK))]
            .into_iter()
            .collect(),
    );
    assert_eq!(restarted.load_recent().await.expect("load"), 1);
    let receipt = Receipt::now(w.rig.clock.as_ref());
    assert_eq!(
        restarted.process(&input, receipt).await,
        OrderProcessed::Duplicate
    );
    settle().await;
    assert_eq!(w.rig.store.trades().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn language_versions_give_one_trade_and_upgrade_an_undetermined_first() {
    let at = sto(11, 10, 11, 0, 0);
    let w = world(at, true, &["XSTO"], flat("99.50", "100.00"));
    assert_eq!(
        process(&w, &announcement("sv-1", "sv", None, at, "XSTO")).await,
        OrderProcessed::Decided(OrderDecision::Undetermined)
    );
    let later = at + ChronoDuration::seconds(60);
    assert_eq!(
        process(&w, &announcement("en-1", "en", Some(25), later, "XSTO")).await,
        OrderProcessed::Upgraded(OrderDecision::Buy)
    );
    assert_eq!(
        w.store.upgrades.lock().expect("lock").clone(),
        [(1, OrderDecision::Buy)]
    );
    assert_eq!(
        process(&w, &announcement("fi-1", "fi", Some(25), later, "XSTO")).await,
        OrderProcessed::LanguageVersion,
        "upgraded once"
    );
    settle().await;
    assert_eq!(
        w.rig.store.trades().len(),
        1,
        "one trade for three versions"
    );

    assert_eq!(
        process(&w, &announcement("sv-2", "sv", Some(30), later, "XSTO")).await,
        OrderProcessed::Decided(OrderDecision::Buy),
        "the same language within a minute is a separate announcement"
    );
    settle().await;
    assert_eq!(w.rig.store.trades().len(), 2);
}

async fn single(
    start: DateTime<Utc>,
    mic: &str,
    script: impl Fn(DateTime<Utc>) -> Result<Quote, QuoteError> + Send + Sync + 'static,
) -> World {
    let w = world(start, true, &[mic], script);
    assert_eq!(
        process(&w, &announcement("n1", "sv", Some(25), start, mic)).await,
        OrderProcessed::Decided(OrderDecision::Buy)
    );
    settle().await;
    w
}

#[tokio::test(start_paused = true)]
async fn before_the_open_the_entry_is_at_the_open() {
    let w = single(sto(11, 10, 7, 30, 0), "XSTO", flat("99.50", "100.00")).await;
    assert_eq!(w.rig.store.trade().status(), TradeStatus::PendingEntry);
    tokio::time::sleep(Duration::from_secs(95 * 60)).await;
    let trade = w.rig.store.trade();
    assert_eq!(trade.entry_at, Some(sto(11, 10, 9, 0, 0)));
    assert_eq!(trade.exit_target_at, Some(sto(11, 10, 9, 15, 0)));
}

#[tokio::test(start_paused = true)]
async fn after_the_close_the_entry_is_at_the_next_open() {
    let w = single(sto(11, 10, 18, 0, 0), "XSTO", flat("99.50", "100.00")).await;
    tokio::time::sleep(Duration::from_secs(16 * 3600)).await;
    let trade = w.rig.store.trade();
    assert_eq!(trade.entry_at, Some(sto(11, 11, 9, 0, 0)));
}

#[tokio::test(start_paused = true)]
async fn on_a_half_day_the_hold_ends_before_the_early_close() {
    let w = single(sto(12, 24, 12, 50, 0), "XSTO", flat("99.50", "100.00")).await;
    let trade = w.rig.store.trade();
    assert_eq!(trade.entry_at, Some(sto(12, 24, 12, 50, 0)));
    assert_eq!(
        trade.exit_target_at,
        Some(sto(12, 24, 12, 55, 0)),
        "capped at the 13:00 close minus the buffer"
    );
}

#[tokio::test(start_paused = true)]
async fn an_unknown_calendar_takes_no_quote() {
    let w = single(sto(11, 10, 11, 0, 0), "XOSL", flat("99.50", "100.00")).await;
    assert_eq!(w.rig.store.trade().status(), TradeStatus::CalendarUnknown);
    assert!(w.rig.quotes.times().is_empty());
}

#[tokio::test(start_paused = true)]
async fn no_quote_ends_as_no_entry_quote() {
    let w = single(sto(11, 10, 11, 0, 0), "XSTO", |_| Err(QuoteError::NotFound)).await;
    tokio::time::sleep(Duration::from_secs(6 * 60)).await;
    assert_eq!(w.rig.store.trade().status(), TradeStatus::NoEntryQuote);
}

#[tokio::test(start_paused = true)]
async fn a_stale_fallback_quote_is_refused() {
    let start = sto(11, 10, 11, 0, 0);
    let rig_world = world(start, true, &["XSTO"], flat("99.50", "100.00"));
    rig_world.rig.quotes.set_age(Duration::from_secs(2 * 3600));
    assert_eq!(
        process(
            &rig_world,
            &announcement("n1", "sv", Some(25), start, "XSTO")
        )
        .await,
        OrderProcessed::Decided(OrderDecision::Buy)
    );
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(
        rig_world.rig.store.trade().status(),
        TradeStatus::QuoteTooOld
    );
}

#[tokio::test(start_paused = true)]
async fn a_restart_keeps_the_trades_own_hold() {
    let start = sto(11, 10, 8, 0, 0);
    let w = world(start, true, &["XSTO"], flat("99.50", "100.00"));
    w.rig
        .store
        .create_trade(&NewTrade {
            decision_id: None,
            order_decision_id: Some(9),
            ticker: "AAA".into(),
            exchange_mic: "XSTO".into(),
            decision: "buy".into(),
            published_at: start,
            hold_minutes: Decimal::from(HOLD_MINUTES),
            entry_target_at: Some(sto(11, 10, 9, 0, 0)),
            status: TradeStatus::PendingEntry,
            trace_id: None,
            release_traceparent: None,
        })
        .await
        .expect("seed")
        .expect("created");
    assert_eq!(w.rig.runner.resume().await.expect("resume"), 1);
    tokio::time::sleep(Duration::from_secs(61 * 60)).await;
    let trade = w.rig.store.trade();
    assert_eq!(trade.entry_at, Some(sto(11, 10, 9, 0, 0)));
    assert_eq!(
        trade.exit_target_at,
        Some(sto(11, 10, 9, 15, 0)),
        "15 minutes from the stored trade, not HOLD"
    );
    assert!(w.rig.sink.messages().is_empty());
}

#[tokio::test(start_paused = true)]
async fn changed_limits_apply_to_the_next_announcement_only() {
    let at = sto(11, 10, 11, 0, 0);
    let w = world(at, true, &["XSTO"], flat("99.50", "100.00"));
    process(&w, &announcement("n1", "sv", Some(25), at, "XSTO")).await;
    let mut changed = limits();
    changed.limits.hold_minutes = 45;
    changed.limits.min_firm_value = dec("30000000");
    w.processor.book().set(
        [(("AAA".to_owned(), "XSTO".to_owned()), changed)]
            .into_iter()
            .collect(),
        [(("AAA".to_owned(), "XSTO".to_owned()), Some(Currency::SEK))]
            .into_iter()
            .collect(),
    );
    assert_eq!(
        process(&w, &announcement("n2", "sv", Some(25), at, "XSTO")).await,
        OrderProcessed::Decided(OrderDecision::NoBuy)
    );
    settle().await;
    let trades = w.rig.store.trades();
    assert_eq!(
        trades[0].hold_minutes,
        Decimal::from(HOLD_MINUTES),
        "the open trade keeps its hold"
    );
    assert_eq!(trades[1].hold_minutes, Decimal::from(45));
}

fn mw_announcement(news: &str, mw: u32, at: DateTime<Utc>) -> OrderInput {
    OrderInput {
        title: format!("AAA erhåller order på {mw} MW i Tyskland"),
        text: format!("AAA har erhållit en fast order på {mw} MW med V150-4,2 MW turbiner."),
        ..announcement(news, "sv", Some(1), at, "XSTO")
    }
}

#[tokio::test(start_paused = true)]
async fn limits_in_mw_decide_on_the_megawatts_read() {
    let at = sto(11, 10, 11, 0, 0);
    let w = world(at, true, &["XSTO"], flat("99.50", "100.00"));
    let mut active = limits();
    active.limits = Limits::new(Unit::Mw, dec("250"), None, HOLD_MINUTES, Vec::new());
    w.processor.book().set(
        [(("AAA".to_owned(), "XSTO".to_owned()), active)]
            .into_iter()
            .collect(),
        [(("AAA".to_owned(), "XSTO".to_owned()), Some(Currency::SEK))]
            .into_iter()
            .collect(),
    );
    for (news, input, expected) in [
        ("big", mw_announcement("", 293, at), OrderDecision::Buy),
        ("at", mw_announcement("", 250, at), OrderDecision::Buy),
        ("small", mw_announcement("", 68, at), OrderDecision::NoBuy),
        (
            "money",
            announcement("", "sv", Some(900), at, "XSTO"),
            OrderDecision::Undetermined,
        ),
    ] {
        tokio::time::advance(Duration::from_secs(180)).await;
        let input = OrderInput {
            news_id: news.into(),
            published_at: w.rig.clock.now() - ChronoDuration::milliseconds(800),
            ..input
        };
        assert_eq!(
            process(&w, &input).await,
            OrderProcessed::Decided(expected),
            "{news}"
        );
    }
    settle().await;
    let rows = w.store.rows();
    let row = |news: &str| {
        rows.iter()
            .map(|(_, d, _)| d)
            .find(|d| d.news_id == news)
            .expect("row")
            .clone()
    };
    let big = row("big");
    assert_eq!(
        big.value,
        Some(analyst::orders::Quantity {
            amount: dec("293"),
            unit: analyst::orders::Unit::Mw
        })
    );
    assert_eq!(big.limit_value, Some(dec("250")));
    assert_eq!(big.converted_value, Some(dec("293")));
    assert_eq!(
        big.evidence.as_deref(),
        Some("AAA erhåller order på 293 MW i Tyskland")
    );
    assert_eq!(row("at").reason, "at_or_above_limit");
    assert_eq!(row("small").reason, "below_limit");
    assert_eq!(
        row("money").reason,
        "no_fx_rate",
        "an order in SEK has no rate to MW"
    );
}

const DAY_LIMIT: &str = "500";

/// The world with limits of 500 MW alone and `day` MW for the day's orders.
fn day_world(at: DateTime<Utc>, day: Option<&str>) -> World {
    let w = world(at, true, &["XSTO"], flat("99.50", "100.00"));
    set_limits(&w.processor, 7, day);
    w
}

fn set_limits(processor: &OrderProcessor, version_id: i64, day: Option<&str>) {
    let mut active = limits();
    active.version_id = version_id;
    active.limits = Limits::new(Unit::Mw, dec("500"), None, HOLD_MINUTES, Vec::new())
        .with_min_day_value(day.map(dec));
    let company = ("AAA".to_owned(), "XSTO".to_owned());
    processor.book().set(
        [(company.clone(), active)].into_iter().collect(),
        [(company, Some(Currency::SEK))].into_iter().collect(),
    );
}

/// Processes an order of `mw` MW published now, three minutes after the last.
async fn next_order(w: &World, news: &str, mw: u32) -> NewOrderDecision {
    tokio::time::advance(Duration::from_secs(180)).await;
    let now = w.rig.clock.now();
    process(w, &mw_announcement(news, mw, now)).await;
    settle().await;
    row_of(w, news)
}

fn row_of(w: &World, news: &str) -> NewOrderDecision {
    w.store
        .rows()
        .into_iter()
        .map(|(_, d, _)| d)
        .find(|d| d.news_id == news)
        .unwrap_or_else(|| panic!("no row {news}"))
}

#[tokio::test(start_paused = true)]
async fn the_days_orders_together_are_bought_at_the_one_that_crosses() {
    let at = sto(11, 10, 11, 0, 0);
    let w = day_world(at, Some(DAY_LIMIT));
    for (news, mw) in [("n1", 100), ("n2", 150)] {
        let row = next_order(&w, news, mw).await;
        assert_eq!(
            (row.decision, row.reason.as_str()),
            (OrderDecision::NoBuy, "below_limit")
        );
    }
    let crossing = next_order(&w, "n3", 300).await;
    assert_eq!(
        (crossing.decision, crossing.reason.as_str()),
        (OrderDecision::Buy, "day_total")
    );
    assert_eq!(crossing.day_total, Some(dec("550")));
    assert_eq!(crossing.limit_value, Some(dec(DAY_LIMIT)));
    assert_eq!(crossing.converted_value, Some(dec("300")), "its own size");
    assert_eq!(
        crossing.reaction_date,
        NaiveDate::from_ymd_opt(2026, 11, 10)
    );
    let evidence = crossing.evidence.clone().expect("evidence");
    assert!(
        evidence.starts_with("day total 550 MW: n1 100 + n2 150 + n3 300. "),
        "{evidence}"
    );
    let after = next_order(&w, "n4", 600).await;
    assert_eq!(
        (after.decision, after.reason.as_str()),
        (OrderDecision::NoBuy, "already_bought_today")
    );
    assert_eq!(after.day_total, Some(dec("1150")), "still recorded");
    settle().await;
    let buys: Vec<_> = w
        .rig
        .store
        .trades()
        .into_iter()
        .filter(|t| !t.shadow)
        .collect();
    assert_eq!(buys.len(), 1, "one buy a day");
    assert_eq!(
        buys[0].entry_at,
        Some(crossing.decided_at),
        "entered at the crossing announcement"
    );
    assert_eq!(buys[0].hold_minutes, Decimal::from(HOLD_MINUTES));
}

#[tokio::test(start_paused = true)]
async fn without_a_day_limit_nothing_is_summed_or_capped() {
    let w = day_world(sto(11, 10, 11, 0, 0), None);
    for (news, mw, reason) in [
        ("n1", 300, "below_limit"),
        ("n2", 300, "below_limit"),
        ("n3", 600, "at_or_above_limit"),
        ("n4", 700, "at_or_above_limit"),
    ] {
        let row = next_order(&w, news, mw).await;
        assert_eq!((row.reason.as_str(), row.day_total), (reason, None));
    }
}

#[tokio::test(start_paused = true)]
async fn an_order_after_the_close_counts_toward_the_next_trading_day() {
    let w = day_world(sto(11, 10, 17, 20, 0), Some(DAY_LIMIT));
    next_order(&w, "n1", 300).await;
    tokio::time::advance(Duration::from_secs(3600)).await;
    let evening = next_order(&w, "n2", 300).await;
    assert_eq!(evening.reason, "below_limit", "300 the next day, not 600");
    assert_eq!(evening.day_total, Some(dec("300")));
    assert_eq!(evening.reaction_date, NaiveDate::from_ymd_opt(2026, 11, 11));
    tokio::time::advance(Duration::from_secs(14 * 3600)).await;
    let morning = next_order(&w, "n3", 250).await;
    assert_eq!(morning.reason, "day_total", "the evening's 300 and 250");
}

#[tokio::test(start_paused = true)]
async fn a_language_version_counts_once_and_an_upgrade_counts_then() {
    let w = day_world(sto(11, 10, 11, 0, 0), Some(DAY_LIMIT));
    next_order(&w, "n1", 300).await;
    let twin = OrderInput {
        lang: "en".into(),
        ..mw_announcement("n1en", 300, w.rig.clock.now())
    };
    assert_eq!(process(&w, &twin).await, OrderProcessed::LanguageVersion);
    tokio::time::advance(Duration::from_secs(180)).await;
    let unread = announcement("n2", "sv", None, w.rig.clock.now(), "XSTO");
    assert_eq!(
        process(&w, &unread).await,
        OrderProcessed::Decided(OrderDecision::Undetermined)
    );
    let readable = OrderInput {
        lang: "en".into(),
        ..mw_announcement("n2en", 200, w.rig.clock.now())
    };
    assert_eq!(
        process(&w, &readable).await,
        OrderProcessed::Upgraded(OrderDecision::Buy),
        "300 and the upgraded 200"
    );
    let upgraded = row_of(&w, "n2en");
    assert_eq!(upgraded.reason, "day_total");
    assert!(
        upgraded
            .evidence
            .as_deref()
            .is_some_and(|e| e.contains("n1 300 + n2 200")),
        "the first version is what counts: {:?}",
        upgraded.evidence
    );
}

#[tokio::test(start_paused = true)]
async fn a_replay_and_a_stale_announcement_add_nothing() {
    let w = day_world(sto(11, 10, 11, 0, 0), Some(DAY_LIMIT));
    let first = mw_announcement("n1", 300, w.rig.clock.now());
    process(&w, &first).await;
    assert_eq!(process(&w, &first).await, OrderProcessed::Duplicate);
    let mut stale = mw_announcement("old", 300, w.rig.clock.now());
    stale.published_at -= ChronoDuration::minutes(20);
    assert_eq!(
        process(&w, &stale).await,
        OrderProcessed::Decided(OrderDecision::Stale)
    );
    let next = next_order(&w, "n2", 100).await;
    assert_eq!(next.day_total, Some(dec("400")));
}

#[tokio::test(start_paused = true)]
async fn a_restart_rebuilds_the_sum_and_remembers_the_buy() {
    let mut w = day_world(sto(11, 10, 11, 0, 0), Some(DAY_LIMIT));
    next_order(&w, "n1", 100).await;
    next_order(&w, "n2", 150).await;
    let restart = |w: &mut World| {
        w.processor = processor(&w.rig, Arc::clone(&w.store), Arc::clone(&w.handed));
        set_limits(&w.processor, 7, Some(DAY_LIMIT));
    };
    restart(&mut w);
    w.processor.load_recent().await.expect("load");
    let crossing = next_order(&w, "n3", 300).await;
    assert_eq!(crossing.reason, "day_total");
    assert_eq!(crossing.day_total, Some(dec("550")));
    restart(&mut w);
    w.processor.load_recent().await.expect("load");
    assert_eq!(
        next_order(&w, "n4", 900).await.reason,
        "already_bought_today"
    );
}

#[tokio::test(start_paused = true)]
async fn a_new_limit_version_starts_its_own_sum() {
    let w = day_world(sto(11, 10, 11, 0, 0), Some(DAY_LIMIT));
    next_order(&w, "n1", 400).await;
    set_limits(&w.processor, 8, Some(DAY_LIMIT));
    let under_new = next_order(&w, "n2", 400).await;
    assert_eq!(under_new.reason, "below_limit");
    assert_eq!(under_new.day_total, Some(dec("400")));
}

#[tokio::test(start_paused = true)]
async fn a_day_total_buy_reads_its_price_within_the_budget_and_before_the_database() {
    let at = sto(11, 10, 11, 0, 0);
    let w = day_world(at, Some(DAY_LIMIT));
    stream_up(&w, at);
    let alive = keep_alive(&w);
    let first = w
        .processor
        .decide(
            &mw_announcement("n1", 300, at),
            Receipt::now(w.rig.clock.as_ref()),
        )
        .expect("decided");
    assert_eq!(first.decision().decision, OrderDecision::NoBuy);
    *w.handed.lock().expect("lock") = None;
    let receipt = Receipt::now(w.rig.clock.as_ref());
    let crossing = w
        .processor
        .decide(&mw_announcement("n2", 300, at), receipt)
        .expect("decided");
    let handed = w.handed.lock().expect("lock").expect("handed over");
    assert_eq!(crossing.decision().reason, "day_total");
    assert!(
        w.store.first_call.lock().expect("lock").is_none(),
        "the sum is in memory, also before the first order is written"
    );
    let to_price = handed - receipt.started;
    assert!(to_price < Duration::from_millis(50), "{to_price:?}");
    alive.abort();
}
