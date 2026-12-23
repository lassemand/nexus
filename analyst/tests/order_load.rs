//! Load on the order path (NEX-354): 50 order announcements within one
//! second, spread over 30 enabled companies, with the market open and a
//! healthy quote stream. Each is decided and handed to the trade runner on
//! the consumer's hot path, which reads its entry quote from the quote book
//! before the decision is written (NEX-351's target: 50 ms at p99 from
//! receiving an announcement to reading the entry price).
//!
//! Real time, in the serial nextest group (`.config/nextest.toml`): the
//! assertion is loose (p99 under 250 ms) so CI load cannot fail it at
//! random; the measured numbers are printed (`-- --nocapture`) and recorded
//! in `docs/validation/analyst-orders.md`.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use analyst::orders::decide::Limits;
use analyst::orders::limits::ActiveLimits;
use analyst::orders::live::{
    NewOrderDecision, OrderInput, OrderProcessor, OrderStore, RecentDecision, Stored, Upgraded,
};
use analyst::orders::Currency;
use analyst::orders::Unit;
use analyst::quote_book::key;
use analyst::release::Receipt;
use analyst::{Clock, TradeHandOff, TradeRunner, TradeSignal};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use common::trading::{dec, quote, rig, sto};

const COMPANIES: usize = 30;
const ANNOUNCEMENTS: usize = 50;

#[derive(Default)]
struct Orders {
    rows: Mutex<Vec<String>>,
}

#[async_trait]
impl OrderStore for Orders {
    async fn insert(
        &self,
        decision: &NewOrderDecision,
        _of: Option<i64>,
    ) -> Result<Stored, sqlx::Error> {
        let mut rows = self.rows.lock().expect("lock");
        rows.push(decision.news_id.clone());
        Ok(Stored::Inserted(i64::try_from(rows.len()).expect("small")))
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

    async fn day_rows(
        &self,
        _since: chrono::NaiveDate,
    ) -> Result<Vec<analyst::orders::day::DayRow>, sqlx::Error> {
        Ok(Vec::new())
    }
}

struct Timed {
    runner: TradeRunner,
    handed: Arc<Mutex<Vec<Instant>>>,
}

impl TradeHandOff for Timed {
    fn hand_off(&self, signal: TradeSignal) {
        self.runner.hand_off(signal);
        self.handed.lock().expect("lock").push(Instant::now());
    }
}

fn ticker(i: usize) -> String {
    format!("C{i:02}")
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    let rank = ((p / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

#[tokio::test(flavor = "current_thread")]
async fn fifty_announcements_in_a_second_over_thirty_companies_meet_the_entry_budget() {
    let start = sto(11, 10, 11, 0, 0);
    let rig = rig(start, Duration::ZERO, 8, |_| Ok(quote("99.50", "100.00")));
    let names: Vec<String> = (0..COMPANIES).map(ticker).collect();
    rig.book
        .set_standing(names.iter().map(|t| key(t, "XSTO")).collect());
    rig.book.on_connected();
    rig.book.on_heartbeat(true);
    for (i, name) in names.iter().enumerate() {
        let mut q = quote("99.50", "100.00");
        q.saxo_last_updated = Some((rig.clock.now() - ChronoDuration::seconds(1)).to_rfc3339());
        rig.book.apply(&key(name, "XSTO"), q, i as u64 + 1);
    }
    let book = Arc::clone(&rig.book);
    let alive = tokio::spawn(async move {
        loop {
            book.on_heartbeat(true);
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });

    let handed = Arc::new(Mutex::new(Vec::new()));
    let processor = Arc::new(OrderProcessor::new(
        analyst::orders::limits::LimitsBook::new(),
        Arc::new(Orders::default()),
        Arc::new(Timed {
            runner: rig.runner.clone(),
            handed: Arc::clone(&handed),
        }),
        rig.clock.clone(),
        Duration::from_secs(15 * 60),
        Duration::from_secs(30 * 60),
    ));
    let limits = Limits::new(
        Unit::Currency(Currency::SEK),
        dec("20000000"),
        None,
        15,
        Vec::new(),
    );
    processor.book().set(
        names
            .iter()
            .map(|t| {
                (
                    (t.clone(), "XSTO".to_owned()),
                    ActiveLimits {
                        version_id: 1,
                        version: 1,
                        origin: "agent".into(),
                        limits: limits.clone(),
                    },
                )
            })
            .collect(),
        names
            .iter()
            .map(|t| ((t.clone(), "XSTO".to_owned()), Some(Currency::SEK)))
            .collect::<HashMap<_, _>>(),
    );

    let began = Instant::now();
    let mut latencies = Vec::with_capacity(ANNOUNCEMENTS);
    let mut writes = Vec::new();
    for i in 0..ANNOUNCEMENTS {
        let name = &names[i % COMPANIES];
        let input = OrderInput {
            news_id: format!("n{i}"),
            ticker: name.clone(),
            exchange_mic: "XSTO".into(),
            lang: "sv".into(),
            title: format!("{name} erhåller order värd {} MSEK", 25 + i),
            url: None,
            text: format!(
                "{name} har erhållit en order från en kund. Ordervärdet uppgår till {} MSEK.",
                25 + i
            ),
            published_at: rig.clock.now() - ChronoDuration::milliseconds(800),
            home_currency: Some(Currency::SEK),
        };
        let receipt = Receipt::now(rig.clock.as_ref());
        let pending = processor
            .decide(&input, receipt)
            .unwrap_or_else(|e| panic!("n{i}: {e:?}"));
        let read = *handed.lock().expect("lock").last().expect("handed over");
        latencies.push(read - receipt.started);
        let writer = Arc::clone(&processor);
        writes.push(tokio::spawn(async move {
            writer.write(pending).await;
        }));
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let spread = began.elapsed();
    for write in writes {
        write.await.expect("write");
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    alive.abort();

    let mut sorted = latencies.clone();
    sorted.sort();
    let (p50, p99, max) = (
        percentile(&sorted, 50.0),
        percentile(&sorted, 99.0),
        *sorted.last().expect("measured"),
    );
    println!(
        "order load: {ANNOUNCEMENTS} announcements over {COMPANIES} companies in {spread:?}; receipt to entry price p50 {p50:?}, p99 {p99:?}, max {max:?}"
    );
    assert!(
        spread <= Duration::from_millis(1500),
        "sent within about a second: {spread:?}"
    );
    let trades = rig.store.trades();
    assert_eq!(trades.len(), ANNOUNCEMENTS, "every buy is traded");
    assert!(
        trades
            .iter()
            .all(|t| t.entry_quote_source.as_deref() == Some("stream")),
        "every entry price came from the quote book"
    );
    assert!(
        p99 < Duration::from_millis(250),
        "p99 {p99:?} (target 50 ms; the bound is loose for CI)"
    );
}
