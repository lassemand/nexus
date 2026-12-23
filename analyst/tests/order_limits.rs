//! Per-company order limits against a real database: enabling, versions,
//! checks, the override, the in-memory book, the history's "as of", the
//! cached minute-bar moves, the database constraints and the admin API.

mod common;

use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use analyst::orders::checks::{CheckSettings, Outcome};
use analyst::orders::decide::Limits;
use analyst::orders::limits::{
    CompanyState, OrderError, OrderLimits, OrderSettings, ProposedLimits,
};
use analyst::orders::Currency;
use analyst::orders::Unit;
use analyst::testrun::bars::{Bar, BarSource, Bars, BarsError, PriceKind};
use analyst::SessionsCache;
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use common::{utc, World};
use rust_decimal::Decimal;
use sqlx::PgPool;

type CheckRow = (
    String,
    bool,
    i32,
    i32,
    Option<Decimal>,
    Option<Decimal>,
    Option<Decimal>,
    Vec<String>,
);

fn dec(s: &str) -> Decimal {
    Decimal::from_str(s).expect("decimal")
}

struct CountingBars {
    asked: Mutex<usize>,
}

#[async_trait]
impl BarSource for CountingBars {
    async fn bars(
        &self,
        _ticker: &str,
        _mic: &str,
        from: DateTime<Utc>,
        _to: DateTime<Utc>,
    ) -> Result<Bars, BarsError> {
        *self.asked.lock().expect("lock") += 1;
        let bars = (0..200)
            .map(|i| Bar {
                time: from + ChronoDuration::minutes(i),
                entry: Some(dec("100")),
                exit: Some(dec("101")),
            })
            .collect();
        Ok(Bars {
            kind: PriceKind::Trade,
            bars,
        })
    }
}

impl CountingBars {
    fn asked(&self) -> usize {
        *self.asked.lock().expect("lock")
    }
}

const NOW: (i32, u32, u32, u32, u32) = (2026, 3, 20, 12, 0);

fn now() -> DateTime<Utc> {
    utc(NOW.0, NOW.1, NOW.2, NOW.3, NOW.4)
}

fn service(w: &World, bars: Option<Arc<dyn BarSource>>) -> OrderLimits {
    service_with_window(w, bars, Duration::from_secs(36 * 2_630_016))
}

/// The service with `ORDER_BARS_MAX_AGE` set to `bars_max_age`.
fn service_with_window(
    w: &World,
    bars: Option<Arc<dyn BarSource>>,
    bars_max_age: Duration,
) -> OrderLimits {
    OrderLimits::new(
        w.analyst.clone(),
        w.signal.clone(),
        SessionsCache::new(common::trading::sessions()),
        bars,
        w.clock.clone(),
        OrderSettings {
            checks: CheckSettings::default(),
            refresh: Duration::from_secs(1),
            close_buffer: Duration::from_secs(5 * 60),
            bars_max_age,
        },
    )
}

/// An announcement of an order worth `msek` MSEK, published 07:00 UTC (before
/// the Stockholm open) on 2026-03-`day`, moving `pct` that day.
async fn order(w: &World, id: &str, day: u32, msek: u32, pct: &str) {
    announcement(
        w,
        id,
        utc(2026, 3, day, 7, 0),
        &format!("AAA erhåller order värd {msek} MSEK"),
        &format!("AAA har erhållit en order från en kund. Ordervärdet uppgår till {msek} MSEK."),
        Some(pct),
    )
    .await;
}

async fn announcement(
    w: &World,
    id: &str,
    at: DateTime<Utc>,
    title: &str,
    text: &str,
    pct: Option<&str>,
) {
    let day = at.date_naive();
    sqlx::query(
        "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, status, source,
             source_id, lang, description, body_text, release_session, reaction_date, base_date,
             move_pct, data_status, needs_review)
         VALUES ('AAA', 'XSTO', 'company_announcement', $1, 'occurred', 'mfn', $2, 'sv', $3, $4,
                 'pre_open', $5, $5 - 1, $6, $7, FALSE)",
    )
    .bind(at)
    .bind(id)
    .bind(title)
    .bind(text)
    .bind(day)
    .bind(pct.map(dec))
    .bind(if pct.is_some() {
        "ok"
    } else {
        "missing_reaction_bar"
    })
    .execute(&w.signal_writer)
    .await
    .expect("announcement");
}

async fn report_on(w: &World, day: NaiveDate) {
    sqlx::query(
        "INSERT INTO special_events (ticker, exchange_mic, event_type, occurred_at, status, source,
             source_id, lang, description, reaction_date)
         VALUES ('AAA', 'XSTO', 'quarterly_report', $1::date + TIME '06:00', 'occurred', 'mfn',
                 'report-' || $1::text, 'sv', 'Delårsrapport', $1)",
    )
    .bind(day)
    .execute(&w.signal_writer)
    .await
    .expect("report");
}

/// Six orders on separate days: 10..60 MSEK, moving -1, 2, 3, 4, -2, 6 %.
async fn six_orders(w: &World) {
    for (day, msek, pct) in [
        (2, 10, "-1"),
        (3, 20, "2"),
        (4, 30, "3"),
        (5, 40, "4"),
        (6, 50, "-2"),
        (9, 60, "6"),
    ] {
        order(w, &format!("n{day}"), day, msek, pct).await;
    }
}

fn limits(min_msek: &str) -> ProposedLimits {
    ProposedLimits {
        limits: Limits::new(
            Unit::Currency(Currency::SEK),
            dec(min_msek) * Decimal::from(1_000_000),
            None,
            120,
            Vec::new(),
        ),
        rationale: "orders above 20 MSEK moved the share".into(),
        sources: vec!["https://example.com/annual-report".into()],
        proposed_by: Some("test".into()),
    }
}

async fn enabled_world(pool: PgPool) -> (World, OrderLimits) {
    let w = World::new(pool, now()).await;
    w.add_company("AAA", "XSTO").await;
    let orders = service(&w, None);
    assert!(orders.enable("AAA", "XSTO").await.expect("enable"));
    (w, orders)
}

async fn active_count(w: &World) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM order_limit_versions WHERE ticker = 'AAA' AND status = 'active'",
    )
    .fetch_one(&w.analyst)
    .await
    .expect("count")
}

#[sqlx::test]
async fn enabling_needs_a_registered_company_and_is_idempotent(pool: PgPool) {
    let w = World::new(pool, now()).await;
    let orders = service(&w, None);
    assert!(matches!(
        orders.enable("AAA", "XSTO").await,
        Err(OrderError::Unregistered(..))
    ));
    w.add_company("AAA", "XSTO").await;
    assert!(orders.enable("AAA", "XSTO").await.expect("enable"));
    assert!(!orders.enable("AAA", "XSTO").await.expect("again"));
    let companies = orders.companies().await.expect("list");
    assert_eq!(companies.len(), 1);
    assert_eq!(companies[0].state, CompanyState::NoLimits);
}

#[sqlx::test]
async fn passing_limits_become_active_and_failing_ones_leave_them(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    let first = orders
        .propose("AAA", "XSTO", limits("20"))
        .await
        .expect("propose");
    assert_eq!(
        first.report.outcome,
        Outcome::Passed,
        "{:?}",
        first.report.failed()
    );
    assert_eq!(first.version.status, "active");
    assert_eq!(
        orders.book().get("AAA", "XSTO").map(|a| a.version),
        Some(first.version.version)
    );

    let second = orders
        .propose("AAA", "XSTO", limits("70"))
        .await
        .expect("propose");
    assert_eq!(second.report.outcome, Outcome::Failed);
    assert_eq!(second.version.status, "rejected");
    assert_eq!(active_count(&w).await, 1);
    assert_eq!(
        orders.book().get("AAA", "XSTO").map(|a| a.version),
        Some(first.version.version),
        "the previous version stays active"
    );

    let check: CheckRow = sqlx::query_as(
        "SELECT c.outcome, c.in_sample, c.orders_with_value, c.orders_bought, c.mean_move_pct,
                    c.median_move_pct, c.worst_move_pct, c.failed
             FROM order_limit_checks c WHERE c.version_id = $1",
    )
    .bind(first.version.id)
    .fetch_one(&w.analyst)
    .await
    .expect("check row");
    assert_eq!(check.0, "passed");
    assert!(check.1, "labelled in-sample");
    assert_eq!((check.2, check.3), (6, 5));
    assert_eq!(check.4, Some(dec("2.6")));
    assert_eq!(check.5, Some(dec("3")));
    assert_eq!(check.6, Some(dec("-2")));
    assert!(check.7.is_empty());
}

#[sqlx::test]
async fn too_few_orders_is_insufficient_history_but_the_owner_can_set_limits(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    order(&w, "n2", 2, 30, "2").await;
    order(&w, "n3", 3, 40, "3").await;
    let stored = orders
        .propose("AAA", "XSTO", limits("20"))
        .await
        .expect("propose");
    assert_eq!(stored.report.outcome, Outcome::InsufficientHistory);
    let view = orders
        .company("AAA", "XSTO")
        .await
        .expect("show")
        .expect("enabled");
    assert_eq!(view.summary.state, CompanyState::InsufficientHistory);
    assert!(
        orders.book().get("AAA", "XSTO").is_none(),
        "nothing is bought"
    );

    let owner = orders
        .set_override("AAA", "XSTO", limits("25"))
        .await
        .expect("override");
    assert_eq!(owner.report.outcome, Outcome::Override);
    assert_eq!(owner.version.status, "active");
    let view = orders
        .company("AAA", "XSTO")
        .await
        .expect("show")
        .expect("enabled");
    assert_eq!(view.summary.state, CompanyState::Override);
    assert!(orders.book().get("AAA", "XSTO").is_some());
}

#[sqlx::test]
async fn an_override_out_of_range_is_refused(pool: PgPool) {
    let (_w, orders) = enabled_world(pool).await;
    let mut bad = limits("20");
    bad.limits.hold_minutes = 2;
    match orders.set_override("AAA", "XSTO", bad).await {
        Err(OrderError::OutOfRange(report)) => {
            assert!(report
                .failed()
                .iter()
                .any(|c| c.name == "hold_minutes_range"))
        }
        other => panic!("expected out of range, got {other:?}"),
    }
}

#[sqlx::test]
async fn agent_proposals_are_held_under_an_override_until_it_is_removed(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    let owner = orders
        .set_override("AAA", "XSTO", limits("45"))
        .await
        .expect("override");
    let agent = orders
        .propose("AAA", "XSTO", limits("20"))
        .await
        .expect("propose");
    assert_eq!(agent.version.status, "held");
    assert_eq!(
        orders.book().get("AAA", "XSTO").map(|a| a.version_id),
        Some(owner.version.id)
    );
    let restored = orders
        .remove_override("AAA", "XSTO")
        .await
        .expect("remove")
        .expect("restored");
    assert_eq!(restored.id, agent.version.id);
    assert_eq!(
        orders.book().get("AAA", "XSTO").map(|a| a.version_id),
        Some(agent.version.id)
    );
    assert!(matches!(
        orders.remove_override("AAA", "XSTO").await,
        Err(OrderError::NoOverride(..))
    ));
    assert_eq!(active_count(&w).await, 1);
}

#[sqlx::test]
async fn two_activations_at_once_leave_one_active(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    let other = orders.clone();
    let (a, b) = tokio::join!(
        orders.propose("AAA", "XSTO", limits("20")),
        other.propose("AAA", "XSTO", limits("30")),
    );
    let (a, b) = (a.expect("first"), b.expect("second"));
    assert_eq!(a.report.outcome, Outcome::Passed);
    assert_eq!(b.report.outcome, Outcome::Passed);
    assert_eq!(active_count(&w).await, 1);
    let overrides = tokio::join!(
        orders.set_override("AAA", "XSTO", limits("25")),
        other.set_override("AAA", "XSTO", limits("35")),
    );
    assert!(overrides.0.is_ok() && overrides.1.is_ok());
    assert_eq!(active_count(&w).await, 1);
}

#[sqlx::test]
async fn versions_are_never_edited_or_deleted_and_only_one_is_active(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    let stored = orders
        .propose("AAA", "XSTO", limits("20"))
        .await
        .expect("propose");
    let edit = sqlx::query("UPDATE order_limit_versions SET min_firm_value = 1 WHERE id = $1")
        .bind(stored.version.id)
        .execute(&w.analyst)
        .await;
    assert!(edit.is_err(), "edited a version");
    let delete = sqlx::query("DELETE FROM order_limit_versions WHERE id = $1")
        .bind(stored.version.id)
        .execute(&w.analyst)
        .await;
    assert!(delete.is_err(), "deleted a version");
    let second = orders
        .propose("AAA", "XSTO", limits("70"))
        .await
        .expect("rejected one");
    let two_active = sqlx::query(
        "UPDATE order_limit_versions SET status = 'active', status_changed_at = now() WHERE id = $1",
    )
    .bind(second.version.id)
    .execute(&w.analyst)
    .await;
    assert!(two_active.is_err(), "two active versions");
    let check_edit = sqlx::query("UPDATE order_limit_checks SET orders_bought = 0")
        .execute(&w.analyst)
        .await;
    assert!(check_edit.is_err(), "edited a check");
}

#[sqlx::test]
async fn disabling_and_unregistering_take_the_limits_out_of_the_book(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    orders
        .propose("AAA", "XSTO", limits("20"))
        .await
        .expect("propose");
    assert!(orders
        .disable("AAA", "XSTO", "owner")
        .await
        .expect("disable"));
    assert!(orders.book().get("AAA", "XSTO").is_none());
    assert!(orders.enable("AAA", "XSTO").await.expect("enable again"));
    assert!(
        orders.book().get("AAA", "XSTO").is_some(),
        "the version stayed"
    );

    sqlx::query("DELETE FROM companies WHERE ticker = 'AAA'")
        .execute(&w.signal_writer)
        .await
        .expect("unregister");
    orders.sweep().await.expect("sweep");
    let reason: (bool, Option<String>) =
        sqlx::query_as("SELECT enabled, disabled_reason FROM order_companies WHERE ticker = 'AAA'")
            .fetch_one(&w.analyst)
            .await
            .expect("company");
    assert_eq!(reason, (false, Some("unregistered".into())));
    assert!(orders.book().get("AAA", "XSTO").is_none());
}

#[sqlx::test]
async fn a_failed_read_keeps_the_last_known_limits(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    orders
        .propose("AAA", "XSTO", limits("20"))
        .await
        .expect("propose");
    let other_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(w.analyst.connect_options().as_ref().clone())
        .await
        .expect("pool");
    let reader = OrderLimits::new(
        other_pool.clone(),
        w.signal.clone(),
        SessionsCache::new(common::trading::sessions()),
        None,
        w.clock.clone(),
        OrderSettings {
            checks: CheckSettings::default(),
            refresh: Duration::from_secs(1),
            close_buffer: Duration::from_secs(300),
            bars_max_age: Duration::from_secs(36 * 2_630_016),
        },
    );
    assert_eq!(reader.reload().await.expect("first read"), 1);
    other_pool.close().await;
    assert!(reader.reload().await.is_err());
    assert!(
        reader.book().get("AAA", "XSTO").is_some(),
        "last known limits kept"
    );
}

#[sqlx::test]
async fn the_history_uses_nothing_after_as_of(pool: PgPool) {
    let (w, _) = enabled_world(pool).await;
    let bars = Arc::new(CountingBars {
        asked: Mutex::new(0),
    });
    let orders = service(&w, Some(bars.clone() as Arc<dyn BarSource>));
    six_orders(&w).await;
    order(&w, "late", 18, 90, "9").await;
    let as_of = utc(2026, 3, 9, 9, 0);
    let history = orders
        .history("AAA", "XSTO", as_of, true)
        .await
        .expect("history");
    assert!(history.rows.iter().all(|r| r.published_at <= as_of));
    assert!(!history.rows.iter().any(|r| r.news_id == "late"));
    let last = history
        .rows
        .iter()
        .find(|r| r.news_id == "n9")
        .expect("the 9th is published at 07:00");
    assert_eq!(last.move_pct, None, "the 9th had not closed at 09:00");
    assert!(
        last.moves.iter().all(|m| m.at <= as_of),
        "no minute price after as_of: {:?}",
        last.moves
    );
    assert!(history.rows.iter().any(|r| !r.moves.is_empty()));
}

#[sqlx::test]
async fn minute_bar_moves_are_cached(pool: PgPool) {
    let (w, _) = enabled_world(pool).await;
    let bars = Arc::new(CountingBars {
        asked: Mutex::new(0),
    });
    let orders = service(&w, Some(bars.clone() as Arc<dyn BarSource>));
    six_orders(&w).await;
    orders
        .history("AAA", "XSTO", now(), true)
        .await
        .expect("history");
    let asked = bars.asked();
    assert_eq!(asked, 6, "one request per included order");
    let history = orders
        .history("AAA", "XSTO", now(), true)
        .await
        .expect("again");
    assert_eq!(bars.asked(), asked, "not requested again");
    let row = &history.rows[0];
    assert_eq!(row.move_at("5m"), Some(dec("1")));
}

/// An order older than `ORDER_BARS_MAX_AGE` (Saxo's 36 months of minute
/// bars) is never asked for and is cached as `no_history`, so a later history
/// does not ask either, while the orders inside the window are asked for
/// (NEX-368).
#[sqlx::test]
async fn orders_older_than_saxos_minute_bars_are_not_requested(pool: PgPool) {
    let (w, _) = enabled_world(pool).await;
    let bars = Arc::new(CountingBars {
        asked: Mutex::new(0),
    });
    let orders = service_with_window(
        &w,
        Some(bars.clone() as Arc<dyn BarSource>),
        Duration::from_secs(14 * 86_400),
    );
    six_orders(&w).await;
    let history = orders
        .history("AAA", "XSTO", now(), true)
        .await
        .expect("history");
    assert_eq!(
        bars.asked(),
        1,
        "only the order of 9 March is inside the 14 days before 20 March"
    );
    let old = history
        .rows
        .iter()
        .find(|r| r.news_id == "n2")
        .expect("the order of 2 March is in the history");
    assert!(old.moves.is_empty());
    for news_id in ["n2", "n3", "n4", "n5", "n6"] {
        assert_eq!(
            cached_outcome(&w, news_id).await.as_deref(),
            Some("no_history"),
            "{news_id}"
        );
    }
    let recent = cached_outcome(&w, "n9").await;
    assert!(
        recent.is_some() && recent.as_deref() != Some("no_history"),
        "the order inside the window was asked for: {recent:?}"
    );
    orders
        .history("AAA", "XSTO", now(), true)
        .await
        .expect("again");
    assert_eq!(bars.asked(), 1, "nothing is requested again");
}

/// A bar source that always fails with the error `fail` makes.
struct FailingBars {
    asked: Mutex<usize>,
    fail: fn() -> BarsError,
}

#[async_trait]
impl BarSource for FailingBars {
    async fn bars(
        &self,
        _ticker: &str,
        _mic: &str,
        _from: DateTime<Utc>,
        _to: DateTime<Utc>,
    ) -> Result<Bars, BarsError> {
        *self.asked.lock().expect("lock") += 1;
        Err((self.fail)())
    }
}

impl FailingBars {
    fn asked(&self) -> usize {
        *self.asked.lock().expect("lock")
    }
}

async fn cached_outcome(w: &World, news_id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT outcome FROM order_announcement_moves WHERE news_id = $1")
        .bind(news_id)
        .fetch_optional(&w.analyst)
        .await
        .expect("read the cache")
}

/// saxo-stream's 422 `before_available_history` (Saxo's minute-data window
/// among others) is cached as `no_history`, so it is never asked again
/// (NEX-368).
#[sqlx::test]
async fn a_range_before_the_history_is_cached_and_not_asked_again(pool: PgPool) {
    let (w, _) = enabled_world(pool).await;
    let bars = Arc::new(FailingBars {
        asked: Mutex::new(0),
        fail: || BarsError::BeforeHistory {
            earliest_available: None,
        },
    });
    let orders = service(&w, Some(bars.clone() as Arc<dyn BarSource>));
    order(&w, "n9", 9, 60, "6").await;
    orders
        .history("AAA", "XSTO", now(), true)
        .await
        .expect("history");
    let asked = bars.asked();
    assert!(asked >= 1, "the order inside the window is asked for");
    assert_eq!(
        cached_outcome(&w, "n9").await.as_deref(),
        Some("no_history")
    );
    orders
        .history("AAA", "XSTO", now(), true)
        .await
        .expect("again");
    assert_eq!(bars.asked(), asked, "not asked again");
}

/// A bars failure caches nothing, so the next history tries again.
#[sqlx::test]
async fn a_bars_failure_is_not_cached_and_is_tried_again(pool: PgPool) {
    let (w, _) = enabled_world(pool).await;
    let bars = Arc::new(FailingBars {
        asked: Mutex::new(0),
        fail: || BarsError::Unavailable("saxo-stream answered 502".into()),
    });
    let orders = service(&w, Some(bars.clone() as Arc<dyn BarSource>));
    order(&w, "n9", 9, 60, "6").await;
    orders
        .history("AAA", "XSTO", now(), true)
        .await
        .expect("history");
    let asked = bars.asked();
    assert!(asked >= 1);
    assert_eq!(cached_outcome(&w, "n9").await, None, "nothing cached");
    orders
        .history("AAA", "XSTO", now(), true)
        .await
        .expect("again");
    assert!(bars.asked() > asked, "tried again");
}

#[sqlx::test]
async fn report_days_and_busy_days_are_excluded(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    report_on(&w, NaiveDate::from_ymd_opt(2026, 3, 4).expect("date")).await;
    announcement(
        &w,
        "other",
        utc(2026, 3, 5, 9, 30),
        "AAA kallar till årsstämma",
        "Aktieägarna kallas till årsstämma.",
        Some("4"),
    )
    .await;
    announcement(
        &w,
        "no-reaction",
        utc(2026, 3, 11, 7, 0),
        "AAA erhåller order värd 25 MSEK",
        "AAA har erhållit en order. Ordervärdet uppgår till 25 MSEK.",
        None,
    )
    .await;
    let history = orders
        .history("AAA", "XSTO", now(), false)
        .await
        .expect("history");
    assert_eq!(history.exclusions.get("report_day"), Some(&1));
    assert_eq!(history.exclusions.get("several_announcements"), Some(&1));
    assert_eq!(history.exclusions.get("reaction_not_ok"), Some(&1));
    assert_eq!(history.included().count(), 4);
}

struct Admin {
    base: String,
    client: reqwest::Client,
}

async fn admin(orders: OrderLimits) -> Admin {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("address");
    let app = analyst::orders::admin::router(orders);
    tokio::spawn(async move {
        analyst::testrun::admin::serve_router(listener, app, std::future::pending())
            .await
            .expect("serve");
    });
    Admin {
        base: format!("http://{address}"),
        client: reqwest::Client::new(),
    }
}

#[sqlx::test]
async fn the_admin_api(pool: PgPool) {
    let w = World::new(pool, now()).await;
    let orders = service(&w, None);
    let api = admin(orders.clone()).await;
    let url = |path: &str| format!("{}/orders/companies{path}", api.base);

    let refused = api
        .client
        .post(url("/AAA/XSTO/enable"))
        .send()
        .await
        .expect("enable");
    assert_eq!(refused.status(), 422);
    w.add_company("AAA", "XSTO").await;
    for changed in [true, false] {
        let response = api
            .client
            .post(url("/AAA/XSTO/enable"))
            .send()
            .await
            .expect("enable");
        assert_eq!(response.status(), 200);
        let body: serde_json::Value = response.json().await.expect("json");
        assert_eq!(body["changed"], changed);
    }
    six_orders(&w).await;

    let body = serde_json::json!({
        "currency": "SEK",
        "min_firm_value": "30000000",
        "min_framework_value": null,
        "hold_minutes": 120,
        "fx_rates": [],
        "rationale": "set by hand",
        "sources": []
    });
    let created = api
        .client
        .put(url("/AAA/XSTO/override"))
        .json(&body)
        .send()
        .await
        .expect("override");
    assert_eq!(created.status(), 201);
    let mut bad = body.clone();
    bad["hold_minutes"] = 999.into();
    let refused = api
        .client
        .put(url("/AAA/XSTO/override"))
        .json(&bad)
        .send()
        .await
        .expect("bad override");
    assert_eq!(refused.status(), 422);

    let shown: serde_json::Value = api
        .client
        .get(url("/AAA/XSTO"))
        .send()
        .await
        .expect("show")
        .json()
        .await
        .expect("json");
    assert_eq!(shown["state"], "override");
    assert_eq!(shown["active"]["limits"]["min_firm_value"], "30000000");
    assert_eq!(shown["history"]["rows"].as_array().map(Vec::len), Some(6));
    assert!(shown["latest_check"].is_object());

    let listed: serde_json::Value = api
        .client
        .get(url(""))
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("json");
    assert_eq!(listed["companies"][0]["state"], "override");

    let removed = api
        .client
        .delete(url("/AAA/XSTO/override"))
        .send()
        .await
        .expect("remove");
    assert_eq!(removed.status(), 200);
    let again = api
        .client
        .delete(url("/AAA/XSTO/override"))
        .send()
        .await
        .expect("remove again");
    assert_eq!(again.status(), 404);
    let disabled = api
        .client
        .post(url("/AAA/XSTO/disable"))
        .send()
        .await
        .expect("disable");
    assert_eq!(disabled.status(), 200);
    let missing = api
        .client
        .get(url("/BBB/XSTO"))
        .send()
        .await
        .expect("unknown");
    assert_eq!(missing.status(), 404);

    let preview: serde_json::Value = api
        .client
        .post(url("/AAA/XSTO/check"))
        .json(&serde_json::json!({"currency": "SEK", "min_firm_value": "20000000", "hold_minutes": 120}))
        .send()
        .await
        .expect("check")
        .json()
        .await
        .expect("json");
    assert_eq!(preview["in_sample"], true);
    assert_eq!(preview["orders_bought"], 5);
    assert_eq!(
        preview["mean_move"].as_str().map(dec),
        Some(dec("2.6")),
        "{preview}"
    );
    let unregistered = api
        .client
        .post(url("/ZZZ/XSTO/check"))
        .json(&serde_json::json!({"currency": "SEK", "min_firm_value": "1", "hold_minutes": 120}))
        .send()
        .await
        .expect("check");
    assert_eq!(unregistered.status(), 422);

    w.add_company("AAA", "XCSE").await;
    let listings: serde_json::Value = api
        .client
        .get(format!("{}/orders/listings/aaa", api.base))
        .send()
        .await
        .expect("listings")
        .json()
        .await
        .expect("json");
    assert_eq!(
        listings["listings"],
        serde_json::json!([{"ticker": "AAA", "exchange_mic": "XCSE"}, {"ticker": "AAA", "exchange_mic": "XSTO"}])
    );
    let status: serde_json::Value = api
        .client
        .get(format!("{}/orders/status", api.base))
        .send()
        .await
        .expect("status")
        .json()
        .await
        .expect("json");
    assert_eq!(status, serde_json::json!({"paused_until": null}));
    let decisions: serde_json::Value = api
        .client
        .get(url("/AAA/XSTO/decisions?limit=5"))
        .send()
        .await
        .expect("decisions")
        .json()
        .await
        .expect("json");
    assert_eq!(decisions, serde_json::json!({"decisions": []}));
    sqlx::query(
        "INSERT INTO order_decisions (news_id, ticker, exchange_mic, published_at, received_at,
             decided_at, decision, kind, value_amount, value_unit, limit_value,
             converted_value, fx_rate)
         VALUES ('d1', 'AAA', 'XSTO', $1, $1, $1, 'buy', 'firm', 12345678901234.5678, 'EUR',
                 50000000, 135802467913580.2458, 11.0000000001)",
    )
    .bind(now())
    .execute(&w.analyst)
    .await
    .expect("decision");
    let decisions: serde_json::Value = api
        .client
        .get(url("/AAA/XSTO/decisions"))
        .send()
        .await
        .expect("decisions")
        .json()
        .await
        .expect("json");
    let decision = &decisions["decisions"][0];
    assert_eq!(
        decision["value_amount"], "12345678901234.5678",
        "exact, as a string"
    );
    assert_eq!(decision["limit_value"], "50000000.0000");
    assert_eq!(decision["converted_value"], "135802467913580.2458");
    assert_eq!(decision["fx_rate"], "11.0000000001");
    assert_eq!(decision["decision"], "buy");
    let no_runs = api
        .client
        .get(format!("{}/orders/runs/1", api.base))
        .send()
        .await
        .expect("run");
    assert_eq!(no_runs.status(), 404);
}

#[sqlx::test]
async fn a_restored_version_must_still_pass_its_value_ranges(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    let mut with_rate = limits("20");
    with_rate.limits.fx_rates = vec![analyst::orders::decide::FxRate {
        from: Currency::EUR,
        rate: dec("11.5"),
        as_of: NaiveDate::from_ymd_opt(2026, 3, 18).expect("date"),
        source: "test".into(),
    }];
    let agent = orders
        .propose("AAA", "XSTO", with_rate)
        .await
        .expect("propose");
    assert_eq!(agent.version.status, "active");
    orders
        .set_override("AAA", "XSTO", limits("45"))
        .await
        .expect("override");
    w.clock.advance(ChronoDuration::days(30));
    let restored = orders.remove_override("AAA", "XSTO").await.expect("remove");
    assert!(restored.is_none(), "a 40-day-old rate is not restored");
    assert!(orders.book().get("AAA", "XSTO").is_none());
    assert_eq!(active_count(&w).await, 0);
    let view = orders
        .company("AAA", "XSTO")
        .await
        .expect("show")
        .expect("enabled");
    assert_eq!(view.summary.state, CompanyState::Rejected);
}

#[sqlx::test]
async fn a_rejection_under_an_override_leaves_the_version_active_before(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    let before = orders
        .propose("AAA", "XSTO", limits("20"))
        .await
        .expect("propose");
    orders
        .set_override("AAA", "XSTO", limits("45"))
        .await
        .expect("override");
    let rejected = orders
        .propose("AAA", "XSTO", limits("70"))
        .await
        .expect("rejected");
    assert_eq!(rejected.version.status, "rejected");
    let restored = orders
        .remove_override("AAA", "XSTO")
        .await
        .expect("remove")
        .expect("the version active before the override");
    assert_eq!(
        restored.id, before.version.id,
        "as without an override, a rejection leaves it"
    );
    assert_eq!(active_count(&w).await, 1);
}

#[sqlx::test]
async fn a_version_that_passed_under_the_override_wins_over_the_one_before(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    orders
        .propose("AAA", "XSTO", limits("20"))
        .await
        .expect("propose");
    orders
        .set_override("AAA", "XSTO", limits("45"))
        .await
        .expect("override");
    let held = orders
        .propose("AAA", "XSTO", limits("30"))
        .await
        .expect("held");
    assert_eq!(held.version.status, "held");
    orders
        .propose("AAA", "XSTO", limits("70"))
        .await
        .expect("rejected");
    let restored = orders
        .remove_override("AAA", "XSTO")
        .await
        .expect("remove")
        .expect("restored");
    assert_eq!(restored.id, held.version.id);
    assert_eq!(active_count(&w).await, 1);
}

#[sqlx::test]
async fn nothing_from_before_a_no_limits_answer_is_restored(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    orders
        .propose("AAA", "XSTO", limits("20"))
        .await
        .expect("first");
    orders
        .propose("AAA", "XSTO", limits("30"))
        .await
        .expect("second");
    orders
        .set_override("AAA", "XSTO", limits("45"))
        .await
        .expect("override");
    w.clock.advance(ChronoDuration::minutes(1));
    orders
        .decline("AAA", "XSTO", "no usable link")
        .await
        .expect("decline");
    w.clock.advance(ChronoDuration::minutes(1));
    let restored = orders.remove_override("AAA", "XSTO").await.expect("remove");
    assert!(restored.is_none(), "{restored:?}");
    assert_eq!(active_count(&w).await, 0);
}

/// A turbine order of `mw` MW on 2026-03-`day`, moving `pct` that day.
async fn order_in_mw(w: &World, id: &str, day: u32, mw: u32, pct: &str) {
    announcement(
        w,
        id,
        utc(2026, 3, day, 7, 0),
        &format!("AAA erhåller order på {mw} MW i Tyskland"),
        &format!("AAA har erhållit en fast order på {mw} MW med V150-4,2 MW turbiner."),
        Some(pct),
    )
    .await;
}

/// Six turbine orders (68 to 600 MW) and the six money orders.
async fn mw_orders(w: &World) {
    for (day, mw, pct) in [
        (10, 68, "-1"),
        (11, 120, "1"),
        (12, 250, "3"),
        (13, 293, "4"),
        (16, 400, "2"),
        (17, 600, "5"),
    ] {
        order_in_mw(w, &format!("m{day}"), day, mw, pct).await;
    }
}

fn limits_in_mw(min_mw: &str) -> ProposedLimits {
    ProposedLimits {
        limits: Limits::new(Unit::Mw, dec(min_mw), None, 120, Vec::new()),
        rationale: "orders are stated in MW, not in money".into(),
        sources: vec!["https://example.com/annual-report".into()],
        proposed_by: Some("test".into()),
    }
}

#[sqlx::test]
async fn capacity_limits_are_stored_checked_and_read_back(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    mw_orders(&w).await;
    let stored = orders
        .propose("AAA", "XSTO", limits_in_mw("250"))
        .await
        .expect("propose");
    assert_eq!(
        stored.report.outcome,
        Outcome::Passed,
        "{:?}",
        stored.report.failed()
    );
    assert_eq!(stored.report.orders_with_value, 12);
    assert_eq!(stored.report.orders_bought, 4);
    assert_eq!(stored.report.largest_order, Some(dec("600")));
    assert_eq!(
        stored.report.unconverted, 6,
        "the six orders in SEK have no rate to MW"
    );
    assert!(stored
        .report
        .checks
        .iter()
        .any(|c| c.name == "min_firm_value_at_most_largest_order" && c.passed));
    assert_eq!(
        stored.version.limits,
        Limits::new(Unit::Mw, dec("250"), None, 120, Vec::new())
    );
    let row: (String, Decimal) =
        sqlx::query_as("SELECT unit, min_firm_value FROM order_limit_versions WHERE id = $1")
            .bind(stored.version.id)
            .fetch_one(&w.analyst)
            .await
            .expect("version row");
    assert_eq!(row, ("MW".into(), dec("250")));
    let active = orders.book().get("AAA", "XSTO").expect("active");
    assert_eq!(
        active.limits,
        Limits::new(Unit::Mw, dec("250"), None, 120, Vec::new())
    );

    let history = orders
        .history("AAA", "XSTO", now(), true)
        .await
        .expect("history");
    let row = history
        .rows
        .iter()
        .find(|r| r.news_id == "m13")
        .expect("the 293 MW order");
    assert_eq!(
        row.value,
        Some(analyst::orders::Quantity {
            amount: dec("293"),
            unit: analyst::orders::Unit::Mw
        })
    );

    let too_high = orders
        .propose("AAA", "XSTO", limits_in_mw("700"))
        .await
        .expect("propose");
    assert_eq!(too_high.version.status, "rejected");
    assert!(too_high
        .report
        .failed()
        .iter()
        .any(|c| c.name == "min_firm_value_at_most_largest_order"));
}

#[sqlx::test]
async fn the_unit_is_a_currency_or_mw_without_rates(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    let set = orders
        .set_override("AAA", "XSTO", limits_in_mw("300"))
        .await
        .expect("capacity override");
    assert_eq!(set.version.status, "active");
    for (unit, rates) in [
        (
            "MW",
            r#"[{"from": "EUR", "rate": "11", "as_of": "2026-03-20", "source": "x"}]"#,
        ),
        ("GW", "[]"),
        ("mw", "[]"),
        ("kronor", "[]"),
    ] {
        let inserted = sqlx::query(
            "INSERT INTO order_limit_versions (ticker, exchange_mic, version, origin, unit,
                 min_firm_value, hold_minutes, fx_rates, rationale, created_at, status,
                 status_changed_at)
             VALUES ('AAA', 'XSTO', 90, 'override', $1, 300, 120, $2::jsonb, 'r', now(),
                     'rejected', now())",
        )
        .bind(unit)
        .bind(rates)
        .execute(&w.analyst)
        .await;
        assert!(inserted.is_err(), "{unit} with {rates} was stored");
    }
    let zero = orders.set_override("AAA", "XSTO", limits_in_mw("0")).await;
    assert!(matches!(zero, Err(OrderError::OutOfRange(_))));
}

/// Two small orders on 10 March that together reach 25 MSEK at the second.
async fn busy_day(w: &World) {
    for (id, minute, msek) in [("d1", 0, 10), ("d2", 5, 15)] {
        announcement(
            w,
            id,
            utc(2026, 3, 10, 7, minute),
            &format!("AAA erhåller order värd {msek} MSEK"),
            &format!(
                "AAA har erhållit en order från en kund. Ordervärdet uppgår till {msek} MSEK."
            ),
            Some("5"),
        )
        .await;
    }
}

fn day_limits(min_msek: &str, day_msek: &str) -> ProposedLimits {
    let mut proposed = limits(min_msek);
    proposed.limits = proposed
        .limits
        .with_min_day_value(Some(dec(day_msek) * Decimal::from(1_000_000)));
    proposed
}

#[sqlx::test]
async fn a_day_limit_is_stored_and_its_days_are_checked(pool: PgPool) {
    let (w, _) = enabled_world(pool).await;
    let bars = Arc::new(CountingBars {
        asked: Mutex::new(0),
    });
    let orders = service(&w, Some(bars.clone() as Arc<dyn BarSource>));
    six_orders(&w).await;
    busy_day(&w).await;

    let without = orders
        .propose("AAA", "XSTO", limits("20"))
        .await
        .expect("propose");
    assert_eq!(without.version.limits.min_day_value, None);
    assert_eq!(without.report.orders_bought, 5);
    assert_eq!(bars.asked(), 6, "the busy day's orders are not asked for");

    let with = orders
        .propose("AAA", "XSTO", day_limits("20", "25"))
        .await
        .expect("propose");
    assert_eq!(with.version.status, "active", "{:?}", with.report.failed());
    assert_eq!(with.version.limits.min_day_value, Some(dec("25000000")));
    assert_eq!(with.report.orders_bought, 6);
    assert_eq!(with.report.day_total_buys, 1);
    assert_eq!(bars.asked(), 7, "only the crossing announcement's moves");
    assert_eq!(cached_outcome(&w, "d1").await, None);
    assert!(cached_outcome(&w, "d2").await.is_some());
    let active = orders.book().get("AAA", "XSTO").expect("active");
    assert_eq!(active.limits.min_day_value, Some(dec("25000000")));
}

#[sqlx::test]
async fn a_day_limit_below_the_firm_limit_is_rejected(pool: PgPool) {
    let (w, orders) = enabled_world(pool).await;
    six_orders(&w).await;
    let proposed = orders
        .propose("AAA", "XSTO", day_limits("20", "19"))
        .await
        .expect("stored as rejected");
    assert_eq!(proposed.version.status, "rejected");
    assert!(proposed
        .report
        .failed()
        .iter()
        .any(|c| c.name == "min_day_value_at_least_firm"));
    assert!(matches!(
        orders
            .set_override("AAA", "XSTO", day_limits("20", "19"))
            .await,
        Err(OrderError::OutOfRange(_))
    ));
}
