//! Source mappings (`name`, `mfn_slug`, `isin`) of registered companies.
//!
//! Every `TickerRegistration` on `company.tickers` may carry the mappings
//! `nexus register` looked up. signal keeps them on its `companies` row, with
//! the rules of [`model::registry`]: a mapping a registration leaves empty
//! never clears a stored one, and one the table rejects is logged and skipped.
//! The analyst reads them from there to prepare and test a company.
//!
//! [`backfill`] applies the merged mappings of the whole topic once at
//! startup, for rows registered before signal stored them.

use std::time::{Duration, Instant};

use model::generated::TickerRegistration;
use model::registry::{self, ActiveListing, MappingOutcome, Mappings};
use prost::Message as _;
use rdkafka::consumer::{BaseConsumer, Consumer};
use rdkafka::{ClientConfig, Message as _, Offset, TopicPartitionList};
use sqlx::PgPool;
use tracing::{info, warn};

/// Stores `mappings` on the row of `(ticker, exchange_mic)` and counts the
/// outcome in `signal_company_mappings_total`. Nothing is counted when the
/// registration gives no mapping.
pub async fn store(
    pool: &PgPool,
    ticker: &str,
    exchange_mic: &str,
    mappings: &Mappings,
) -> sqlx::Result<MappingOutcome> {
    if mappings.is_empty() {
        return Ok(MappingOutcome::Unchanged);
    }
    let outcome = registry::store_mappings(pool, ticker, exchange_mic, mappings).await?;
    metrics::counter!("signal_company_mappings_total", "outcome" => outcome.as_str()).increment(1);
    Ok(outcome)
}

/// What one [`backfill`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BackfillSummary {
    /// Active listings on the topic.
    pub listings: usize,
    /// Rows whose mappings changed.
    pub updated: usize,
    /// Listings whose mappings the table rejected.
    pub rejected: usize,
}

/// Applies the merged mappings of every active listing to the existing
/// `companies` rows. Listings without a row are left alone: the consumer
/// creates rows. Idempotent: a second run changes nothing.
pub async fn backfill(pool: &PgPool, listings: &[ActiveListing]) -> sqlx::Result<BackfillSummary> {
    let mut summary = BackfillSummary {
        listings: listings.len(),
        ..Default::default()
    };
    for l in listings {
        match store(pool, &l.ticker, &l.exchange_mic, &l.mappings).await? {
            MappingOutcome::Updated => summary.updated += 1,
            MappingOutcome::Rejected => summary.rejected += 1,
            MappingOutcome::Unchanged => {}
        }
    }
    Ok(summary)
}

/// Reading the registrations topic failed.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// Kafka refused or failed a call.
    #[error("kafka: {0}")]
    Kafka(#[from] rdkafka::error::KafkaError),
    /// The topic was not read to its end in time.
    #[error("timed out reading {topic} at offset {next} of {high}")]
    Timeout {
        /// The topic.
        topic: String,
        /// The next offset to read.
        next: i64,
        /// The high watermark.
        high: i64,
    },
}

/// Reads every message on partition 0 of `topic` from the start and
/// [`registry::replay`]s them. Blocking (run it with `spawn_blocking`); uses
/// manual assignment and never commits, so there is no consumer-group state.
pub fn read_registrations(brokers: &str, topic: &str) -> Result<Vec<ActiveListing>, ReadError> {
    let consumer: BaseConsumer = ClientConfig::new()
        .set("bootstrap.servers", brokers)
        .set(
            "group.id",
            format!("signal-registry-{}", std::process::id()),
        )
        .set("enable.auto.commit", "false")
        .create()?;

    let (low, high) = consumer.fetch_watermarks(topic, 0, Duration::from_secs(10))?;
    if high <= low {
        return Ok(Vec::new());
    }

    let mut tpl = TopicPartitionList::new();
    tpl.add_partition_offset(topic, 0, Offset::Beginning)?;
    consumer.assign(&tpl)?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut messages = Vec::new();
    let mut next = low;
    while next < high {
        if Instant::now() > deadline {
            return Err(ReadError::Timeout {
                topic: topic.to_string(),
                next,
                high,
            });
        }
        match consumer.poll(Duration::from_millis(500)) {
            Some(Ok(msg)) => {
                next = msg.offset() + 1;
                let Some(payload) = msg.payload() else {
                    continue;
                };
                match TickerRegistration::decode(payload) {
                    Ok(r) => messages.push(r),
                    Err(e) => warn!(
                        offset = msg.offset(),
                        "malformed TickerRegistration, skipping: {e}"
                    ),
                }
            }
            Some(Err(e)) => warn!("kafka poll error: {e}"),
            None => {}
        }
    }
    Ok(registry::replay(messages))
}

/// Reads `topic` and [`backfill`]s the mappings, logging one summary. Kafka
/// or the database failing is a warning: signal starts anyway, and the live
/// consumer still stores the mappings of every new registration.
pub async fn backfill_from_topic(pool: &PgPool, brokers: &str, topic: &str) {
    let (brokers, owned_topic) = (brokers.to_string(), topic.to_string());
    let listings = match tokio::task::spawn_blocking(move || {
        read_registrations(&brokers, &owned_topic)
    })
    .await
    {
        Ok(Ok(listings)) => listings,
        Ok(Err(e)) => {
            warn!(topic, error = %e, "cannot read registrations, company mappings not backfilled");
            return;
        }
        Err(e) => {
            warn!(topic, error = %e, "registration reader failed, company mappings not backfilled");
            return;
        }
    };
    match backfill(pool, &listings).await {
        Ok(s) => info!(
            topic,
            listings = s.listings,
            updated = s.updated,
            rejected = s.rejected,
            "company mappings backfilled from registrations"
        ),
        Err(e) => warn!(topic, error = %e, "company mappings backfill failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::upsert_company;

    fn reg(ticker: &str, name: &str, slug: &str, isin: &str) -> TickerRegistration {
        TickerRegistration {
            ticker: ticker.into(),
            exchange_mic: "XSTO".into(),
            currency: "SEK".into(),
            name: name.into(),
            mfn_slug: slug.into(),
            isin: isin.into(),
            ..Default::default()
        }
    }

    async fn mappings(
        pool: &PgPool,
        ticker: &str,
    ) -> (Option<String>, Option<String>, Option<String>) {
        sqlx::query_as("SELECT name, mfn_slug, isin FROM companies WHERE ticker = $1 AND exchange_mic = 'XSTO'")
            .bind(ticker)
            .fetch_one(pool)
            .await
            .expect("row")
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_backfill_fills_old_rows_and_is_idempotent(pool: PgPool) -> sqlx::Result<()> {
        upsert_company(&pool, "ABC", "XSTO", "SEK", None).await?;
        upsert_company(&pool, "DEF", "XSTO", "SEK", None).await?;
        sqlx::query("UPDATE companies SET name = 'Hand Set' WHERE ticker = 'DEF'")
            .execute(&pool)
            .await?;
        let listings = registry::replay([
            reg("abc", "ABC Group", "abc-group", ""),
            reg("abc", "", "", "SE0000000001"),
            reg("def", "", "def-ab", ""),
            reg("ghi", "GHI", "ghi", ""),
        ]);

        let first = backfill(&pool, &listings).await?;
        assert_eq!(
            first,
            BackfillSummary {
                listings: 3,
                updated: 2,
                rejected: 0
            }
        );
        assert_eq!(
            mappings(&pool, "ABC").await,
            (
                Some("ABC Group".into()),
                Some("abc-group".into()),
                Some("SE0000000001".into())
            )
        );
        assert_eq!(
            mappings(&pool, "DEF").await,
            (Some("Hand Set".into()), Some("def-ab".into()), None)
        );

        let second = backfill(&pool, &listings).await?;
        assert_eq!(
            second,
            BackfillSummary {
                listings: 3,
                updated: 0,
                rejected: 0
            }
        );
        Ok(())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_backfill_counts_a_rejected_listing_and_goes_on(pool: PgPool) -> sqlx::Result<()> {
        upsert_company(&pool, "ABC", "XSTO", "SEK", None).await?;
        upsert_company(&pool, "DEF", "XSTO", "SEK", None).await?;
        let listings = registry::replay([
            reg("abc", "", "shared", ""),
            reg("def", "", "shared", ""),
            reg("def", "", "", "SE0000000001"),
        ]);
        let summary = backfill(&pool, &listings).await?;
        assert_eq!(summary.updated, 1);
        assert_eq!(summary.rejected, 1);
        assert_eq!(mappings(&pool, "DEF").await, (None, None, None));
        Ok(())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_inderes_widget_id_is_stored_and_never_cleared(pool: PgPool) -> sqlx::Result<()> {
        upsert_company(&pool, "ABC", "XSTO", "SEK", None).await?;
        let widget = |id: &str| TickerRegistration {
            inderes_widget_id: id.into(),
            ..reg("abc", "", "", "")
        };
        let stored = |pool: PgPool| async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT inderes_widget_id FROM companies WHERE ticker = 'ABC'",
            )
            .fetch_one(&pool)
            .await
        };
        let given = Mappings::from_registration(&widget("abc-0a1b2c3d"));
        assert_eq!(
            store(&pool, "ABC", "XSTO", &given).await?,
            MappingOutcome::Updated
        );
        assert_eq!(stored(pool.clone()).await?.as_deref(), Some("abc-0a1b2c3d"));
        let blank = Mappings::from_registration(&reg("abc", "ABC", "", ""));
        store(&pool, "ABC", "XSTO", &blank).await?;
        assert_eq!(stored(pool.clone()).await?.as_deref(), Some("abc-0a1b2c3d"));
        let malformed = Mappings::from_registration(&widget("a b"));
        assert_eq!(
            store(&pool, "ABC", "XSTO", &malformed).await?,
            MappingOutcome::Rejected
        );
        Ok(())
    }
}
