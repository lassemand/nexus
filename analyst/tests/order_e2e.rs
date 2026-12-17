//! Order trading end to end against a real Postgres (NEX-354): a company is
//! enabled, its setup run uploads a proposal that the checks activate, then
//! recorded MFN announcements (`tests/orders/`) are decided by the live
//! processor, stored, and traded by the shared trade runner on the real
//! store until the trades close. Kafka, quotes and Claude are test doubles:
//! the processor is called directly, quotes come from a per-company price
//! table, and the setup Job is a fake launcher whose upload the test makes.
//!
//! Time: the database work runs in real time; tokio's clock is paused only
//! to jump over the wait for an entry or an exit while no database call is
//! in flight, and resumed before the woken tasks write.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use analyst::orders::checks::CheckSettings;
use analyst::orders::job::OrderJobLauncher;
use analyst::orders::limits::{OrderLimits, OrderSettings, RunHooks};
use analyst::orders::live::{
    OrderDecision, OrderInput, OrderProcessed, OrderProcessor, PgOrderStore,
};
use analyst::orders::runs::{OrderRun, OrderRuns};
use analyst::orders::setup::OrderLimitScheduler;
use analyst::orders::upload::UploadState;
use analyst::orders::Currency;
use analyst::release::Receipt;
use analyst::scheduler::{LaunchError, LaunchInfo};
use analyst::{
    Clock, DecisionHandle, DecisionKind, Persisted, Quote, QuoteError, QuoteSource, SessionsCache,
    Store, TokioClock, TradeHandOff, TradeRunner,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use common::trading::{dec, sessions, settings, signal, sto, MemSink};
use common::{date, utc, World};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use tokio::sync::Notify;

fn token(run_id: i64) -> String {
    format!("token-{run_id}")
}

#[derive(Default)]
struct FakeLauncher {
    launched: Mutex<Vec<OrderRun>>,
}

#[async_trait]
impl OrderJobLauncher for FakeLauncher {
    async fn launch(&self, run: &OrderRun, _input: &str) -> Result<LaunchInfo, LaunchError> {
        self.launched.lock().expect("lock").push(run.clone());
        Ok(LaunchInfo {
            job_name: Some(format!("analyst-order-limits-{}-e2e", run.id)),
            upload_token_hash: Some(hex::encode(Sha256::digest(token(run.id).as_bytes()))),
            image: Some("prep:e2e".to_owned()),
        })
    }

    async fn delete(&self, _name: &str) -> Result<(), LaunchError> {
        Ok(())
    }
}

/// A company's bid and ask before the switch, and from then on.
type PriceTable = HashMap<String, ((&'static str, &'static str), (&'static str, &'static str))>;

/// Saxo's quotes, per company: the `before` bid and ask until `switch`, the
/// `after` ones from then on, stamped with the time they are read.
struct Prices {
    clock: Arc<dyn Clock>,
    table: PriceTable,
    switch: DateTime<Utc>,
}

#[async_trait]
impl QuoteSource for Prices {
    async fn quote(&self, ticker: &str, _mic: &str) -> Result<Quote, QuoteError> {
        let now = self.clock.now();
        let (before, after) = self.table.get(ticker).ok_or(QuoteError::NotFound)?;
        let (bid, ask) = if now < self.switch { before } else { after };
        Ok(Quote {
            bid: Some(dec(bid)),
            ask: Some(dec(ask)),
            bid_type: Some("Tradable".into()),
            ask_type: Some("Tradable".into()),
            delayed_minutes: Some(0),
            currency: Some("SEK".into()),
            saxo_last_updated: Some(now.to_rfc3339()),
        })
    }
}

struct Rig {
    w: World,
    clock: Arc<TokioClock>,
    orders: OrderLimits,
    processor: OrderProcessor,
    runner: TradeRunner,
    sink: Arc<MemSink>,
}

/// Six past orders in March 2026 for the checks (10 to 60 MSEK, moving -1, 2,
/// 3, 4, -2 and 6 %): a 20 MSEK limit buys the last five, mean 2.6 %.
async fn history(w: &World, ticker: &str) {
    for (day, msek, pct) in [
        (2, 10, "-1"),
        (3, 20, "2"),
        (4, 30, "3"),
        (5, 40, "4"),
        (6, 50, "-2"),
        (9, 60, "6"),
    ] {
        sqlx::query(
            "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, status, source,
                 source_id, lang, description, body_text, release_session, reaction_date, base_date,
                 move_pct, data_status, needs_review)
             VALUES ($1, 'XSTO', 'company_announcement', $2, 'occurred', 'mfn', $3, 'sv', $4, $5,
                     'pre_open', $6, $6 - 1, $7, 'ok', FALSE)",
        )
        .bind(ticker)
        .bind(utc(2026, 3, day, 7, 0))
        .bind(format!("{ticker}-past-{day}"))
        .bind(format!("{ticker} erhåller order värd {msek} MSEK"))
        .bind(format!(
            "{ticker} har erhållit en order från en kund. Ordervärdet uppgår till {msek} MSEK."
        ))
        .bind(date(2026, 3, day))
        .bind(dec(pct))
        .execute(&w.signal_writer)
        .await
        .expect("past order");
    }
}

async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..400 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{what} did not happen within 10 s");
}

/// Jumps tokio's clock (and so the rig's) forward by `by` while nothing
/// waits on the database, then lets the woken tasks run in real time.
async fn jump(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

impl Rig {
    /// Companies registered and enabled at `start`; `limits` gives each its
    /// firm limit in SEK. Prices per company as in [`Prices`].
    async fn new(
        pool: PgPool,
        start: DateTime<Utc>,
        limits: &[(&str, &str)],
        prices: PriceTable,
        switch: DateTime<Utc>,
    ) -> Rig {
        let w = World::new(pool, start).await;
        let clock = Arc::new(TokioClock::starting_at(start));
        let runs = OrderRuns::new(w.analyst.clone());
        let launcher = Arc::new(FakeLauncher::default());
        let sessions_cache = SessionsCache::new(sessions());
        let orders = OrderLimits::new(
            w.analyst.clone(),
            w.signal.clone(),
            sessions_cache.clone(),
            None,
            clock.clone(),
            OrderSettings {
                checks: CheckSettings::default(),
                refresh: Duration::from_secs(1),
                close_buffer: Duration::from_secs(5 * 60),
            },
        )
        .with_runs(RunHooks {
            runs: runs.clone(),
            wake: Arc::new(Notify::new()),
            launcher: launcher.clone() as Arc<dyn OrderJobLauncher>,
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("listener");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let app = analyst::orders::upload::router(UploadState {
            runs: runs.clone(),
            limits: orders.clone(),
            pause: None,
            clock: clock.clone(),
        });
        tokio::spawn(async move {
            analyst::testrun::admin::serve_router(listener, app, std::future::pending())
                .await
                .expect("serve");
        });
        let scheduler = OrderLimitScheduler::new(
            runs.clone(),
            orders.clone(),
            w.signal.clone(),
            None,
            launcher.clone() as Arc<dyn OrderJobLauncher>,
            clock.clone(),
            10,
            Duration::from_secs(10),
        );
        let client = reqwest::Client::new();
        for (ticker, _) in limits {
            w.add_company(ticker, "XSTO").await;
            history(&w, ticker).await;
            assert!(orders.enable(ticker, "XSTO").await.expect("enable"));
        }
        assert_eq!(
            scheduler.pass().await.expect("pass").started,
            limits.len() as u32
        );
        let launched = launcher.launched.lock().expect("lock").clone();
        for run in launched {
            let limit = limits
                .iter()
                .find(|(t, _)| *t == run.ticker)
                .map(|(_, l)| *l)
                .expect("a limit");
            let response = client
                .post(format!("{base}/order-limits"))
                .bearer_auth(token(run.id))
                .json(&json!({
                    "limits": {
                        "currency": "SEK",
                        "min_firm_value": limit,
                        "min_framework_value": null,
                        "hold_minutes": 120,
                        "fx_rates": [{"from": "EUR", "rate": "11.50",
                                      "as_of": (start - ChronoDuration::days(1)).date_naive().to_string(),
                                      "source": "ECB reference rate"}],
                        "rationale": "orders above the limit moved the share; in-sample",
                        "sources": ["https://example.com/annual-report"]
                    },
                    "stats": {"turns": 3}
                }))
                .send()
                .await
                .expect("upload");
            let status = response.status().as_u16();
            let body: Value = response.json().await.expect("json");
            assert_eq!(status, 201, "{}: {body}", run.ticker);
            assert_eq!(body["status"], "active", "{}: {body}", run.ticker);
        }
        orders.reload().await.expect("reload");
        let sink = Arc::new(MemSink::default());
        let runner = TradeRunner::new(
            Arc::new(Store::new(w.analyst.clone())),
            sessions_cache,
            Arc::new(Prices {
                clock: clock.clone(),
                table: prices,
                switch,
            }),
            sink.clone(),
            clock.clone(),
            settings(8),
        );
        let processor = OrderProcessor::new(
            orders.book(),
            Arc::new(PgOrderStore::new(w.analyst.clone())),
            Arc::new(runner.clone()) as Arc<dyn TradeHandOff>,
            clock.clone(),
            Duration::from_secs(15 * 60),
            Duration::from_secs(30 * 60),
        );
        Rig {
            w,
            clock,
            orders,
            processor,
            runner,
            sink,
        }
    }

    async fn send(&self, input: &OrderInput) -> OrderProcessed {
        let receipt = Receipt::now(self.clock.as_ref());
        self.processor.process(input, receipt).await
    }

    async fn trades(&self) -> Vec<Trade> {
        sqlx::query(
            "SELECT d.news_id, d.ticker, t.status, t.shadow, t.entry_at, t.entry_ask, t.exit_bid,
                    t.pnl_pct, t.exit_target_at, t.hold_minutes
             FROM sim_trades t JOIN order_decisions d ON d.id = t.order_decision_id
             ORDER BY d.id",
        )
        .fetch_all(&self.w.analyst)
        .await
        .expect("trades")
        .into_iter()
        .map(|row| Trade {
            news_id: row.get("news_id"),
            ticker: row.get("ticker"),
            status: row.get("status"),
            shadow: row.get("shadow"),
            entry_at: row.get("entry_at"),
            entry_ask: row.get("entry_ask"),
            exit_bid: row.get("exit_bid"),
            pnl_pct: row.get("pnl_pct"),
            exit_target_at: row.get("exit_target_at"),
            hold_minutes: row.get("hold_minutes"),
        })
        .collect()
    }

    async fn all_with(&self, count: usize, status: &str) -> bool {
        let trades = self.trades().await;
        trades.len() == count && trades.iter().all(|t| t.status == status)
    }
}

#[derive(Debug, Clone)]
struct Trade {
    news_id: String,
    ticker: String,
    status: String,
    shadow: bool,
    entry_at: Option<DateTime<Utc>>,
    entry_ask: Option<Decimal>,
    exit_bid: Option<Decimal>,
    pnl_pct: Option<Decimal>,
    exit_target_at: Option<DateTime<Utc>>,
    hold_minutes: Decimal,
}

/// A recorded release from `tests/orders/` as `ticker`'s announcement
/// `news_id`, published at `at`.
fn recorded(fixture: &str, news_id: &str, ticker: &str, at: DateTime<Utc>) -> OrderInput {
    let path = format!(
        "{}/tests/orders/{fixture}.release.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let release: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("fixture")).expect("json");
    OrderInput {
        news_id: news_id.to_owned(),
        ticker: ticker.to_owned(),
        exchange_mic: "XSTO".to_owned(),
        lang: release["lang"].as_str().unwrap_or("").to_owned(),
        title: release["title"].as_str().expect("title").to_owned(),
        url: Some(format!("https://mfn.se/a/{fixture}")),
        text: release["text"].as_str().expect("text").to_owned(),
        published_at: at,
        home_currency: Some(Currency::SEK),
    }
}

async fn decision_row(pool: &PgPool, news_id: &str) -> sqlx::postgres::PgRow {
    sqlx::query(
        "SELECT decision, reason, kind, value_amount, value_currency, limit_value, converted_value,
                fx_rate, limit_version_id, parse_reason, language_version_of, url, evidence
         FROM order_decisions WHERE news_id = $1",
    )
    .bind(news_id)
    .fetch_one(pool)
    .await
    .unwrap_or_else(|e| panic!("{news_id}: {e}"))
}

/// The whole path at 10:00 on a Tuesday in Stockholm, the market open. The
/// announcements are published at least 120 s apart, except the Finnish and
/// English versions of one release (40 s apart): within 120 s, two
/// announcements of one company in different languages whose values do not
/// conflict are one announcement.
///
/// Prices are per company and change 60 minutes after the start, so every
/// entry (at once) gets the first quote and every exit (after the limits'
/// 120-minute hold) the second. Worked out by hand:
///
/// * `AAA`: entry at the ask 101.25, exit at the bid 104.80. Per share
///   104.80 - 101.25 = 3.55; 3.55 / 101.25 = 0.0350617..., so +3.5062 %.
/// * `BBB` (a shadow trade of the order just below its limit): entry at the
///   ask 20.00, exit at the bid 19.10. Per share -0.90; -0.90 / 20.00 =
///   -0.045, so -4.5000 %: a losing trade.
/// * The report trade of `RPT` runs beside them on the same runner with
///   `HOLD` (30 minutes) and is the only one sent on `analyst.trades`.
#[sqlx::test]
async fn recorded_announcements_are_decided_stored_and_traded_to_the_close(pool: PgPool) {
    let start = sto(11, 10, 10, 0, 0);
    let prices: HashMap<_, _> = [
        (
            "AAA".to_owned(),
            (("101.00", "101.25"), ("104.80", "105.00")),
        ),
        ("BBB".to_owned(), (("19.90", "20.00"), ("19.10", "19.20"))),
        ("RPT".to_owned(), (("49.90", "50.00"), ("51.00", "51.10"))),
    ]
    .into_iter()
    .collect();
    let rig = Rig::new(
        pool.clone(),
        start,
        &[("AAA", "20000000"), ("BBB", "20000001")],
        prices,
        start + ChronoDuration::minutes(60),
    )
    .await;
    let version_of = |ticker: &str| {
        rig.orders
            .book()
            .get(ticker, "XSTO")
            .map(|a| a.version_id)
            .expect("active limits")
    };
    let (aaa_version, bbb_version) = (version_of("AAA"), version_of("BBB"));

    let report_decision: i64 = sqlx::query_scalar(
        "INSERT INTO decisions (news_id, ticker, exchange_mic, lang, published_at, received_at, decided_at, decision)
         VALUES ('report-1', 'RPT', 'XSTO', 'en', $1, $1, $1, 'buy') RETURNING id",
    )
    .bind(start)
    .fetch_one(&pool)
    .await
    .expect("report decision");
    let mut report = signal(report_decision, "RPT", "XSTO", DecisionKind::Buy, start);
    report.persisted = DecisionHandle::ready(Persisted {
        id: report_decision,
        kind: DecisionKind::Buy,
    });
    rig.runner.hand_off(report);

    let before = |minutes: i64, seconds: i64| {
        start - ChronoDuration::minutes(minutes) - ChronoDuration::seconds(seconds)
    };
    let cases = [
        (
            recorded("invisio-25413f04", "buy-93", "AAA", before(13, 0)),
            OrderProcessed::Decided(OrderDecision::Buy),
        ),
        (
            recorded("clavister-89020e1e", "at-limit", "AAA", before(10, 30)),
            OrderProcessed::Decided(OrderDecision::Buy),
        ),
        (
            recorded("clavister-89020e1e", "below-limit", "BBB", before(10, 30)),
            OrderProcessed::Decided(OrderDecision::NoBuy),
        ),
        (
            recorded("vow-e776877f", "eur", "AAA", before(8, 0)),
            OrderProcessed::Decided(OrderDecision::Buy),
        ),
        (
            recorded("invisio-49afbbd2", "framework", "AAA", before(5, 30)),
            OrderProcessed::Decided(OrderDecision::NoBuy),
        ),
        (
            recorded("invisio-fea79fa4", "unreadable", "AAA", before(3, 0)),
            OrderProcessed::Decided(OrderDecision::Undetermined),
        ),
        (
            recorded(
                "enersense-international-137aab70",
                "fi-version",
                "AAA",
                before(0, 55),
            ),
            OrderProcessed::Decided(OrderDecision::Buy),
        ),
        (
            recorded(
                "enersense-international-72ec9e61",
                "en-version",
                "AAA",
                before(0, 15),
            ),
            OrderProcessed::LanguageVersion,
        ),
        (
            recorded("invisio-25413f04", "buy-93", "AAA", before(13, 0)),
            OrderProcessed::Duplicate,
        ),
    ];
    for (input, expected) in &cases {
        assert_eq!(&rig.send(input).await, expected, "{}", input.news_id);
    }

    let at_limit = decision_row(&pool, "at-limit").await;
    assert_eq!(
        at_limit.get::<String, _>("decision"),
        "buy",
        "exactly at the limit is a buy"
    );
    assert_eq!(at_limit.get::<Decimal, _>("value_amount"), dec("20000000"));
    assert_eq!(at_limit.get::<Decimal, _>("limit_value"), dec("20000000"));
    assert_eq!(
        at_limit.get::<Option<i64>, _>("limit_version_id"),
        Some(aaa_version)
    );
    let below = decision_row(&pool, "below-limit").await;
    assert_eq!(below.get::<String, _>("decision"), "no_buy");
    assert_eq!(below.get::<String, _>("reason"), "below_limit");
    assert_eq!(
        below.get::<Decimal, _>("limit_value"),
        dec("20000001"),
        "1 SEK above the order"
    );
    assert_eq!(
        below.get::<Option<i64>, _>("limit_version_id"),
        Some(bbb_version)
    );
    let eur = decision_row(&pool, "eur").await;
    assert_eq!(eur.get::<String, _>("value_currency"), "EUR");
    assert_eq!(eur.get::<Decimal, _>("value_amount"), dec("7700000"));
    assert_eq!(eur.get::<Decimal, _>("fx_rate"), dec("11.50"));
    assert_eq!(
        eur.get::<Decimal, _>("converted_value"),
        dec("88550000"),
        "7.7 MEUR at 11.50 SEK"
    );
    let framework = decision_row(&pool, "framework").await;
    assert_eq!(framework.get::<String, _>("kind"), "framework");
    assert_eq!(framework.get::<String, _>("reason"), "framework_not_bought");
    let unreadable = decision_row(&pool, "unreadable").await;
    assert_eq!(unreadable.get::<String, _>("decision"), "undetermined");
    assert_eq!(unreadable.get::<Option<Decimal>, _>("value_amount"), None);
    assert_eq!(
        unreadable
            .get::<Option<String>, _>("parse_reason")
            .as_deref(),
        Some("ambiguous_value")
    );
    let first: i64 =
        sqlx::query_scalar("SELECT id FROM order_decisions WHERE news_id = 'fi-version'")
            .fetch_one(&pool)
            .await
            .expect("first version");
    let version = decision_row(&pool, "en-version").await;
    assert_eq!(version.get::<String, _>("decision"), "language_version");
    assert_eq!(
        version.get::<Option<i64>, _>("language_version_of"),
        Some(first)
    );
    let buy = decision_row(&pool, "buy-93").await;
    assert_eq!(
        buy.get::<Option<String>, _>("url").as_deref(),
        Some("https://mfn.se/a/invisio-25413f04")
    );
    assert!(buy
        .get::<Option<String>, _>("evidence")
        .is_some_and(|e| e.contains("93 MSEK")));
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM order_decisions WHERE news_id = 'buy-93'")
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(rows, 1, "a redelivery stores nothing");

    wait_for("every entry", || rig.all_with(7, "open")).await;
    let open = rig.trades().await;
    let traded: Vec<&str> = open.iter().map(|t| t.news_id.as_str()).collect();
    assert_eq!(
        traded,
        [
            "buy-93",
            "at-limit",
            "below-limit",
            "eur",
            "framework",
            "unreadable",
            "fi-version"
        ],
        "no trade for the language version or the redelivery"
    );
    for trade in &open {
        assert_eq!(
            trade.shadow,
            !["buy-93", "at-limit", "eur", "fi-version"].contains(&trade.news_id.as_str())
        );
        assert_eq!(trade.hold_minutes, Decimal::from(120), "the limits' hold");
        let entered = trade.entry_at.expect("entered");
        assert!(
            entered >= start && entered < start + ChronoDuration::seconds(30),
            "{entered}"
        );
    }

    jump(Duration::from_secs(125 * 60)).await;
    wait_for("every exit", || rig.all_with(7, "closed")).await;
    let closed = rig.trades().await;
    let of = |news: &str| {
        closed
            .iter()
            .find(|t| t.news_id == news)
            .expect("trade")
            .clone()
    };
    let aaa = of("buy-93");
    assert_eq!(aaa.ticker, "AAA");
    assert_eq!(aaa.entry_ask, Some(dec("101.25")));
    assert_eq!(aaa.exit_bid, Some(dec("104.80")));
    assert_eq!(aaa.pnl_pct, Some(dec("3.5062")));
    assert_eq!(
        aaa.exit_target_at,
        aaa.entry_at.map(|e| e + ChronoDuration::minutes(120))
    );
    let losing = of("below-limit");
    assert_eq!(losing.ticker, "BBB");
    assert_eq!(losing.entry_ask, Some(dec("20.00")));
    assert_eq!(losing.exit_bid, Some(dec("19.10")));
    assert_eq!(losing.pnl_pct, Some(dec("-4.5000")));
    assert!(losing.shadow);
    for news in ["at-limit", "eur", "framework", "unreadable", "fi-version"] {
        assert_eq!(of(news).pnl_pct, Some(dec("3.5062")), "{news}");
    }

    let report_trade: (String, Option<Decimal>) =
        sqlx::query_as("SELECT status, pnl_pct FROM sim_trades WHERE decision_id = $1")
            .bind(report_decision)
            .fetch_one(&pool)
            .await
            .expect("report trade");
    assert_eq!(
        report_trade.0, "closed",
        "the report trade runs beside the orders"
    );
    assert_eq!(
        report_trade.1,
        Some(dec("2.0000")),
        "entry 50.00, exit 51.00 after HOLD"
    );
    let sent = rig.sink.messages();
    assert!(
        !sent.is_empty(),
        "the report trade is sent on analyst.trades"
    );
    assert!(
        sent.iter()
            .all(|(_, trade)| trade.decision_id == report_decision),
        "no order trade is ever sent on analyst.trades"
    );
}

/// An announcement before the open is entered at the open. Worked out by
/// hand: `DDD` enters at 09:00 at the ask 50.40 and leaves at the bid 48.15
/// after 120 minutes. Per share -2.25; -2.25 / 50.40 = -0.0446428...,
/// so -4.4643 %: a losing trade.
#[sqlx::test]
async fn an_announcement_before_the_open_is_entered_at_the_open(pool: PgPool) {
    let start = sto(11, 10, 8, 50, 0);
    let open_at = sto(11, 10, 9, 0, 0);
    let prices: HashMap<_, _> = [("DDD".to_owned(), (("50.30", "50.40"), ("48.15", "48.25")))]
        .into_iter()
        .collect();
    let rig = Rig::new(
        pool.clone(),
        start,
        &[("DDD", "20000000")],
        prices,
        open_at + ChronoDuration::minutes(30),
    )
    .await;
    let input = recorded(
        "invisio-25413f04",
        "pre-open",
        "DDD",
        start - ChronoDuration::seconds(30),
    );
    assert_eq!(
        rig.send(&input).await,
        OrderProcessed::Decided(OrderDecision::Buy)
    );
    wait_for("the pending trade", || rig.all_with(1, "pending_entry")).await;
    let pending = &rig.trades().await[0];
    assert_eq!(pending.entry_at, None);

    let to_open = (open_at - rig.clock.now())
        .to_std()
        .expect("before the open");
    jump(to_open).await;
    wait_for("the entry at the open", || rig.all_with(1, "open")).await;
    let entered = rig.trades().await[0].entry_at.expect("entered");
    assert!(
        entered >= open_at && entered < open_at + ChronoDuration::seconds(30),
        "entered at the open: {entered}"
    );

    jump(Duration::from_secs(121 * 60)).await;
    wait_for("the exit", || rig.all_with(1, "closed")).await;
    let trade = &rig.trades().await[0];
    assert_eq!(trade.entry_ask, Some(dec("50.40")));
    assert_eq!(trade.exit_bid, Some(dec("48.15")));
    assert_eq!(trade.pnl_pct, Some(dec("-4.4643")));
    assert!(!trade.shadow);
}

/// No look-ahead: a later announcement with its price move and cached
/// minute-bar moves, a later report and a newer limit version leave the
/// history as of an earlier instant and the decisions made before them
/// exactly as they were; an announcement after the new version is decided
/// with it.
#[sqlx::test]
async fn later_announcements_prices_and_limit_versions_change_nothing_earlier(pool: PgPool) {
    let start = sto(11, 10, 10, 0, 0);
    let prices: HashMap<_, _> = [(
        "AAA".to_owned(),
        (("101.00", "101.25"), ("104.80", "105.00")),
    )]
    .into_iter()
    .collect();
    let rig = Rig::new(
        pool.clone(),
        start,
        &[("AAA", "20000000")],
        prices,
        start + ChronoDuration::minutes(60),
    )
    .await;
    let first_version = rig
        .orders
        .book()
        .get("AAA", "XSTO")
        .map(|a| a.version_id)
        .expect("active");
    let as_of = rig.clock.now();
    let before = rig
        .orders
        .history("AAA", "XSTO", as_of, false)
        .await
        .expect("history");
    assert_eq!(before.rows.len(), 6);
    let early = recorded(
        "invisio-25413f04",
        "early",
        "AAA",
        start - ChronoDuration::seconds(60),
    );
    assert_eq!(
        rig.send(&early).await,
        OrderProcessed::Decided(OrderDecision::Buy)
    );
    let early_row = |pool: PgPool| async move {
        sqlx::query_as::<_, (String, Option<i64>, Option<Decimal>, Option<Decimal>)>(
            "SELECT decision, limit_version_id, limit_value, converted_value
             FROM order_decisions WHERE news_id = 'early'",
        )
        .fetch_one(&pool)
        .await
        .expect("early decision")
    };
    let decided = early_row(pool.clone()).await;
    assert_eq!(decided.1, Some(first_version));

    let later = as_of + ChronoDuration::days(1);
    sqlx::query(
        "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, status, source,
             source_id, lang, description, body_text, release_session, reaction_date, base_date,
             move_pct, data_status, needs_review)
         VALUES ('AAA', 'XSTO', 'company_announcement', $1, 'occurred', 'mfn', 'later-order', 'sv',
                 'AAA erhåller order värd 80 MSEK',
                 'AAA har erhållit en order. Ordervärdet uppgår till 80 MSEK.',
                 'intraday', $2, $2 - 1, 9.5, 'ok', FALSE),
                ('AAA', 'XSTO', 'quarterly_report', $1, 'occurred', 'mfn', 'later-report', 'sv',
                 'AAA delårsrapport', '', 'intraday', $2, $2 - 1, -3.0, 'ok', FALSE)",
    )
    .bind(later)
    .bind(later.date_naive())
    .execute(&rig.w.signal_writer)
    .await
    .expect("later events");
    sqlx::query(
        "INSERT INTO order_announcement_moves (news_id, ticker, exchange_mic, published_at, outcome,
             entry_at, moves, computed_at)
         VALUES ('later-order', 'AAA', 'XSTO', $1, 'closed', $1,
                 '[{\"horizon\": \"120m\", \"at\": \"2026-11-11T11:00:00Z\", \"pct\": \"7.5\"}]', $1)",
    )
    .bind(later)
    .execute(&pool)
    .await
    .expect("later moves");
    let second = rig
        .orders
        .set_override(
            "AAA",
            "XSTO",
            analyst::orders::limits::ProposedLimits {
                limits: analyst::orders::decide::Limits {
                    currency: Currency::SEK,
                    min_firm_value: dec("50000000"),
                    min_framework_value: None,
                    hold_minutes: 60,
                    fx_rates: Vec::new(),
                },
                rationale: "a newer version".into(),
                sources: Vec::new(),
                proposed_by: Some("owner".into()),
            },
        )
        .await
        .expect("a newer version")
        .version;
    assert_ne!(second.id, first_version);

    let again = rig
        .orders
        .history("AAA", "XSTO", as_of, false)
        .await
        .expect("history");
    assert_eq!(
        serde_json::to_value(&again).expect("json"),
        serde_json::to_value(&before).expect("json"),
        "the history as of the earlier instant is unchanged"
    );
    assert_eq!(
        early_row(pool.clone()).await,
        decided,
        "the earlier decision and the version it used are unchanged"
    );
    let now_history = rig
        .orders
        .history("AAA", "XSTO", later + ChronoDuration::days(2), false)
        .await
        .expect("history");
    assert!(
        now_history.rows.iter().any(|r| r.news_id == "later-order"),
        "the later order is there for a later instant"
    );

    let late = recorded(
        "clavister-89020e1e",
        "late",
        "AAA",
        rig.clock.now() - ChronoDuration::seconds(5),
    );
    assert_eq!(
        rig.send(&late).await,
        OrderProcessed::Decided(OrderDecision::NoBuy),
        "20 MSEK is below the newer 50 MSEK limit"
    );
    let late_version: Option<i64> =
        sqlx::query_scalar("SELECT limit_version_id FROM order_decisions WHERE news_id = 'late'")
            .fetch_one(&pool)
            .await
            .expect("late decision");
    assert_eq!(late_version, Some(second.id));
}

async fn counts(pool: &PgPool) -> Vec<i64> {
    let mut found = Vec::new();
    for table in [
        "order_decisions",
        "sim_trades",
        "order_announcement_moves",
        "order_limit_versions",
        "order_limit_checks",
    ] {
        found.push(
            sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
                .fetch_one(pool)
                .await
                .expect("count"),
        );
    }
    found
}

/// The walk-forward check judges limits on the orders after a date only,
/// says where each move comes from and what the figures cannot show, and
/// stores nothing: no decision, trade, cached move, version or check.
#[sqlx::test]
async fn the_walk_forward_check_judges_later_orders_only_and_stores_nothing(pool: PgPool) {
    let start = sto(11, 10, 10, 0, 0);
    let rig = Rig::new(
        pool.clone(),
        start,
        &[("AAA", "20000000")],
        HashMap::new(),
        start,
    )
    .await;
    let stored = counts(&pool).await;
    let limits = analyst::orders::decide::Limits {
        currency: Currency::SEK,
        min_firm_value: dec("35000000"),
        min_framework_value: None,
        hold_minutes: 120,
        fx_rates: Vec::new(),
    };
    let result = rig
        .orders
        .walk_forward("AAA", "XSTO", utc(2026, 3, 5, 0, 0), &limits)
        .await
        .expect("walk forward");
    assert_eq!(counts(&pool).await, stored, "read-only: nothing is stored");

    assert_eq!(
        result.before.orders_with_value, 3,
        "the history up to the date: the orders of 2, 3 and 4 March"
    );
    let later: Vec<&str> = result.lines.iter().map(|l| l.news_id.as_str()).collect();
    assert_eq!(later, ["AAA-past-5", "AAA-past-6", "AAA-past-9"]);
    let decisions: Vec<&str> = result.lines.iter().map(|l| l.decision).collect();
    assert_eq!(
        decisions,
        ["buy", "buy", "buy"],
        "40, 50 and 60 MSEK against 35"
    );
    assert!(result
        .lines
        .iter()
        .all(|l| l.basis == "daily move_pct (no minute bars)"));
    assert_eq!(result.bought.count, 3);
    assert_eq!(
        result.bought.mean_pct,
        Some(dec("2.6667")),
        "(4 - 2 + 6) / 3, the daily moves"
    );
    assert_eq!(result.bought.median_pct, Some(dec("4")));
    assert_eq!(result.bought.hit_rate_pct, Some(dec("66.7")));
    assert_eq!(result.bought.note, "too few to conclude from (3)");
    assert_eq!(result.not_bought.count, 0);
    assert!(result
        .weaknesses
        .iter()
        .any(|w| w.contains("knowledge of the later period")));
    assert!(result.weaknesses.iter().any(|w| w.contains("delisted")));
    assert!(result.weaknesses.iter().any(|w| w.contains("spread")));
}
