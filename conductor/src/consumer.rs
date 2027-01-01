//! Reads the webhooks the relay ([`crate::relay`]) wrote to Kafka.
//!
//! A message goes through the same function as an HTTP request
//! ([`Intake::events`]), and its offset is committed only once each of its
//! events is safe to forget ([`Accepted::Done`] or [`Accepted::Dropped`]). So a webhook that arrives
//! while conductor is down, or whose work a shutdown or crash cut short, is
//! handled by the next process.
//!
//! The dispatcher's events are handled one after the other. Review events can
//! take minutes, so up to [`MAX_REVIEW_EVENTS`] of them run beside that. The
//! committed offset never passes the lowest one that is not finished;
//! messages read again after a restart are recognised by their delivery id.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use rdkafka::{
    consumer::{CommitMode, Consumer, StreamConsumer},
    error::KafkaError,
    message::{BorrowedMessage, Headers, Message},
    ClientConfig, Offset, TopicPartitionList,
};
use tokio::task::JoinSet;

use crate::{
    intake::{Intake, Source},
    relay::{DEFAULT_TOPIC, MAX_MESSAGE_BYTES, PATH_HEADER},
    Accepted, EventAcceptor, InboundEvent,
};

/// Conductor's consumer group.
pub const CONSUMER_GROUP: &str = "conductor";

/// Most review events handled at the same time.
pub const MAX_REVIEW_EVENTS: usize = 50;

/// How often the shutdown flag is looked at while nothing arrives.
const STOP_CHECK: Duration = Duration::from_millis(100);

/// First pause before an event the database failed on is tried again; doubled
/// each time.
const RETRY_START: Duration = Duration::from_millis(500);

/// Longest pause before an event is handed over again.
const RETRY_MAX: Duration = Duration::from_secs(30);

/// Settings of the webhook consumer.
#[derive(Debug, Clone, clap::Args)]
pub struct ConsumerArgs {
    /// Kafka bootstrap servers to read webhooks from; empty turns the
    /// consumer off.
    #[arg(long, env = "KAFKA_BROKERS", default_value = "")]
    pub kafka_brokers: String,

    /// Topic the relay writes webhooks to.
    #[arg(long, env = "CONDUCTOR_WEBHOOK_TOPIC", default_value = DEFAULT_TOPIC)]
    pub webhook_topic: String,
}

/// A message not finished yet.
struct Open {
    /// Its events still being handled, over every copy that was read.
    events: usize,
    /// The worst outcome of those that ended.
    worst: Accepted,
}

/// The offsets of one partition that were read but may not be committed yet.
#[derive(Default)]
struct Progress {
    open: BTreeMap<i64, Open>,
    next: i64,
    committed: Option<i64>,
}

impl Progress {
    /// Records a message as read, with this many events to handle.
    fn read(&mut self, offset: i64, events: usize) {
        self.next = offset + 1;
        if events > 0 {
            self.open
                .entry(offset)
                .or_insert(Open {
                    events: 0,
                    worst: Accepted::Done,
                })
                .events += events;
        }
    }

    /// Records the end of one of a message's events. Returns the message's
    /// outcome once all of them are over. A message with a deferred event is
    /// never over.
    fn finished(&mut self, offset: i64, outcome: Accepted) -> Option<Accepted> {
        let open = self.open.get_mut(&offset)?;
        open.worst = open.worst.max(outcome);
        open.events = open.events.saturating_sub(1);
        let worst = open.worst;
        if open.events > 0 || worst > Accepted::Dropped {
            return None;
        }
        self.open.remove(&offset);
        Some(worst)
    }

    /// The offset to commit, if it changed: the lowest unfinished one.
    fn next_commit(&mut self) -> Option<i64> {
        let lowest = self.open.keys().next().copied();
        let position = lowest.map_or(self.next, |open| open.min(self.next));
        (self.committed.replace(position) != Some(position)).then_some(position)
    }
}

/// Where a message is in the topic, and who sent it.
#[derive(Debug, Clone, Copy)]
struct At {
    partition: i32,
    offset: i64,
    source: &'static str,
}

/// Reads webhooks from Kafka and hands their events to conductor.
pub struct WebhookConsumer {
    consumer: Arc<StreamConsumer>,
    topic: String,
    intake: Intake,
    acceptor: Arc<dyn EventAcceptor>,
    shutting_down: Arc<AtomicBool>,
    progress: HashMap<i32, Progress>,
    reviews: JoinSet<(At, Accepted)>,
}

impl WebhookConsumer {
    /// Builds the consumer. Kafka need not be reachable.
    pub fn new(
        brokers: &str,
        topic: impl Into<String>,
        intake: Intake,
        acceptor: Arc<dyn EventAcceptor>,
        shutting_down: Arc<AtomicBool>,
    ) -> Result<Self, KafkaError> {
        let max_message = MAX_MESSAGE_BYTES.to_string();
        let consumer: StreamConsumer = ClientConfig::new()
            .set("bootstrap.servers", brokers)
            .set("group.id", CONSUMER_GROUP)
            .set("client.id", "conductor")
            .set("enable.auto.commit", "false")
            .set("auto.offset.reset", "earliest")
            .set("fetch.message.max.bytes", &max_message)
            .set("topic.metadata.refresh.interval.ms", "30000")
            // A crashed process leaves the group only when this is over.
            .set("session.timeout.ms", "10000")
            // Reading pauses while a slow event is waited for. There is one
            // consumer, so giving its partition away would help nobody.
            .set("max.poll.interval.ms", "86400000")
            .create()?;
        let topic = topic.into();
        consumer.subscribe(&[topic.as_str()])?;
        Ok(Self {
            consumer: Arc::new(consumer),
            topic,
            intake,
            acceptor,
            shutting_down,
            progress: HashMap::new(),
            reviews: JoinSet::new(),
        })
    }

    fn stopping(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// Reads until conductor shuts down, then waits for the review events that
    /// are running and commits what is finished.
    ///
    /// The Kafka client reconnects by itself, with its own backoff, and queues
    /// its errors in front of the messages: pausing on one would only delay the
    /// webhooks behind it once Kafka is back.
    pub async fn run(mut self) {
        tracing::info!(topic = %self.topic, group = CONSUMER_GROUP, "webhooks are read from Kafka");
        let consumer = Arc::clone(&self.consumer);
        while !self.stopping() {
            tokio::select! {
                Some(ended) = self.reviews.join_next(), if !self.reviews.is_empty() => {
                    self.review_ended(ended);
                }
                received = consumer.recv() => match received {
                    Ok(_) if self.stopping() => break,
                    Ok(message) => self.handle(&message).await,
                    Err(error) => {
                        tracing::warn!(%error, "cannot read webhooks from Kafka; the client reconnects");
                    }
                },
                () = tokio::time::sleep(STOP_CHECK) => {}
            }
        }
        tracing::info!(
            running = self.reviews.len(),
            "no more webhooks are read; finishing the review events that are running"
        );
        while let Some(ended) = self.reviews.join_next().await {
            self.review_ended(ended);
        }
        self.leave().await;
    }

    /// Handles one message: the dispatcher's events before the next message is
    /// read, the review events beside it.
    async fn handle(&mut self, message: &BorrowedMessage<'_>) {
        let (partition, offset) = (message.partition(), message.offset());
        let (source, parsed) = self.parse(message);
        let at = At {
            partition,
            offset,
            source,
        };
        let events = parsed.unwrap_or_else(|outcome| {
            tracing::warn!(partition, offset, outcome, "webhook message skipped");
            count(source, outcome);
            Vec::new()
        });
        self.progress
            .entry(partition)
            .or_default()
            .read(offset, events.len());
        for event in events {
            let handled = settle(
                Arc::clone(&self.acceptor),
                event.clone(),
                Arc::clone(&self.shutting_down),
                source,
            );
            if event.is_for_reviews() {
                while self.reviews.len() >= MAX_REVIEW_EVENTS {
                    if let Some(ended) = self.reviews.join_next().await {
                        self.review_ended(ended);
                    }
                }
                self.reviews
                    .spawn(async move { (at, guarded(handled).await) });
            } else {
                let outcome = guarded(handled).await;
                self.event_ended(at, outcome);
            }
        }
        self.commit();
    }

    /// The source and the events of a message, or the outcome it is skipped
    /// with.
    fn parse(
        &self,
        message: &BorrowedMessage<'_>,
    ) -> (&'static str, Result<Vec<InboundEvent>, &'static str>) {
        let mut headers = HeaderMap::new();
        let mut source = None;
        for header in message.headers().into_iter().flat_map(|h| h.iter()) {
            let Some(value) = header.value else { continue };
            if header.key == PATH_HEADER {
                source = std::str::from_utf8(value).ok().and_then(Source::from_path);
            } else if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(header.key.as_bytes()),
                HeaderValue::from_bytes(value),
            ) {
                headers.insert(name, value);
            }
        }
        let Some(source) = source else {
            return ("unknown", Err("bad_payload"));
        };
        let body = message.payload().unwrap_or_default();
        let parsed = match self.intake.events(source, &headers, body) {
            Ok(events) if events.is_empty() => {
                count(source.as_str(), "ignored");
                Ok(events)
            }
            Ok(events) => Ok(events),
            Err(rejected) => Err(rejected.as_str()),
        };
        (source.as_str(), parsed)
    }

    fn review_ended(&mut self, ended: Result<(At, Accepted), tokio::task::JoinError>) {
        match ended {
            Ok((at, outcome)) => {
                self.event_ended(at, outcome);
                self.commit();
            }
            Err(error) => tracing::error!(%error, "a review event was lost track of"),
        }
    }

    fn event_ended(&mut self, at: At, outcome: Accepted) {
        if outcome > Accepted::Dropped {
            tracing::info!(
                offset = at.offset,
                "webhook left to the next process; not committed"
            );
            count(at.source, "deferred");
        }
        let progress = self.progress.entry(at.partition).or_default();
        match progress.finished(at.offset, outcome) {
            Some(Accepted::Dropped) => count(at.source, "dropped"),
            Some(_) => count(at.source, "done"),
            None => {}
        }
    }

    fn pending(&mut self) -> Option<TopicPartitionList> {
        let mut list = TopicPartitionList::new();
        for (partition, progress) in &mut self.progress {
            if let Some(offset) = progress.next_commit() {
                if let Err(error) =
                    list.add_partition_offset(&self.topic, *partition, Offset::Offset(offset))
                {
                    tracing::error!(%error, offset, "cannot commit this offset");
                }
            }
        }
        (list.count() > 0).then_some(list)
    }

    fn commit(&mut self) {
        let Some(list) = self.pending() else {
            return;
        };
        if let Err(error) = self.consumer.commit(&list, CommitMode::Async) {
            tracing::warn!(%error, "cannot commit the webhook offsets");
        }
    }

    /// Commits what is finished once more, and waits for the broker: an
    /// earlier commit may still be on its way.
    async fn leave(mut self) {
        for progress in self.progress.values_mut() {
            progress.committed = None;
        }
        let Some(list) = self.pending() else {
            return;
        };
        let consumer = Arc::clone(&self.consumer);
        let committed =
            tokio::task::spawn_blocking(move || consumer.commit(&list, CommitMode::Sync)).await;
        match committed {
            Ok(Ok(())) => tracing::info!("webhook offsets committed"),
            Ok(Err(error)) => tracing::warn!(%error, "cannot commit the webhook offsets"),
            Err(error) => tracing::error!(%error, "committing the webhook offsets failed"),
        }
    }
}

/// Handles an event until it is done, or conductor shuts down.
async fn settle(
    acceptor: Arc<dyn EventAcceptor>,
    event: InboundEvent,
    shutting_down: Arc<AtomicBool>,
    source: &'static str,
) -> Accepted {
    let mut pause = RETRY_START;
    loop {
        match acceptor.accept(event.clone()).await {
            Accepted::Retry => {}
            outcome => return outcome,
        }
        count(source, "retry");
        tracing::warn!(
            retry_in_ms = pause.as_millis() as u64,
            "webhook not handled; the database failed"
        );
        if !sleep_unless_stopping(pause, &shutting_down).await {
            return Accepted::Deferred;
        }
        pause = (pause * 2).min(RETRY_MAX);
    }
}

/// Sleeps, and returns `false` as soon as conductor shuts down.
async fn sleep_unless_stopping(pause: Duration, shutting_down: &AtomicBool) -> bool {
    let until = tokio::time::Instant::now() + pause;
    while tokio::time::Instant::now() < until {
        if shutting_down.load(Ordering::SeqCst) {
            return false;
        }
        tokio::time::sleep(STOP_CHECK).await;
    }
    !shutting_down.load(Ordering::SeqCst)
}

/// Runs `handled` on its own task, so that a panic ends neither the consumer
/// nor, by being read again after every restart, all the webhooks behind it.
async fn guarded(
    handled: impl std::future::Future<Output = Accepted> + Send + 'static,
) -> Accepted {
    let mut task = JoinSet::new();
    task.spawn(handled);
    match task.join_next().await {
        Some(Ok(outcome)) => outcome,
        Some(Err(error)) if error.is_panic() => {
            tracing::error!(%error, "handling a webhook panicked; it is skipped");
            Accepted::Dropped
        }
        _ => Accepted::Deferred,
    }
}

fn count(source: &'static str, outcome: &'static str) {
    metrics::counter!("conductor_webhook_consumed_total", "source" => source, "outcome" => outcome)
        .increment(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_past_the_lowest_unfinished_offset_is_committed() {
        let mut p = Progress::default();
        p.read(5, 1);
        p.read(6, 0);
        p.read(7, 2);
        assert_eq!(p.next_commit(), Some(5));
        assert_eq!(p.finished(7, Accepted::Done), None, "one event is left");
        assert_eq!(p.finished(7, Accepted::Done), Some(Accepted::Done));
        assert_eq!(p.next_commit(), None, "5 still holds the rest back");
        assert_eq!(p.finished(5, Accepted::Done), Some(Accepted::Done));
        assert_eq!(p.next_commit(), Some(8));
        assert_eq!(p.next_commit(), None);
    }

    #[test]
    fn a_deferred_event_holds_its_message_back_for_good() {
        let mut p = Progress::default();
        p.read(1, 2);
        p.read(2, 1);
        assert_eq!(p.finished(1, Accepted::Deferred), None);
        assert_eq!(p.finished(1, Accepted::Done), None);
        assert_eq!(p.finished(2, Accepted::Done), Some(Accepted::Done));
        assert_eq!(p.next_commit(), Some(1));
    }

    #[test]
    fn a_message_read_twice_is_finished_when_both_copies_are() {
        let mut p = Progress::default();
        p.read(3, 1);
        p.read(4, 1);
        p.read(3, 1);
        assert_eq!(p.next_commit(), Some(3));
        assert_eq!(p.finished(3, Accepted::Done), None);
        assert_eq!(p.finished(3, Accepted::Done), Some(Accepted::Done));
        assert_eq!(p.next_commit(), Some(4));
    }

    #[test]
    fn a_dropped_event_lets_its_message_go_and_is_told_apart() {
        let mut p = Progress::default();
        p.read(1, 2);
        assert_eq!(p.finished(1, Accepted::Dropped), None);
        assert_eq!(p.finished(1, Accepted::Done), Some(Accepted::Dropped));
        assert_eq!(p.next_commit(), Some(2));
    }
}
