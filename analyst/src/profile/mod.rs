//! Company profiles: versioned, point-in-time facts about each registered
//! company, uploaded by profile Jobs and read by the kernel preparation, the
//! test runs and the MCP tools.
//!
//! Facts are append-only (`profile_facts`): a newer version of a
//! `section/key` supersedes the old one, which is kept. Every fact carries its
//! source and its `as_of`, so [`Profiles::profile`] can answer "what was known
//! at `t`" without leaking later facts into a test run that emulates an old
//! report. The sections and their value shapes are in
//! `analyst/profile/schema.json` ([`ProfileSchema`]); the derived sections are
//! read live from signal ([`derived`]). See `analyst/README.md`, "Company
//! profiles".

pub mod admin;
pub mod consumer;
pub mod derived;
pub mod dynamic;
pub mod events;
pub mod input;
pub mod job;
pub mod phase;
pub mod queue;
pub mod requests;
pub mod runs;
pub mod scheduler;
pub mod schema;
pub mod triggers;
pub(crate) mod upload;
pub mod watch;

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::PgPool;

use crate::clock::Clock;
use crate::store::Store;

pub use derived::{Derived, InsiderTransaction, UpcomingEvent};
pub use runs::{
    NewProfileRun, ProfileError, ProfileKind, ProfileRun, ProfileRunEnd, StoredUpload, Trigger,
};
pub use schema::{validate, AsOf, Part, Precision, Problem, ProfileSchema, Scope, ValidFact};

/// One stored version of a fact.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
pub struct Fact {
    /// The row's id.
    pub id: i64,
    /// The section.
    pub section: String,
    /// The key.
    pub key: String,
    /// The value.
    pub value: Value,
    /// Where it comes from.
    pub source_name: String,
    /// A link to the source.
    pub source_url: Option<String>,
    /// When it was published or true (a day starts at its UTC midnight).
    pub as_of: Option<DateTime<Utc>>,
    /// `instant` or `day`.
    pub as_of_precision: Option<String>,
    /// From when a point-in-time read may see it.
    pub known_from: Option<DateTime<Utc>>,
    /// Whether the schema marked the key timeless when it was stored.
    pub timeless: bool,
    /// When analyst stored it.
    pub observed_at: DateTime<Utc>,
    /// The run that uploaded it.
    pub run_id: i64,
    /// When a newer version replaced it.
    pub superseded_at: Option<DateTime<Utc>>,
}

const FACT_COLUMNS: &str = "id, section, key, value, source_name, source_url, as_of, \
     as_of_precision, known_from, timeless, observed_at, run_id, superseded_at";

/// A company's profile, current or as known at an instant.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Profile {
    /// The company's ticker.
    pub ticker: String,
    /// The company's exchange.
    pub exchange_mic: String,
    /// The instant the profile is as of; `None` for the current profile.
    pub as_of: Option<DateTime<Utc>>,
    /// The stored facts by section, then key.
    pub sections: BTreeMap<String, BTreeMap<String, Fact>>,
    /// The sections read live from signal.
    pub derived: Derived,
}

/// What happened to a fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// It was stored.
    Added,
    /// A newer version replaced it.
    Superseded,
}

/// One change since an instant.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    /// Added or superseded.
    pub kind: ChangeKind,
    /// When.
    pub at: DateTime<Utc>,
    /// The fact.
    pub fact: Fact,
}

/// Why a profile could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// The analyst database failed.
    #[error("analyst database: {0}")]
    Analyst(#[source] sqlx::Error),
    /// Signal's database failed.
    #[error("signal database: {0}")]
    Signal(#[source] sqlx::Error),
}

impl Store {
    /// The version of each `section/key` of a company known at `t`, or the
    /// current version of each without `t`. At `t`: among the versions that
    /// are timeless without `as_of` or whose `known_from` is at or before `t`,
    /// the one ranking highest (`known_from`, else `observed_at`; then
    /// `observed_at`, then `id`).
    pub async fn profile_facts(
        &self,
        ticker: &str,
        mic: &str,
        t: Option<DateTime<Utc>>,
    ) -> Result<Vec<Fact>, sqlx::Error> {
        let sql = match t {
            None => format!(
                "SELECT {FACT_COLUMNS} FROM profile_facts
                 WHERE ticker = $1 AND exchange_mic = $2 AND superseded_at IS NULL
                 ORDER BY section, key"
            ),
            Some(_) => format!(
                "SELECT DISTINCT ON (section, key) {FACT_COLUMNS} FROM profile_facts
                 WHERE ticker = $1 AND exchange_mic = $2
                   AND (known_from IS NULL OR known_from <= $3)
                 ORDER BY section, key, COALESCE(known_from, observed_at) DESC, observed_at DESC, id DESC"
            ),
        };
        sqlx::query_as(&sql)
            .bind(ticker)
            .bind(mic)
            .bind(t)
            .fetch_all(&self.pool)
            .await
    }

    /// Every version of one `section/key`, oldest stored first.
    pub async fn fact_history(
        &self,
        ticker: &str,
        mic: &str,
        section: &str,
        key: &str,
    ) -> Result<Vec<Fact>, sqlx::Error> {
        let sql = format!(
            "SELECT {FACT_COLUMNS} FROM profile_facts
             WHERE ticker = $1 AND exchange_mic = $2 AND section = $3 AND key = $4
             ORDER BY observed_at, id"
        );
        sqlx::query_as(&sql)
            .bind(ticker)
            .bind(mic)
            .bind(section)
            .bind(key)
            .fetch_all(&self.pool)
            .await
    }

    /// The facts of a company added or superseded after `since`, in the order
    /// they happened. A fact added and superseded since then appears twice.
    pub async fn profile_changes(
        &self,
        ticker: &str,
        mic: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<Change>, sqlx::Error> {
        let sql = format!(
            "SELECT {FACT_COLUMNS} FROM profile_facts
             WHERE ticker = $1 AND exchange_mic = $2 AND observed_at > $3
             UNION
             SELECT {FACT_COLUMNS} FROM profile_facts
             WHERE ticker = $1 AND exchange_mic = $2 AND superseded_at > $3"
        );
        let facts: Vec<Fact> = sqlx::query_as(&sql)
            .bind(ticker)
            .bind(mic)
            .bind(since)
            .fetch_all(&self.pool)
            .await?;
        let mut changes = Vec::with_capacity(facts.len());
        for fact in facts {
            if let Some(at) = fact.superseded_at.filter(|at| *at > since) {
                changes.push(Change {
                    kind: ChangeKind::Superseded,
                    at,
                    fact: fact.clone(),
                });
            }
            if fact.observed_at > since {
                changes.push(Change {
                    kind: ChangeKind::Added,
                    at: fact.observed_at,
                    fact,
                });
            }
        }
        changes.sort_by_key(|change| {
            (
                change.at,
                change.fact.id,
                change.kind == ChangeKind::Superseded,
            )
        });
        Ok(changes)
    }
}

/// Reads profiles: stored facts from the analyst database, derived sections
/// from signal's (a read-only pool).
#[derive(Clone)]
pub struct Profiles {
    store: Store,
    signal: PgPool,
    clock: Arc<dyn Clock>,
}

impl Profiles {
    /// Reads from `store` and signal's read-only `signal` pool; `clock` is the
    /// instant of a current read's derived sections.
    pub fn new(store: Store, signal: PgPool, clock: Arc<dyn Clock>) -> Profiles {
        Profiles {
            store,
            signal,
            clock,
        }
    }

    /// A company's current profile, or the profile as known at `as_of`: per
    /// `section/key` the newest version known then (timeless facts are known
    /// at any instant, dated facts only from their `known_from`), and the
    /// derived sections as signal knew them then.
    pub async fn profile(
        &self,
        ticker: &str,
        mic: &str,
        as_of: Option<DateTime<Utc>>,
    ) -> Result<Profile, ReadError> {
        let t = as_of.unwrap_or_else(|| self.clock.now());
        let (facts, upcoming, insiders) = tokio::join!(
            self.store.profile_facts(ticker, mic, as_of),
            derived::upcoming_events(&self.signal, ticker, mic, t),
            derived::insider_transactions(&self.signal, ticker, t),
        );
        let mut sections: BTreeMap<String, BTreeMap<String, Fact>> = BTreeMap::new();
        for fact in facts.map_err(ReadError::Analyst)? {
            sections
                .entry(fact.section.clone())
                .or_default()
                .insert(fact.key.clone(), fact);
        }
        Ok(Profile {
            ticker: ticker.to_owned(),
            exchange_mic: mic.to_owned(),
            as_of,
            sections,
            derived: Derived {
                upcoming_events: upcoming.map_err(ReadError::Signal)?,
                insider_transactions: insiders.map_err(ReadError::Signal)?,
            },
        })
    }

    /// The facts of a company added or superseded after `since`.
    pub async fn changes(
        &self,
        ticker: &str,
        mic: &str,
        since: DateTime<Utc>,
    ) -> Result<Vec<Change>, ReadError> {
        self.store
            .profile_changes(ticker, mic, since)
            .await
            .map_err(ReadError::Analyst)
    }
}
