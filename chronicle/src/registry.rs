//! Company registry for the chronicle database.
//!
//! `nexus register` publishes `TickerRegistration`s to `company.tickers`, and
//! `nexus unregister` publishes the same message with `unregister` set. The
//! topic is replayed in order ([`replay`]): the last message for a listing
//! decides whether it is registered. The binaries that read `companies` (pdmr,
//! nordic-reports, nordic-calendar) call [`sync_from_topic`] first, so a
//! registered listing gets a row, and an unregistered one loses it, without
//! anyone editing the table by hand. `nexus register` looks up the source
//! mappings (`name`, `mfn_slug`, `fi_issuer`) of Nordic listings and sends them
//! along; the sync sets them, and never clears one a registration leaves empty.
//! The replay itself lives in [`model::registry`], shared with the CLI; each
//! sync logs the sender headers ([`Origin`]) of the messages behind the rows it
//! inserts or deletes.

use anyhow::Context;
use sqlx::PgPool;
use tracing::{info, warn};

pub use model::registry::{
    read_registrations, replay, Listing, Mappings, Origin, Received, Registrations, TICKERS_TOPIC,
};

/// Inserts listings that are not in `companies` yet, then sets the mappings
/// each one gives. A mapping a listing leaves empty is never cleared, so
/// existing rows keep what they have. A mapping the table rejects (a slug or
/// issuer another row already has, or a malformed slug) is logged and that
/// listing's mappings skipped, so one bad registration cannot block the sync.
/// Returns the number of new rows.
pub async fn upsert_listings(pool: &PgPool, listings: &[Listing]) -> sqlx::Result<u64> {
    Ok(insert_and_map(pool, listings).await?.len() as u64)
}

/// [`upsert_listings`], returning the `(ticker, exchange_mic)` of the new rows.
async fn insert_and_map(
    pool: &PgPool,
    listings: &[Listing],
) -> sqlx::Result<Vec<(String, String)>> {
    let mut inserted = Vec::new();
    for l in listings {
        let new = sqlx::query(
            "INSERT INTO companies (ticker, exchange_mic, currency) VALUES ($1, $2, $3) \
             ON CONFLICT (ticker, exchange_mic) DO NOTHING",
        )
        .bind(&l.ticker)
        .bind(&l.exchange_mic)
        .bind(&l.currency)
        .execute(pool)
        .await?
        .rows_affected();
        if new > 0 {
            inserted.push((l.ticker.clone(), l.exchange_mic.clone()));
        }

        if l.mappings.is_empty() {
            continue;
        }
        let set = sqlx::query(
            "UPDATE companies SET name = COALESCE($3, name), \
                                  mfn_slug = COALESCE($4, mfn_slug), \
                                  fi_issuer = COALESCE($5, fi_issuer), \
                                  isin = COALESCE($6, isin) \
             WHERE ticker = $1 AND exchange_mic = $2",
        )
        .bind(&l.ticker)
        .bind(&l.exchange_mic)
        .bind(&l.mappings.name)
        .bind(&l.mappings.mfn_slug)
        .bind(&l.mappings.fi_issuer)
        .bind(&l.mappings.isin)
        .execute(pool)
        .await;
        match set {
            Ok(_) => {}
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() || e.is_check_violation() => {
                warn!(
                    ticker = %l.ticker,
                    exchange_mic = %l.exchange_mic,
                    mfn_slug = ?l.mappings.mfn_slug,
                    fi_issuer = ?l.mappings.fi_issuer,
                    isin = ?l.mappings.isin,
                    error = %e,
                    "registration's mappings rejected, keeping the row's current ones"
                );
            }
            Err(e) => return Err(e),
        }
    }
    Ok(inserted)
}

/// Deletes withdrawn listings from `companies`, with the per-company state
/// that references them (`mfn_ingest_state`, `saxo_daily_bars_state`), in one
/// transaction. Hand-set mappings go with the row. Returns the number of
/// companies deleted.
pub async fn delete_listings(pool: &PgPool, withdrawn: &[(String, String)]) -> sqlx::Result<u64> {
    Ok(delete_and_list(pool, withdrawn).await?.len() as u64)
}

/// [`delete_listings`], returning the `(ticker, exchange_mic)` of the deleted rows.
async fn delete_and_list(
    pool: &PgPool,
    withdrawn: &[(String, String)],
) -> sqlx::Result<Vec<(String, String)>> {
    let mut tx = pool.begin().await?;
    let mut deleted = Vec::new();
    for (ticker, exchange_mic) in withdrawn {
        for state in [
            "DELETE FROM mfn_ingest_state WHERE ticker = $1 AND exchange_mic = $2",
            "DELETE FROM saxo_daily_bars_state WHERE ticker = $1 AND exchange_mic = $2",
        ] {
            sqlx::query(state)
                .bind(ticker)
                .bind(exchange_mic)
                .execute(&mut *tx)
                .await?;
        }
        let gone = sqlx::query("DELETE FROM companies WHERE ticker = $1 AND exchange_mic = $2")
            .bind(ticker)
            .bind(exchange_mic)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if gone > 0 {
            deleted.push((ticker.clone(), exchange_mic.clone()));
        }
    }
    tx.commit().await?;
    Ok(deleted)
}

/// Brings `companies` in line with `topic`: inserts registered listings and
/// deletes unregistered ones. Returns the number of new rows.
pub async fn sync_from_topic(pool: &PgPool, brokers: &str, topic: &str) -> anyhow::Result<u64> {
    let (brokers, topic_owned) = (brokers.to_string(), topic.to_string());
    let registrations =
        tokio::task::spawn_blocking(move || read_registrations(&brokers, &topic_owned))
            .await
            .context("registry reader panicked")??;
    apply(pool, topic, &registrations).await
}

/// Applies a replay to `companies`. Logs, with the sender of the message that
/// decided it, every listing whose row this changes: inserted (registered) or
/// deleted (unregistered). Listings already in that state are not logged, so a
/// replay of the whole topic does not log its history again. Returns the
/// number of new rows.
pub async fn apply(
    pool: &PgPool,
    topic: &str,
    registrations: &Registrations,
) -> anyhow::Result<u64> {
    let inserted_keys = insert_and_map(pool, &registrations.active).await?;
    for (ticker, exchange_mic) in &inserted_keys {
        let origin = registrations.origin(ticker, exchange_mic);
        info!(
            %ticker,
            %exchange_mic,
            sender = origin.sender(),
            cli_version = origin.cli_version(),
            command = origin.command(),
            "listing registered"
        );
    }
    let deleted_keys = delete_and_list(pool, &registrations.withdrawn).await?;
    for (ticker, exchange_mic) in &deleted_keys {
        let origin = registrations.origin(ticker, exchange_mic);
        info!(
            %ticker,
            %exchange_mic,
            sender = origin.sender(),
            cli_version = origin.cli_version(),
            command = origin.command(),
            "listing unregistered"
        );
    }
    let (inserted, deleted) = (inserted_keys.len() as u64, deleted_keys.len() as u64);
    info!(
        topic,
        registered = registrations.active.len(),
        unregistered = registrations.withdrawn.len(),
        inserted,
        deleted,
        "companies synced from registrations"
    );
    Ok(inserted)
}

/// [`sync_from_topic`] for binaries that should carry on with the rows they
/// already have when Kafka is unavailable: failures are logged, not returned.
pub async fn sync_or_warn(pool: &PgPool, brokers: Option<&str>, topic: &str) {
    let Some(brokers) = brokers else {
        info!("KAFKA_BROKERS not set, using the companies table as it is");
        return;
    };
    if let Err(e) = sync_from_topic(pool, brokers, topic).await {
        warn!(error = %e, "could not sync companies from registrations, using the table as it is");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::generated::TickerRegistration;

    fn reg(ticker: &str, mic: &str, currency: &str) -> TickerRegistration {
        TickerRegistration {
            ticker: ticker.into(),
            exchange_mic: mic.into(),
            currency: currency.into(),
            unregister: false,
            ..Default::default()
        }
    }

    fn reg_mapped(ticker: &str, mic: &str, name: &str, slug: &str) -> TickerRegistration {
        TickerRegistration {
            name: name.into(),
            mfn_slug: slug.into(),
            ..reg(ticker, mic, "")
        }
    }

    fn unreg(ticker: &str, mic: &str) -> TickerRegistration {
        TickerRegistration {
            ticker: ticker.into(),
            exchange_mic: mic.into(),
            currency: String::new(),
            unregister: true,
            ..Default::default()
        }
    }

    fn key(ticker: &str, mic: &str) -> (String, String) {
        (ticker.into(), mic.into())
    }

    #[test]
    fn last_message_for_a_listing_wins() {
        let r = replay([
            reg("GOMX", "FNSE", "SEK"),
            reg("trmd", "", ""),
            unreg("TRMD", "XNAS"),
        ]);
        assert_eq!(r.tickers(), vec!["GOMX"]);
        assert_eq!(r.withdrawn, vec![key("TRMD", "XNAS")]);

        let back = replay([
            reg("TRMD", "XNAS", "USD"),
            unreg("trmd", ""),
            reg("TRMD", "", ""),
        ]);
        assert_eq!(back.tickers(), vec!["TRMD"]);
        assert!(back.withdrawn.is_empty());
    }

    #[test]
    fn unregistration_only_touches_its_own_mic() {
        let r = replay([
            reg("NOVO-B", "XCSE", "DKK"),
            reg("NOVO-B", "FNDK", "DKK"),
            unreg("NOVO-B", "FNDK"),
        ]);
        assert_eq!(r.active.len(), 1);
        assert_eq!(r.active[0].exchange_mic, "XCSE");
        assert_eq!(r.withdrawn, vec![key("NOVO-B", "FNDK")]);
    }

    #[test]
    fn repeated_registrations_keep_the_first_and_skip_blank_tickers() {
        let r = replay([
            reg("GOMX", "FNSE", "SEK"),
            reg("GOMX", "FNSE", "EUR"),
            unreg(" ", "FNSE"),
        ]);
        assert_eq!(r.active.len(), 1);
        assert_eq!(r.active[0].currency, "SEK");
        assert!(r.withdrawn.is_empty());
    }

    #[test]
    fn later_registrations_add_mappings_without_clearing_them() {
        let r = replay([
            reg("TRMD-A", "XCSE", "DKK"),
            reg_mapped("TRMD-A", "XCSE", "Torm", "torm"),
            reg("TRMD-A", "XCSE", "DKK"),
            TickerRegistration {
                fi_issuer: " ".into(),
                ..reg_mapped("TRMD-A", "XCSE", "", "torm-plc")
            },
        ]);
        assert_eq!(r.active.len(), 1);
        assert_eq!(
            r.active[0].mappings,
            Mappings {
                name: Some("Torm".into()),
                mfn_slug: Some("torm-plc".into()),
                fi_issuer: None,
                isin: None,
            }
        );
    }

    /// NEX-337: registering a listing again with `--isin` sets its ISIN, and a
    /// later one replaces it; a registration without one keeps it.
    #[sqlx::test(migrations = "./migrations")]
    async fn a_later_isin_sets_and_replaces_the_listings(pool: PgPool) -> sqlx::Result<()> {
        let with_isin = |isin: &str| TickerRegistration {
            isin: isin.into(),
            ..reg("ABC-B", "XSTO", "SEK")
        };
        let isin = |pool: PgPool| async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT isin FROM companies WHERE ticker = 'ABC-B' AND exchange_mic = 'XSTO'",
            )
            .fetch_one(&pool)
            .await
        };
        upsert_listings(&pool, &replay([with_isin("")]).active).await?;
        assert_eq!(isin(pool.clone()).await?, None);
        upsert_listings(&pool, &replay([with_isin("SE0000115420")]).active).await?;
        assert_eq!(isin(pool.clone()).await?.as_deref(), Some("SE0000115420"));
        let log = [
            with_isin(""),
            with_isin("SE0000115420"),
            with_isin("SE0000115446"),
            with_isin(""),
        ];
        upsert_listings(&pool, &replay(log).active).await?;
        assert_eq!(isin(pool.clone()).await?.as_deref(), Some("SE0000115446"));
        Ok(())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn upsert_sets_given_mappings_and_keeps_the_rest(pool: PgPool) -> sqlx::Result<()> {
        let plain = replay([reg("GOMX", "FNSE", "SEK")]).active;
        upsert_listings(&pool, &plain).await?;
        sqlx::query("UPDATE companies SET fi_issuer = 'Hand Set AB' WHERE ticker = 'GOMX'")
            .execute(&pool)
            .await?;

        let mapped = replay([TickerRegistration {
            isin: "SE0008348304".into(),
            ..reg_mapped("GOMX", "FNSE", "GomSpace Group", "gomspace-group")
        }])
        .active;
        assert_eq!(upsert_listings(&pool, &mapped).await?, 0);
        assert_eq!(upsert_listings(&pool, &plain).await?, 0);

        let row: (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT name, mfn_slug, fi_issuer, isin FROM companies WHERE ticker = 'GOMX'",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            row,
            (
                Some("GomSpace Group".into()),
                Some("gomspace-group".into()),
                Some("Hand Set AB".into()),
                Some("SE0008348304".into())
            )
        );
        Ok(())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn rejected_mappings_skip_only_that_listing(pool: PgPool) -> sqlx::Result<()> {
        let listings = replay([
            reg_mapped("AAA", "XSTO", "First", "shared-slug"),
            reg_mapped("BBB", "XSTO", "Second", "shared-slug"),
            reg_mapped("CCC", "XSTO", "Third", "Not A Slug"),
            reg_mapped("DDD", "XSTO", "Fourth", "fourth"),
        ])
        .active;
        assert_eq!(upsert_listings(&pool, &listings).await?, 4);

        let rows: Vec<(String, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT ticker, name, mfn_slug FROM companies ORDER BY ticker")
                .fetch_all(&pool)
                .await?;
        assert_eq!(
            rows,
            vec![
                (
                    "AAA".into(),
                    Some("First".into()),
                    Some("shared-slug".into())
                ),
                ("BBB".into(), None, None),
                ("CCC".into(), None, None),
                ("DDD".into(), Some("Fourth".into()), Some("fourth".into())),
            ]
        );
        Ok(())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn delete_removes_the_company_and_its_state(pool: PgPool) -> sqlx::Result<()> {
        let listings: Vec<Listing> = [reg("TRMD", "XNAS", "USD"), reg("GOMX", "FNSE", "SEK")]
            .iter()
            .filter_map(Listing::from_registration)
            .collect();
        upsert_listings(&pool, &listings).await?;
        sqlx::query("INSERT INTO mfn_ingest_state (ticker, exchange_mic) VALUES ('TRMD', 'XNAS')")
            .execute(&pool)
            .await?;

        assert_eq!(delete_listings(&pool, &[key("TRMD", "XNAS")]).await?, 1);
        assert_eq!(delete_listings(&pool, &[key("TRMD", "XNAS")]).await?, 0);

        let left: Vec<String> = sqlx::query_scalar("SELECT ticker FROM companies ORDER BY ticker")
            .fetch_all(&pool)
            .await?;
        assert_eq!(left, vec!["GOMX"]);
        let state: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mfn_ingest_state")
            .fetch_one(&pool)
            .await?;
        assert_eq!(state, 0);
        Ok(())
    }

    /// Captures what a future logs, as plain text.
    #[derive(Clone, Default)]
    struct Logs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log buffer").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Logs {
        async fn of<F: std::future::Future>(&self, f: F) -> F::Output {
            use tracing::instrument::WithSubscriber as _;
            let writer = self.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            f.with_subscriber(subscriber).await
        }

        fn take(&self) -> String {
            String::from_utf8(std::mem::take(&mut *self.0.lock().expect("log buffer")))
                .expect("utf-8 logs")
        }
    }

    fn sent_by(sender: &str, r: TickerRegistration) -> Received {
        Received {
            registration: r,
            origin: Origin {
                sender: Some(sender.into()),
                cli_version: Some("0.0.0+test".into()),
                command: Some("register ABC-B.ST".into()),
            },
        }
    }

    async fn tickers(pool: &PgPool) -> Vec<String> {
        sqlx::query_scalar("SELECT ticker || ':' || exchange_mic FROM companies ORDER BY 1")
            .fetch_all(pool)
            .await
            .expect("companies")
    }

    /// NEX-342: a sync logs the sender of each message that inserts or deletes
    /// a row, and nothing for listings already in that state; a message
    /// without headers is applied and logged as `sender=unknown`. Register,
    /// unregister, register again: the listing is back.
    #[sqlx::test(migrations = "./migrations")]
    async fn a_sync_logs_the_sender_of_every_change_it_applies(pool: PgPool) -> anyhow::Result<()> {
        let logs = Logs::default();
        let mut log: Vec<Received> = vec![
            sent_by("first@mini", reg("ABC-B", "FNSE", "")),
            reg("OLD", "XSTO", "").into(),
        ];
        logs.of(apply(&pool, TICKERS_TOPIC, &replay(log.clone())))
            .await?;
        let out = logs.take();
        assert!(
            out.contains("listing registered")
                && out.contains("ticker=ABC-B exchange_mic=FNSE sender=\"first@mini\""),
            "{out}"
        );
        assert!(
            out.contains("ticker=OLD exchange_mic=XSTO sender=\"unknown\""),
            "{out}"
        );
        assert_eq!(tickers(&pool).await, vec!["ABC-B:FNSE", "OLD:XSTO"]);

        logs.of(apply(&pool, TICKERS_TOPIC, &replay(log.clone())))
            .await?;
        let out = logs.take();
        assert!(!out.contains("listing registered"), "{out}");
        assert!(!out.contains("listing unregistered"), "{out}");

        log.push(sent_by(
            "second@mini",
            TickerRegistration {
                unregister: true,
                ..reg("ABC-B", "FNSE", "")
            },
        ));
        logs.of(apply(&pool, TICKERS_TOPIC, &replay(log.clone())))
            .await?;
        let out = logs.take();
        assert!(
            out.contains("listing unregistered")
                && out.contains("ticker=ABC-B exchange_mic=FNSE sender=\"second@mini\""),
            "{out}"
        );
        assert_eq!(tickers(&pool).await, vec!["OLD:XSTO"]);

        log.push(sent_by("third@mini", reg("ABC-B", "FNSE", "")));
        logs.of(apply(&pool, TICKERS_TOPIC, &replay(log))).await?;
        let out = logs.take();
        assert!(out.contains("sender=\"third@mini\""), "{out}");
        assert_eq!(tickers(&pool).await, vec!["ABC-B:FNSE", "OLD:XSTO"]);
        Ok(())
    }

    #[test]
    fn registration_is_normalised_like_signal_does() {
        assert_eq!(
            Listing::from_registration(&reg("gomx", "FNSE", "")),
            Some(Listing {
                ticker: "GOMX".into(),
                exchange_mic: "FNSE".into(),
                currency: "SEK".into(),
                mappings: Mappings::default(),
            })
        );
        let us = Listing::from_registration(&reg("AAPL", "", "")).unwrap();
        assert_eq!(
            (us.exchange_mic.as_str(), us.currency.as_str()),
            ("XNAS", "USD")
        );
        assert_eq!(Listing::from_registration(&reg(" ", "FNSE", "SEK")), None);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn upsert_inserts_once_and_keeps_mappings(pool: PgPool) -> sqlx::Result<()> {
        let gomx = Listing::from_registration(&reg("GOMX", "FNSE", "SEK")).unwrap();
        assert_eq!(
            upsert_listings(&pool, std::slice::from_ref(&gomx)).await?,
            1
        );

        sqlx::query("UPDATE companies SET fi_issuer = 'GomSpace Group AB' WHERE ticker = 'GOMX'")
            .execute(&pool)
            .await?;
        assert_eq!(upsert_listings(&pool, &[gomx.clone(), gomx]).await?, 0);

        let (sector, fi): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT sector, fi_issuer FROM companies WHERE ticker = 'GOMX'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(sector, None);
        assert_eq!(fi.as_deref(), Some("GomSpace Group AB"));
        Ok(())
    }
}
