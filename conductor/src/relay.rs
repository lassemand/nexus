//! The webhook relay (`conductor-relay`): writes each webhook to Kafka.
//!
//! Hookdeck's listeners post to it on localhost, and it answers 200 only once
//! the broker has the message, so a webhook that arrives while conductor
//! restarts waits in the topic instead of being lost. It parses and verifies
//! nothing and holds no secret; conductor does that when it reads the message
//! ([`crate::consumer`]).
//!
//! One request is one message: the body unchanged, keyed by the provider's
//! delivery id, with the request path and the headers of [`FORWARDED`] as
//! Kafka headers.

use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Bytes,
    extract::{rejection::BytesRejection, DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, Uri},
    routing::post,
    Router,
};
use rdkafka::{
    error::KafkaError,
    message::{Header, OwnedHeaders},
    producer::{FutureProducer, FutureRecord, Producer},
    util::Timeout,
    ClientConfig,
};
use tokio::sync::Notify;

use crate::intake::{self, Source};

/// Where the relay listens: the Hookdeck listeners share its pod.
pub const DEFAULT_BIND: &str = "127.0.0.1:8788";

/// Topic the webhooks are written to.
pub const DEFAULT_TOPIC: &str = "conductor.webhooks";

/// Largest webhook body accepted.
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Largest Kafka message, which also holds the key and the headers. The
/// topic's `max.message.bytes` must not be smaller.
pub const MAX_MESSAGE_BYTES: usize = 3 * 1024 * 1024;

/// How long the broker may take before the sender is answered 503. Under
/// Hookdeck's delivery timeout of 60 s.
pub const PRODUCE_TIMEOUT: Duration = Duration::from_secs(30);

/// Kafka header with the request path, which says who sent the webhook.
pub const PATH_HEADER: &str = "path";

/// HTTP headers carried as Kafka headers when they are present.
pub const FORWARDED: [&str; 5] = [
    intake::GITHUB_EVENT_HEADER,
    intake::GITHUB_DELIVERY_HEADER,
    intake::GITHUB_SIGNATURE_HEADER,
    intake::LINEAR_DELIVERY_HEADER,
    intake::LINEAR_SIGNATURE_HEADER,
];

/// Why the relay stopped.
#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    /// The HTTP server failed.
    #[error("the receiver failed: {0}")]
    Serve(#[from] std::io::Error),
    /// The producer cannot be used any more; only a new process can go on.
    #[error("the Kafka producer failed for good: {0}")]
    Producer(String),
}

/// Writes webhooks to the topic.
pub struct Relay {
    producer: FutureProducer,
    topic: String,
    /// Signalled when the producer can no longer be used.
    broken: Notify,
}

impl Relay {
    /// Builds a relay to `topic` on `brokers`. A message the broker has not
    /// acknowledged within `timeout` is given up.
    pub fn new(
        brokers: &str,
        topic: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self, KafkaError> {
        let producer = ClientConfig::new()
            .set("bootstrap.servers", brokers)
            .set("client.id", "conductor-relay")
            .set("acks", "all")
            .set("enable.idempotence", "true")
            .set("linger.ms", "0")
            .set("message.timeout.ms", timeout.as_millis().to_string())
            .set("message.max.bytes", MAX_MESSAGE_BYTES.to_string())
            .create()?;
        for source in [Source::Linear, Source::Github] {
            metrics::counter!("conductor_relay_received_total", "source" => source.as_str())
                .increment(0);
        }
        metrics::counter!("conductor_relay_produce_failures_total").increment(0);
        metrics::counter!("conductor_relay_rejected_total", "reason" => "too_large").increment(0);
        Ok(Self {
            producer,
            topic: topic.into(),
            broken: Notify::new(),
        })
    }

    /// Writes one webhook and waits for the broker to acknowledge it.
    async fn produce(
        &self,
        source: Source,
        path: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> Result<(), KafkaError> {
        let mut carried = OwnedHeaders::new().insert(Header {
            key: PATH_HEADER,
            value: Some(path),
        });
        for name in FORWARDED {
            if let Some(value) = headers.get(name) {
                carried = carried.insert(Header {
                    key: name,
                    value: Some(value.as_bytes()),
                });
            }
        }
        let mut record = FutureRecord::<[u8], [u8]>::to(&self.topic)
            .payload(body)
            .headers(carried);
        if let Some(id) = headers.get(source.delivery_header()) {
            record = record.key(id.as_bytes());
        }
        self.producer
            .send(record, Timeout::After(PRODUCE_TIMEOUT))
            .await
            .map(|_| ())
            .map_err(|(e, _)| e)
    }
}

/// The receiver's routes: the two webhook paths.
pub fn router(relay: Arc<Relay>) -> Router {
    Router::new()
        .route(intake::LINEAR_PATH, post(receive))
        .route(intake::GITHUB_PATH, post(receive))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(relay)
}

async fn receive(
    State(relay): State<Arc<Relay>>,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> StatusCode {
    let Some(source) = Source::from_path(uri.path()) else {
        return StatusCode::NOT_FOUND;
    };
    metrics::counter!("conductor_relay_received_total", "source" => source.as_str()).increment(1);
    let body = match body {
        Ok(body) => body,
        Err(e) => {
            let status = e.status();
            tracing::warn!(source = source.as_str(), %status, error = %e, "webhook body not read");
            if status == StatusCode::PAYLOAD_TOO_LARGE {
                metrics::counter!("conductor_relay_rejected_total", "reason" => "too_large")
                    .increment(1);
            }
            return status;
        }
    };
    let delivery = headers
        .get(source.delivery_header())
        .and_then(|v| v.to_str().ok());
    match relay.produce(source, uri.path(), &headers, &body).await {
        Ok(()) => {
            tracing::info!(
                source = source.as_str(),
                delivery,
                bytes = body.len(),
                "webhook relayed"
            );
            StatusCode::OK
        }
        Err(e) => {
            metrics::counter!("conductor_relay_produce_failures_total").increment(1);
            tracing::error!(source = source.as_str(), delivery, error = %e, "webhook not written to Kafka; answering 503");
            if relay.producer.client().fatal_error().is_some() {
                relay.broken.notify_one();
            }
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

/// Serves until `shutdown` resolves, then answers the requests in flight.
/// Ends with an error when the producer fails for good, so that the process is
/// started again.
pub async fn serve(
    listener: tokio::net::TcpListener,
    relay: Arc<Relay>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), RelayError> {
    let stop = {
        let relay = Arc::clone(&relay);
        async move {
            tokio::select! {
                () = shutdown => {}
                () = relay.broken.notified() => {}
            }
        }
    };
    axum::serve(listener, router(Arc::clone(&relay)))
        .with_graceful_shutdown(stop)
        .await?;
    match relay.producer.client().fatal_error() {
        Some((_, reason)) => Err(RelayError::Producer(reason)),
        None => Ok(()),
    }
}
