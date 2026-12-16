//! The report trigger of the order-limit runs (NEX-350): every quarterly or
//! annual report of an enabled company queues one run, in its own consumer
//! group on `special.events` (`analyst-order-limits`, from the latest offset
//! on a first start).
//!
//! The once-only key is the report's fiscal period, else the publish day in
//! the exchange's time zone, so the language versions of one report queue one
//! run. Corrections queue nothing. The text of the report is not read here.

use std::future::Future;

use chrono::{DateTime, TimeZone, Utc};
use model::generated::SpecialEvent;
use prost::Message;
use rdkafka::error::KafkaError;
use tracing::{debug, info, warn};

use super::limits::{OrderError, OrderLimits};
use super::runs::{Queued, RunTrigger};
use crate::metrics;
use crate::profile::consumer::{consume, PayloadHandler};

/// The Kafka consumer group of the order-limit report trigger.
pub const ORDER_LIMITS_GROUP: &str = "analyst-order-limits";

/// A report that queues an order-limit run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportTrigger {
    /// The ticker.
    pub ticker: String,
    /// The exchange.
    pub exchange_mic: String,
    /// The once-only key: `period:<fiscal period>` or `day:<YYYY-MM-DD>`.
    pub key: String,
}

/// Reads a `special.events` message: a quarterly or annual report from MFN
/// that is not a correction, or why it is ignored.
pub fn report_trigger(event: &SpecialEvent) -> Result<ReportTrigger, &'static str> {
    if !matches!(
        event.event_type.as_str(),
        "quarterly_report" | "annual_report"
    ) {
        return Err("event_type");
    }
    if event.source != "mfn" {
        return Err("source");
    }
    if event.is_correction {
        return Err("correction");
    }
    let ticker = event.ticker.trim();
    let exchange_mic = event.exchange_mic.trim();
    if ticker.is_empty() || exchange_mic.is_empty() {
        return Err("invalid");
    }
    let period = event.fiscal_period.trim();
    let key = if period.is_empty() {
        let Some(published_at) = Utc
            .timestamp_opt(event.occurred_at_unix_secs, 0)
            .single()
            .filter(|_| event.occurred_at_unix_secs > 0)
        else {
            return Err("invalid");
        };
        format!("day:{}", publish_day(exchange_mic, published_at))
    } else {
        format!("period:{period}")
    };
    Ok(ReportTrigger {
        ticker: ticker.to_owned(),
        exchange_mic: exchange_mic.to_owned(),
        key,
    })
}

fn publish_day(exchange_mic: &str, at: DateTime<Utc>) -> chrono::NaiveDate {
    model::exchange::local_date(exchange_mic, at).unwrap_or_else(|| at.date_naive())
}

/// What became of one report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerOutcome {
    /// A run was queued.
    Queued(i64),
    /// The company already has a queued or running run.
    AlreadyActive,
    /// Another language version of the report already queued its run.
    AlreadyFired,
    /// The company's run started before this report: the report is queued
    /// as its own run when that one ends.
    FollowUp,
    /// The company is not enabled for order trading.
    NotEnabled,
}

impl TriggerOutcome {
    /// The `result` label.
    pub fn label(self) -> &'static str {
        match self {
            TriggerOutcome::Queued(_) => "queued",
            TriggerOutcome::AlreadyActive => "already_active",
            TriggerOutcome::AlreadyFired => "already_fired",
            TriggerOutcome::FollowUp => "follow_up",
            TriggerOutcome::NotEnabled => "not_enabled",
        }
    }
}

/// Queues the run of one report.
pub async fn on_report(
    limits: &OrderLimits,
    trigger: &ReportTrigger,
) -> Result<TriggerOutcome, sqlx::Error> {
    if !limits
        .is_enabled(&trigger.ticker, &trigger.exchange_mic)
        .await?
    {
        return Ok(TriggerOutcome::NotEnabled);
    }
    match limits
        .request_run(
            &trigger.ticker,
            &trigger.exchange_mic,
            RunTrigger::Report,
            Some(&trigger.key),
        )
        .await
    {
        Ok(Some(Queued::Queued(id))) => Ok(TriggerOutcome::Queued(id)),
        Ok(Some(Queued::AlreadyActive)) => Ok(TriggerOutcome::AlreadyActive),
        Ok(Some(Queued::AlreadyFired)) => Ok(TriggerOutcome::AlreadyFired),
        Ok(Some(Queued::FollowUp(_))) => Ok(TriggerOutcome::FollowUp),
        Ok(None) | Err(OrderError::NotEnabled(..)) => Ok(TriggerOutcome::NotEnabled),
        Err(OrderError::Database(error)) => Err(error),
        Err(other) => {
            warn!(error = %other, ticker = %trigger.ticker, "cannot queue an order-limit run for a report");
            Ok(TriggerOutcome::NotEnabled)
        }
    }
}

struct ReportHandler {
    limits: OrderLimits,
}

#[async_trait::async_trait]
impl PayloadHandler for ReportHandler {
    async fn handle(&self, payload: &[u8]) -> Result<(), sqlx::Error> {
        let event = match SpecialEvent::decode(payload) {
            Ok(event) => event,
            Err(error) => {
                debug!(%error, "undecodable special event");
                metrics::order_limit_report_trigger("ignored");
                return Ok(());
            }
        };
        let trigger = match report_trigger(&event) {
            Ok(trigger) => trigger,
            Err(_) => {
                metrics::order_limit_report_trigger("ignored");
                return Ok(());
            }
        };
        let outcome = on_report(&self.limits, &trigger).await?;
        metrics::order_limit_report_trigger(outcome.label());
        if let TriggerOutcome::Queued(run_id) = outcome {
            info!(run_id, ticker = %trigger.ticker, exchange_mic = %trigger.exchange_mic, key = %trigger.key, "report: order-limit run queued");
        }
        Ok(())
    }
}

/// Consumes `special.events` in [`ORDER_LIMITS_GROUP`] until `shutdown`.
pub async fn run_report_consumer(
    brokers: &str,
    topic: &str,
    limits: OrderLimits,
    shutdown: impl Future<Output = ()>,
) -> Result<(), KafkaError> {
    let handler = ReportHandler { limits };
    consume(brokers, topic, ORDER_LIMITS_GROUP, &handler, shutdown).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(event_type: &str, period: &str, correction: bool, at: i64) -> SpecialEvent {
        SpecialEvent {
            event_type: event_type.into(),
            source: "mfn".into(),
            source_id: "n1".into(),
            ticker: "AAA".into(),
            exchange_mic: "XSTO".into(),
            fiscal_period: period.into(),
            is_correction: correction,
            occurred_at_unix_secs: at,
            ..SpecialEvent::default()
        }
    }

    #[test]
    fn reports_key_on_their_period_else_their_local_day() {
        let at = Utc
            .with_ymd_and_hms(2026, 10, 22, 22, 30, 0)
            .single()
            .expect("instant")
            .timestamp();
        assert_eq!(
            report_trigger(&event("quarterly_report", "2026-Q3", false, at)).map(|t| t.key),
            Ok("period:2026-Q3".to_owned())
        );
        assert_eq!(
            report_trigger(&event("annual_report", "", false, at)).map(|t| t.key),
            Ok("day:2026-10-23".to_owned()),
            "22:30 UTC is the next day in Stockholm"
        );
    }

    #[test]
    fn corrections_and_other_events_queue_nothing() {
        assert_eq!(
            report_trigger(&event("quarterly_report", "2026-Q3", true, 1)),
            Err("correction")
        );
        assert_eq!(
            report_trigger(&event("company_announcement", "", false, 1)),
            Err("event_type")
        );
        assert_eq!(
            report_trigger(&event("annual_report", "", false, 0)),
            Err("invalid")
        );
    }
}
