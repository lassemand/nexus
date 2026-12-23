//! The spans of the order path (NEX-351): the announcement's trace from
//! `nordic-live` continues through the decision, as on the report path.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use analyst::orders::consumer::{prepare, Prepared};
use analyst::orders::limits::LimitsBook;
use analyst::orders::live::{
    NewOrderDecision, OrderProcessed, OrderProcessor, OrderStore, RecentDecision, Stored, Upgraded,
};
use analyst::orders::Currency;
use analyst::{ManualClock, NoopHandOff, Receipt};
use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use model::generated::SpecialEvent;
use prost::Message;
use rdkafka::message::{Header, OwnedHeaders, OwnedMessage};
use rdkafka::Timestamp;
use telemetry::trace::testing::Harness;
use tracing::instrument::WithSubscriber;
use tracing::Instrument;

const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const PARENT_ID: &str = "00f067aa0ba902b7";

#[derive(Default)]
struct Rows(Mutex<Vec<NewOrderDecision>>);

#[async_trait]
impl OrderStore for Rows {
    async fn insert(
        &self,
        decision: &NewOrderDecision,
        _of: Option<i64>,
    ) -> Result<Stored, sqlx::Error> {
        let mut rows = self.0.lock().expect("lock");
        rows.push(decision.clone());
        Ok(Stored::Inserted(i64::try_from(rows.len()).expect("small")))
    }

    async fn upgrade(
        &self,
        _first: i64,
        _upgraded: &NewOrderDecision,
        _version: &NewOrderDecision,
    ) -> Result<Upgraded, sqlx::Error> {
        Ok(Upgraded::AlreadySettled)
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

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 10, 10, 0, 5)
        .single()
        .expect("instant")
}

fn announcement() -> SpecialEvent {
    SpecialEvent {
        ticker: "AAA".into(),
        event_type: "company_announcement".into(),
        occurred_at_unix_secs: now().timestamp() - 3,
        description: "AAA erhåller order värd 25 MSEK".into(),
        exchange_mic: "XSTO".into(),
        source: "mfn".into(),
        source_id: "6f9619ff-8b86-d011-b42d-00cf4fc964ff".into(),
        lang: "sv".into(),
        text: "AAA har erhållit en order från en kund. Ordervärdet uppgår till 25 MSEK.".into(),
        ..SpecialEvent::default()
    }
}

fn message(event: &SpecialEvent, traceparent: &str) -> OwnedMessage {
    OwnedMessage::new(
        Some(event.encode_to_vec()),
        Some(b"AAA:XSTO".to_vec()),
        "special.events".to_owned(),
        Timestamp::NotAvailable,
        0,
        42,
        Some(OwnedHeaders::new().insert(Header {
            key: "traceparent",
            value: Some(traceparent),
        })),
    )
}

#[tokio::test]
async fn an_order_announcement_continues_its_trace() {
    let harness = Harness::new();
    let book = LimitsBook::new();
    book.set(
        Default::default(),
        [(("AAA".to_owned(), "XSTO".to_owned()), Some(Currency::SEK))]
            .into_iter()
            .collect(),
    );
    let rows = Arc::new(Rows::default());
    let clock = Arc::new(ManualClock::new(now()));
    let processor = OrderProcessor::new(
        book.clone(),
        rows.clone(),
        Arc::new(NoopHandOff),
        clock.clone(),
        Duration::from_secs(900),
        Duration::from_secs(7200),
    );
    let traceparent = format!("00-{TRACE_ID}-{PARENT_ID}-01");
    let message = message(&announcement(), &traceparent);
    let processed = async {
        let Prepared::Process(input, span) = prepare(&message, &book) else {
            panic!("an enabled company's announcement passes");
        };
        let receipt = Receipt::now(clock.as_ref());
        let pending = span
            .in_scope(|| processor.decide(&input, receipt))
            .expect("an order");
        processor.write(pending).instrument(span).await
    }
    .with_subscriber(harness.subscriber())
    .await;
    assert!(matches!(processed, OrderProcessed::Decided(_)));
    let spans = harness.spans();
    let consumer = harness.span("process special.events");
    assert_eq!(consumer.parent_span_id.to_string(), PARENT_ID);
    for child in [
        "analyst.order_decide",
        "analyst.hand_off",
        "analyst.order_decision_write",
    ] {
        assert_eq!(
            harness.span(child).parent_span_id,
            consumer.span_context.span_id(),
            "{child} is a child of the consumer span"
        );
    }
    assert!(spans
        .iter()
        .all(|span| span.span_context.trace_id().to_string() == TRACE_ID));
    let stored = rows.0.lock().expect("lock").clone();
    assert_eq!(stored[0].trace_id.as_deref(), Some(TRACE_ID));
}

#[tokio::test]
async fn other_events_make_no_spans() {
    let harness = Harness::new();
    let book = LimitsBook::new();
    let mut report = announcement();
    report.event_type = "quarterly_report".into();
    let traceparent = format!("00-{TRACE_ID}-{PARENT_ID}-01");
    let prepared = async { prepare(&message(&report, &traceparent), &book) }
        .with_subscriber(harness.subscriber())
        .await;
    assert!(matches!(prepared, Prepared::Ignore("event_type")));
    assert!(harness.spans().is_empty());
}
