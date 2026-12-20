//! Order decisions and their trades against the database (NEX-351): the
//! stored row, redelivery, the upgrade in one transaction with the trade, and
//! the trades kept apart from the report trades.

use std::str::FromStr;

use analyst::orders::decide::Limits;
use analyst::orders::limits::ActiveLimits;
use analyst::orders::live::{
    NewOrderDecision, OrderDecision, OrderStore, PgOrderStore, Stored, Upgraded,
};
use analyst::orders::{Currency, Money, NoValue, OrderKind};
use analyst::{NewTrade, Store, TradeStatus};
use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::Decimal;
use sqlx::PgPool;

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("decimal")
}

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 10, 10, minute, 0)
        .single()
        .expect("instant")
}

fn decision(news: &str, lang: &str, decision: OrderDecision) -> NewOrderDecision {
    let value = (decision != OrderDecision::Undetermined).then(|| Money {
        amount: dec("25000000"),
        currency: Currency::SEK,
    });
    NewOrderDecision {
        news_id: news.into(),
        ticker: "AAA".into(),
        exchange_mic: "XSTO".into(),
        lang: lang.into(),
        title: "AAA erhåller order".into(),
        url: Some("https://mfn.se/a/aaa/order".into()),
        published_at: at(0),
        received_at: at(1),
        decided_at: at(1),
        decision,
        reason: "at_or_above_limit".into(),
        kind: Some(OrderKind::Firm),
        value,
        capacity_mw: None,
        capacity_reason: None,
        limit_capacity_mw: None,
        parse_reason: value.is_none().then_some(NoValue::AmbiguousValue),
        evidence: Some("Ordervärdet uppgår till 25 MSEK.".into()),
        limits: None,
        limit_value: Some(dec("20000000")),
        converted_value: value.map(|v| v.amount),
        fx_rate: None,
        hold_minutes: Some(15),
        trace_id: Some("0123456789abcdef0123456789abcdef".into()),
    }
}

fn order_trade(order_decision_id: i64) -> NewTrade {
    NewTrade {
        decision_id: None,
        order_decision_id: Some(order_decision_id),
        ticker: "AAA".into(),
        exchange_mic: "XSTO".into(),
        decision: "ignored: read from the row".into(),
        published_at: at(0),
        hold_minutes: dec("15"),
        entry_target_at: Some(at(1)),
        status: TradeStatus::PendingEntry,
        trace_id: None,
        release_traceparent: None,
    }
}

async fn inserted(store: &PgOrderStore, d: &NewOrderDecision) -> i64 {
    match store.insert(d, None).await.expect("insert") {
        Stored::Inserted(id) => id,
        Stored::Duplicate => panic!("duplicate"),
    }
}

#[sqlx::test]
async fn the_stored_row_explains_the_decision_and_a_redelivery_is_a_duplicate(pool: PgPool) {
    let store = PgOrderStore::new(pool.clone());
    let mut d = decision("n1", "sv", OrderDecision::Buy);
    sqlx::query(
        "INSERT INTO order_companies (ticker, exchange_mic, enabled, updated_at) VALUES ('AAA', 'XSTO', TRUE, now())",
    )
    .execute(&pool)
    .await
    .expect("company");
    let version: i64 = sqlx::query_scalar(
        "INSERT INTO order_limit_versions (ticker, exchange_mic, version, origin, currency,
             min_firm_value, hold_minutes, rationale, created_at, status, status_changed_at)
         VALUES ('AAA', 'XSTO', 2, 'override', 'SEK', 20000000, 15, 'test', now(), 'active', now())
         RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("version");
    d.limits = Some(ActiveLimits {
        version_id: version,
        version: 2,
        origin: "override".into(),
        limits: Limits::money(Currency::SEK, dec("20000000"), None, 15, Vec::new()),
    });
    let id = inserted(&store, &d).await;
    assert_eq!(
        store.insert(&d, None).await.expect("again"),
        Stored::Duplicate
    );
    let row: (
        String,
        String,
        String,
        Decimal,
        String,
        Decimal,
        Decimal,
        i32,
        i64,
        String,
        String,
    ) = sqlx::query_as(
        "SELECT decision, reason, kind, value_amount, value_currency, limit_value, converted_value,
                    limit_version, limit_version_id, evidence, trace_id
             FROM order_decisions WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("row");
    assert_eq!(row.0, "buy");
    assert_eq!(row.1, "at_or_above_limit");
    assert_eq!(row.2, "firm");
    assert_eq!((row.3, row.4.as_str()), (dec("25000000"), "SEK"));
    assert_eq!((row.5, row.6), (dec("20000000"), dec("25000000")));
    assert_eq!((row.7, row.8), (2, version));
    assert!(row.9.contains("25 MSEK"));
    assert_eq!(row.10.len(), 32);
    let url: Option<String> = sqlx::query_scalar("SELECT url FROM order_decisions WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .expect("url");
    assert_eq!(url.as_deref(), Some("https://mfn.se/a/aaa/order"));
}

#[sqlx::test]
async fn an_upgrade_changes_the_decision_and_its_trade_together(pool: PgPool) {
    let store = PgOrderStore::new(pool.clone());
    let trades = Store::new(pool.clone());
    let first = inserted(&store, &decision("sv-1", "sv", OrderDecision::Undetermined)).await;
    let trade = trades
        .create_trade(&order_trade(first))
        .await
        .expect("create")
        .expect("created");
    assert_eq!(trade.decision, "undetermined", "read from the decision row");
    assert!(trade.shadow);
    assert_eq!(trade.order_decision_id, Some(first));
    assert_eq!(trade.decision_id, None);
    assert_eq!(trade.news_id, "sv-1");
    assert!(
        trades
            .create_trade(&order_trade(first))
            .await
            .expect("again")
            .is_none(),
        "one trade per decision"
    );

    let better = decision("en-1", "en", OrderDecision::Buy);
    assert_eq!(
        store
            .upgrade(first, &better, &better)
            .await
            .expect("upgrade"),
        Upgraded::Upgraded
    );
    let after = trades.trade(trade.id).await.expect("read").expect("trade");
    assert_eq!(after.decision, "buy");
    assert!(!after.shadow);
    assert_eq!(after.version, trade.version + 1);
    let upgraded: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT decision, upgraded_from, upgraded_by FROM order_decisions WHERE id = $1",
    )
    .bind(first)
    .fetch_one(&pool)
    .await
    .expect("row");
    assert_eq!(
        upgraded,
        (
            "buy".into(),
            Some("undetermined".into()),
            Some("en-1".into())
        )
    );
    let version: (String, Option<i64>) = sqlx::query_as(
        "SELECT decision, language_version_of FROM order_decisions WHERE news_id = 'en-1'",
    )
    .fetch_one(&pool)
    .await
    .expect("version");
    assert_eq!(version, ("language_version".into(), Some(first)));

    let third = decision("fi-1", "fi", OrderDecision::NoBuy);
    assert_eq!(
        store.upgrade(first, &third, &third).await.expect("again"),
        Upgraded::AlreadySettled,
        "upgraded once; a buy is never withdrawn"
    );
    assert_eq!(
        trades
            .trade(trade.id)
            .await
            .expect("read")
            .expect("trade")
            .decision,
        "buy"
    );
    assert_eq!(
        store
            .upgrade(first, &third, &third)
            .await
            .expect("redelivered"),
        Upgraded::Duplicate
    );
    let recent = store.recent(at(0)).await.expect("recent");
    assert_eq!(recent.len(), 3);
    assert!(recent.iter().any(|r| r.news_id == "sv-1" && r.upgraded));
}

#[sqlx::test]
async fn order_trades_are_kept_apart_from_report_trades(pool: PgPool) {
    let store = PgOrderStore::new(pool.clone());
    let trades = Store::new(pool.clone());
    let id = inserted(&store, &decision("n1", "sv", OrderDecision::Buy)).await;
    trades
        .create_trade(&order_trade(id))
        .await
        .expect("create")
        .expect("created");
    assert_eq!(
        trades
            .trade_count(TradeStatus::PendingEntry)
            .await
            .expect("count"),
        0,
        "not counted as a report trade"
    );
    assert_eq!(
        trades.open_trades().await.expect("open").len(),
        1,
        "resumed after a restart like any trade"
    );
    let both = sqlx::query(
        "INSERT INTO sim_trades (order_decision_id, ticker, exchange_mic, decision, shadow, published_at, hold_minutes)
         VALUES (NULL, 'AAA', 'XSTO', 'buy', false, now(), 15)",
    )
    .execute(&pool)
    .await;
    assert!(both.is_err(), "a trade needs exactly one decision");
    let stale = inserted(&store, &decision("n2", "sv", OrderDecision::Stale)).await;
    assert!(
        trades
            .create_trade(&order_trade(stale))
            .await
            .expect("create")
            .is_none(),
        "a stale decision has no trade"
    );
}

type CapacityRow = (
    Option<Decimal>,
    Option<String>,
    Option<Decimal>,
    Option<String>,
    Option<Decimal>,
);

#[sqlx::test]
async fn a_capacity_decision_stores_the_megawatts_and_the_unit(pool: PgPool) {
    let store = PgOrderStore::new(pool.clone());
    sqlx::query(
        "INSERT INTO order_companies (ticker, exchange_mic, enabled, updated_at) VALUES ('AAA', 'XSTO', TRUE, now())",
    )
    .execute(&pool)
    .await
    .expect("company");
    let version: i64 = sqlx::query_scalar(
        "INSERT INTO order_limit_versions (ticker, exchange_mic, version, origin, unit,
             min_firm_capacity_mw, hold_minutes, rationale, created_at, status, status_changed_at)
         VALUES ('AAA', 'XSTO', 1, 'override', 'capacity_mw', 250, 15, 'test', now(), 'active',
                 now())
         RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .expect("capacity version");
    let active = ActiveLimits {
        version_id: version,
        version: 1,
        origin: "override".into(),
        limits: Limits::capacity(dec("250"), None, 15),
    };
    let mut buy = decision("mw", "da", OrderDecision::Buy);
    buy.value = None;
    buy.converted_value = None;
    buy.limit_value = None;
    buy.capacity_mw = Some(dec("293"));
    buy.limit_capacity_mw = Some(dec("250"));
    buy.limits = Some(active.clone());
    let id = inserted(&store, &buy).await;
    let row: CapacityRow = sqlx::query_as(
        "SELECT capacity_mw, limit_unit, limit_capacity_mw, limit_currency, limit_value
         FROM order_decisions WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .expect("row");
    assert_eq!(
        row,
        (
            Some(dec("293")),
            Some("capacity_mw".into()),
            Some(dec("250")),
            None,
            None
        )
    );

    let mut unread = decision("money-only", "da", OrderDecision::Undetermined);
    unread.reason = "no_capacity".into();
    unread.capacity_reason = Some(analyst::orders::NoCapacity::AmbiguousCapacity);
    unread.limits = Some(active);
    let id = inserted(&store, &unread).await;
    let parse_reason: Option<String> =
        sqlx::query_scalar("SELECT parse_reason FROM order_decisions WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("parse reason");
    assert_eq!(parse_reason.as_deref(), Some("ambiguous_capacity"));
}
