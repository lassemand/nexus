//! The order path's consumer of `special.events` (NEX-351), apart from the
//! report path: its own group, so neither can delay or stop the other.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use model::generated::SpecialEvent;
use prost::Message;
use rdkafka::consumer::{CommitMode, Consumer, StreamConsumer};
use rdkafka::error::KafkaError;
use rdkafka::topic_partition_list::{Offset, TopicPartitionList};
use rdkafka::{ClientConfig, Message as KafkaMessage};
use telemetry::trace::OpenTelemetrySpanExt;
use tokio::task::JoinSet;
use tracing::field::Empty;
use tracing::{debug, info, info_span, warn, Instrument, Span};

use super::limits::LimitsBook;
use super::live::{classify, OrderClassified, OrderInput, OrderProcessor};
use crate::metrics;
use crate::offsets::OffsetTracker;
use crate::release::Receipt;

/// The Kafka consumer group of the order path.
pub const ORDERS_GROUP: &str = "analyst-orders";

const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const ERROR_PAUSE: Duration = Duration::from_secs(1);

/// What the consumer does with a message.
pub enum Prepared {
    /// Not for the order path; the reason labels the metric `ignored_<reason>`.
    Ignore(&'static str),
    /// An announcement of an enabled company, with its `process special.events`
    /// span.
    Process(Box<OrderInput>, Span),
}

/// Decodes and classifies `message` against the in-memory book. Only an
/// announcement of an enabled company gets a span.
pub fn prepare<M: KafkaMessage>(message: &M, book: &LimitsBook) -> Prepared {
    let event = match message.payload().map(SpecialEvent::decode) {
        Some(Ok(event)) => event,
        Some(Err(error)) => {
            debug!(%error, "undecodable event");
            return Prepared::Ignore("undecodable");
        }
        None => return Prepared::Ignore("no_payload"),
    };
    match classify(&event, book) {
        OrderClassified::Ignore(reason) => Prepared::Ignore(reason),
        OrderClassified::Process(input) => {
            let span = consumer_span(message, &input);
            Prepared::Process(input, span)
        }
    }
}

/// The `process special.events` span of an order announcement, continuing
/// the `traceparent` in its headers, as the report path does.
pub fn consumer_span<M: KafkaMessage>(message: &M, input: &OrderInput) -> Span {
    let key = message
        .key()
        .map(|key| String::from_utf8_lossy(key).into_owned())
        .unwrap_or_default();
    let span = info_span!(
        "process special.events",
        otel.kind = "consumer",
        messaging.system = "kafka",
        messaging.destination.name = message.topic(),
        messaging.kafka.message.key = key.as_str(),
        messaging.kafka.message.offset = message.offset(),
        messaging.destination.partition.id = message.partition(),
        messaging.consumer.group.name = ORDERS_GROUP,
        nexus.ticker = input.ticker.as_str(),
        nexus.exchange_mic = input.exchange_mic.as_str(),
        mfn.news_id = input.news_id.as_str(),
        nexus.lang = input.lang.as_str(),
        nexus.path = "order",
        nexus.decision = Empty,
        nexus.trace_parent_missing = Empty
    );
    let linked = telemetry::kafka::extract(message)
        .map(|parent| span.set_parent(parent).is_ok())
        .unwrap_or(false);
    if !linked {
        span.record("nexus.trace_parent_missing", true);
    }
    span
}

fn lock(tracker: &Mutex<OffsetTracker>) -> std::sync::MutexGuard<'_, OffsetTracker> {
    tracker.lock().unwrap_or_else(|p| p.into_inner())
}

fn finish(
    consumer: &StreamConsumer,
    tracker: &Mutex<OffsetTracker>,
    topic: &str,
    partition: i32,
    offset: i64,
) {
    let Some(next) = lock(tracker).done(topic, partition, offset) else {
        return;
    };
    let mut list = TopicPartitionList::new();
    if let Err(error) = list.add_partition_offset(topic, partition, Offset::Offset(next)) {
        warn!(%error, "could not build the offset to commit");
        return;
    }
    if let Err(error) = consumer.commit(&list, CommitMode::Async) {
        warn!(%error, partition, next, "could not commit the order offset");
    }
}

/// Consumes `topic` in group `analyst-orders`, starting at the latest offset
/// on a first start, until `shutdown` completes.
///
/// Each announcement is decided and handed to the runner in the loop itself
/// (no database, no network; the runner reads the entry quote at once), and
/// written in its own task. Offsets are committed only when everything before
/// them is written ([`OffsetTracker`]).
pub async fn run_order_consumer(
    brokers: &str,
    topic: &str,
    processor: Arc<OrderProcessor>,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), KafkaError> {
    let consumer: Arc<StreamConsumer> = Arc::new(
        ClientConfig::new()
            .set("bootstrap.servers", brokers)
            .set("group.id", ORDERS_GROUP)
            .set("auto.offset.reset", "latest")
            .set("enable.auto.commit", "false")
            .create()?,
    );
    consumer.subscribe(&[topic])?;
    info!(%brokers, %topic, group = ORDERS_GROUP, "order consumer started");
    let tracker = Arc::new(Mutex::new(OffsetTracker::new()));
    let mut tasks: JoinSet<()> = JoinSet::new();
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let message = tokio::select! {
            () = &mut shutdown => break,
            received = consumer.recv() => received,
        };
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                warn!(%error, "order consumer error");
                tokio::time::sleep(ERROR_PAUSE).await;
                continue;
            }
        };
        let receipt = Receipt::now(processor.clock().as_ref());
        let (partition, offset) = (message.partition(), message.offset());
        lock(&tracker).begin(topic, partition, offset);
        match prepare(&message, processor.book()) {
            Prepared::Ignore(reason) => {
                metrics::order_event(&format!("ignored_{reason}"));
                finish(&consumer, &tracker, topic, partition, offset);
            }
            Prepared::Process(input, span) => {
                let decided = span.in_scope(|| processor.decide(&input, receipt));
                match decided {
                    Err(_) => finish(&consumer, &tracker, topic, partition, offset),
                    Ok(pending) => {
                        let processor = Arc::clone(&processor);
                        let consumer = Arc::clone(&consumer);
                        let tracker = Arc::clone(&tracker);
                        let topic = topic.to_owned();
                        tasks.spawn(
                            async move {
                                processor.write(pending).await;
                                finish(&consumer, &tracker, &topic, partition, offset);
                            }
                            .instrument(span),
                        );
                    }
                }
            }
        }
        while tasks.try_join_next().is_some() {}
    }
    info!(in_flight = tasks.len(), "order consumer stopping");
    let _ = tokio::time::timeout(SHUTDOWN_GRACE, async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}
