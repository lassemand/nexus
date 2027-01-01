//! Deduplication of the webhook deliveries the review path handles.
//!
//! A delivery is recorded only once its work is done, so one whose work was
//! cut short is handled again when it is redelivered. Until then an in-memory
//! claim keeps two copies from running at the same time.

use std::collections::HashSet;
use std::future::Future;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use tokio::sync::Notify;

use super::{InFlight, Reviews, MAX_RETRY_DELAY};
use crate::Accepted;

/// First pause before recording a finished delivery is tried again.
const MARK_RETRY: Duration = Duration::from_millis(200);

/// The deliveries being handled now.
#[derive(Default)]
pub(super) struct Deliveries {
    handling: StdMutex<HashSet<String>>,
    released: Notify,
}

/// Holds a delivery until dropped, and then wakes whoever waits for it.
struct Claim<'a> {
    in_flight: Option<InFlight<'a>>,
    released: &'a Notify,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.in_flight.take();
        self.released.notify_waiters();
    }
}

impl Deliveries {
    /// Claims a delivery, waiting while another copy of it is handled.
    async fn claim(&self, key: &str) -> Claim<'_> {
        loop {
            let mut released = std::pin::pin!(self.released.notified());
            released.as_mut().enable();
            if let Some(in_flight) = InFlight::claim(&self.handling, key) {
                return Claim {
                    in_flight: Some(in_flight),
                    released: &self.released,
                };
            }
            released.await;
        }
    }
}

impl Reviews {
    /// Runs `work` unless this delivery's work was done before, and records
    /// the delivery once it is. Keyed apart from the dispatcher's own record
    /// of the same delivery, which handles it too. Without an identifier there
    /// is nothing to deduplicate on.
    pub(super) async fn once<F>(&self, delivery_id: Option<&str>, work: F) -> Accepted
    where
        F: Future<Output = Accepted>,
    {
        let Some(key) = delivery_id.map(|d| format!("review:{d}")) else {
            return work.await;
        };
        let _claim = self.deliveries.claim(&key).await;
        match self.registry.delivery_seen(&key).await {
            Ok(false) => {}
            Ok(true) => {
                tracing::info!(delivery_id, "duplicate delivery ignored by reviews");
                return Accepted::Done;
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot read the handled deliveries");
                return Accepted::Retry;
            }
        }
        match work.await {
            Accepted::Done => self.mark_done(&key).await,
            unfinished => unfinished,
        }
    }

    /// Records a finished delivery. Retried here, because handing the event
    /// over again would repeat its work.
    async fn mark_done(&self, key: &str) -> Accepted {
        let mut delay = MARK_RETRY;
        while let Err(e) = self.registry.mark_delivery_seen(Some(key)).await {
            if self.stopping() {
                tracing::error!(error = %e, "cannot record the delivery before the shutdown; its work may be looked at again");
                return Accepted::Deferred;
            }
            tracing::error!(error = %e, retry_in_ms = delay.as_millis() as u64, "cannot record the delivery; retrying");
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(MAX_RETRY_DELAY);
        }
        Accepted::Done
    }
}
