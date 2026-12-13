//! The Kafka loop the profile triggers share: one consumer group on one
//! topic, from the latest offset on a first start, an offset committed only
//! after its message was handled.

use std::time::Duration;

use async_trait::async_trait;
use model::registry::Origin;
use rdkafka::consumer::{CommitMode, Consumer, StreamConsumer};
use rdkafka::error::KafkaError;
use rdkafka::{ClientConfig, Message as KafkaMessage};
use tracing::{info, warn};

const RETRY_START: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(30);

/// Handles the payload of one message. Only an unavailable database is an
/// error: the message is then handled again, after a growing pause, which holds
/// the partition rather than lose it.
#[async_trait]
pub trait PayloadHandler: Send + Sync {
    /// Handles one payload.
    async fn handle(&self, payload: &[u8]) -> Result<(), sqlx::Error>;

    /// Handles one payload with the sender headers of its message (NEX-342).
    /// Only the `company.tickers` handler reads them.
    async fn handle_with_origin(&self, payload: &[u8], origin: &Origin) -> Result<(), sqlx::Error> {
        let _ = origin;
        self.handle(payload).await
    }
}

/// Consumes `topic` in `group` until `shutdown` completes, handing every
/// payload to `handler`. On shutdown during a retry the offset is not
/// committed, so the message is handled again on the next start.
pub async fn consume(
    brokers: &str,
    topic: &str,
    group: &str,
    handler: &dyn PayloadHandler,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), KafkaError> {
    let consumer: StreamConsumer = ClientConfig::new()
        .set("bootstrap.servers", brokers)
        .set("group.id", group)
        .set("auto.offset.reset", "latest")
        .set("enable.auto.commit", "false")
        .create()?;
    consumer.subscribe(&[topic])?;
    info!(%brokers, %topic, %group, "profile consumer started");
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let message = tokio::select! {
            () = &mut shutdown => return Ok(()),
            received = consumer.recv() => received,
        };
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                warn!(%error, %group, "profile consumer error");
                tokio::time::sleep(RETRY_START).await;
                continue;
            }
        };
        let mut pause = RETRY_START;
        loop {
            let handled = match message.payload() {
                Some(payload) => {
                    handler
                        .handle_with_origin(payload, &Origin::from_kafka(message.headers()))
                        .await
                }
                None => Ok(()),
            };
            match handled {
                Ok(()) => break,
                Err(error) => {
                    warn!(%error, %group, retry_in = ?pause, "message not handled, will retry");
                    tokio::select! {
                        () = &mut shutdown => return Ok(()),
                        () = tokio::time::sleep(pause) => {}
                    }
                    pause = (pause * 2).min(RETRY_MAX);
                }
            }
        }
        if let Err(error) = consumer.commit_message(&message, CommitMode::Async) {
            warn!(%error, %group, "could not commit the offset");
        }
    }
}
