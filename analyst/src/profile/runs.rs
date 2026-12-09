//! Profile runs and fact uploads in the analyst database.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;

use super::schema::{Problem, Scope, ValidFact};
use crate::store::{RunRecord, Store};

/// What a profile run refreshes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileKind {
    /// The static sections, built at registration.
    Static,
    /// The dynamic sections, refreshed on a schedule.
    Dynamic,
    /// One section, refreshed after an event.
    Section(String),
}

impl ProfileKind {
    /// The `kind` column.
    pub fn as_str(&self) -> &'static str {
        match self {
            ProfileKind::Static => "static",
            ProfileKind::Dynamic => "dynamic",
            ProfileKind::Section(_) => "section",
        }
    }

    /// The `section` column.
    pub fn section(&self) -> Option<&str> {
        match self {
            ProfileKind::Section(section) => Some(section),
            _ => None,
        }
    }

    /// Rebuilds the kind from its columns.
    pub fn from_columns(kind: &str, section: Option<String>) -> Option<ProfileKind> {
        match (kind, section) {
            ("static", None) => Some(ProfileKind::Static),
            ("dynamic", None) => Some(ProfileKind::Dynamic),
            ("section", Some(section)) => Some(ProfileKind::Section(section)),
            _ => None,
        }
    }

    /// The sections a run of this kind may upload.
    pub fn scope(&self) -> Scope {
        match self {
            ProfileKind::Static => Scope::Static,
            ProfileKind::Dynamic => Scope::Dynamic,
            ProfileKind::Section(section) => Scope::Section(section.clone()),
        }
    }
}

/// Why a profile run was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// The company was registered.
    Registered,
    /// Building history for an already registered company.
    Backfill,
    /// The periodic refresh.
    Schedule,
    /// A release or register change concerning one section.
    Event,
    /// Started by hand.
    Manual,
    /// The company published its annual report.
    AnnualReport,
}

impl Trigger {
    /// As stored.
    pub fn as_str(self) -> &'static str {
        match self {
            Trigger::Registered => "registered",
            Trigger::Backfill => "backfill",
            Trigger::Schedule => "schedule",
            Trigger::Event => "event",
            Trigger::Manual => "manual",
            Trigger::AnnualReport => "annual_report",
        }
    }
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Trigger {
    type Err = String;

    fn from_str(text: &str) -> Result<Trigger, String> {
        Ok(match text {
            "registered" => Trigger::Registered,
            "backfill" => Trigger::Backfill,
            "schedule" => Trigger::Schedule,
            "event" => Trigger::Event,
            "manual" => Trigger::Manual,
            "annual_report" => Trigger::AnnualReport,
            other => return Err(format!("unknown profile trigger {other}")),
        })
    }
}

/// How a profile run ended without an accepted upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileRunEnd {
    /// The Job gave up or died.
    Failed,
    /// The Job ran past its deadline.
    TimedOut,
}

impl ProfileRunEnd {
    fn as_str(self) -> &'static str {
        match self {
            ProfileRunEnd::Failed => "failed",
            ProfileRunEnd::TimedOut => "timed_out",
        }
    }
}

/// A profile run to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProfileRun {
    /// The company's ticker.
    pub ticker: String,
    /// The company's exchange.
    pub exchange_mic: String,
    /// What it refreshes.
    pub kind: ProfileKind,
    /// Why.
    pub trigger: Trigger,
    /// The Kubernetes Job, when there is one.
    pub job_name: Option<String>,
    /// The SHA-256 (hex) of the Job's upload token.
    pub upload_token_hash: Option<String>,
    /// The image the Job runs.
    pub image: Option<String>,
    /// When it started.
    pub started_at: DateTime<Utc>,
}

/// A stored profile run.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct ProfileRun {
    /// The run's id.
    pub id: i64,
    /// The company's ticker.
    pub ticker: String,
    /// The company's exchange.
    pub exchange_mic: String,
    /// `static`, `dynamic` or `section`.
    pub kind: String,
    /// The section of a `section` run.
    pub section: Option<String>,
    /// Why it was started.
    pub trigger: String,
    /// `queued`, `running`, `succeeded`, `failed`, `timed_out` or `cancelled`.
    pub status: String,
    /// Why it failed, or the problems of its last rejected upload.
    pub detail: Option<String>,
    /// The Kubernetes Job.
    pub job_name: Option<String>,
    /// The SHA-256 of the upload token.
    pub upload_token_hash: Option<String>,
    /// The image.
    pub image: Option<String>,
    /// The Claude Code version.
    pub claude_code_version: Option<String>,
    /// The model.
    pub model: Option<String>,
    /// CPU seconds from the Job's cgroup.
    pub cpu_seconds: Option<f64>,
    /// Peak memory from the Job's cgroup.
    pub memory_peak_bytes: Option<i64>,
    /// Wall seconds of the Job.
    pub wall_seconds: Option<f64>,
    /// Wall seconds Claude Code ran.
    pub claude_seconds: Option<f64>,
    /// Claude Code's turns.
    pub turns: Option<i32>,
    /// Input tokens.
    pub input_tokens: Option<i64>,
    /// Output tokens.
    pub output_tokens: Option<i64>,
    /// Facts stored by its upload.
    pub facts_stored: Option<i32>,
    /// Uploaded facts equal to the current version, not stored.
    pub facts_unchanged: Option<i32>,
    /// When a trigger queued it.
    pub queued_at: DateTime<Utc>,
    /// When it started: the queue time while queued, the launch time once running.
    pub started_at: DateTime<Utc>,
    /// When it ended.
    pub finished_at: Option<DateTime<Utc>>,
    /// Makes a trigger fire once (the fiscal year of an annual report run).
    pub trigger_key: Option<String>,
}

impl ProfileRun {
    /// The run's kind, parsed.
    pub fn profile_kind(&self) -> Option<ProfileKind> {
        ProfileKind::from_columns(&self.kind, self.section.clone())
    }
}

pub(crate) const RUN_COLUMNS: &str =
    "id, ticker, exchange_mic, kind, section, trigger, status, detail, job_name, \
     upload_token_hash, image, claude_code_version, model, cpu_seconds, memory_peak_bytes, \
     wall_seconds, claude_seconds, turns, input_tokens, output_tokens, facts_stored, \
     facts_unchanged, queued_at, started_at, finished_at, trigger_key";

/// What an accepted upload stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredUpload {
    /// Facts inserted, current or historical.
    pub stored: u32,
    /// Facts not inserted because the current version had the same value.
    pub unchanged: u32,
}

/// Why a profile upload or run change failed.
#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    /// No run has that id.
    #[error("profile run {0} does not exist")]
    NoSuchRun(i64),
    /// The run is no longer running.
    #[error("profile run {0} is not running")]
    NotRunning(i64),
    /// The upload does not match the profile schema.
    #[error("the upload does not match the profile schema ({} problems)", .0.len())]
    Invalid(Vec<Problem>),
    /// The database failed.
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

async fn lock_running(conn: &mut PgConnection, run_id: i64) -> Result<ProfileRun, ProfileError> {
    let sql = format!("SELECT {RUN_COLUMNS} FROM profile_runs WHERE id = $1 FOR UPDATE");
    let run: Option<ProfileRun> = sqlx::query_as(&sql)
        .bind(run_id)
        .fetch_optional(&mut *conn)
        .await?;
    match run {
        None => Err(ProfileError::NoSuchRun(run_id)),
        Some(run) if run.status != "running" => Err(ProfileError::NotRunning(run_id)),
        Some(run) => Ok(run),
    }
}

async fn write_record(
    conn: &mut PgConnection,
    run_id: i64,
    status: &str,
    detail: Option<&str>,
    record: &RunRecord,
    stored: Option<StoredUpload>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let stats = &record.stats;
    sqlx::query(
        "UPDATE profile_runs SET
             status = $2, detail = $3, finished_at = $4, claude_code_version = $5, model = $6,
             cpu_seconds = $7, memory_peak_bytes = $8, wall_seconds = $9, claude_seconds = $10,
             turns = $11, input_tokens = $12, output_tokens = $13,
             facts_stored = $14, facts_unchanged = $15, failure_reason = $16
         WHERE id = $1",
    )
    .bind(run_id)
    .bind(status)
    .bind(detail)
    .bind(now)
    .bind(&stats.claude_code_version)
    .bind(&stats.model)
    .bind(stats.cpu_seconds)
    .bind(stats.memory_peak_bytes)
    .bind(stats.wall_seconds)
    .bind(stats.claude_seconds)
    .bind(stats.turns)
    .bind(stats.input_tokens)
    .bind(stats.output_tokens)
    .bind(stored.map(|s| i32::try_from(s.stored).unwrap_or(i32::MAX)))
    .bind(stored.map(|s| i32::try_from(s.unchanged).unwrap_or(i32::MAX)))
    .bind(
        record
            .failure_reason
            .map(crate::store::FailureReason::as_str),
    )
    .execute(&mut *conn)
    .await?;
    if let Some(transcript) = &record.transcript {
        sqlx::query(
            "INSERT INTO profile_transcripts (run_id, transcript, truncated, created_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (run_id) DO UPDATE SET transcript = EXCLUDED.transcript,
                 truncated = EXCLUDED.truncated, created_at = EXCLUDED.created_at",
        )
        .bind(run_id)
        .bind(&transcript.gzip)
        .bind(transcript.truncated)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Inserts one fact as a new version of its `section/key`. The version that
/// ranks highest is the current one: ranked by `known_from` (for a timeless
/// fact without `as_of`, the instant it was stored), then by when it was
/// stored. A fact that outranks the current version supersedes it, unless its
/// value is the same, when nothing is stored; a fact that does not (an older
/// version found by a backfill) is stored as history, already superseded.
async fn insert_fact(
    conn: &mut PgConnection,
    run: &ProfileRun,
    fact: &ValidFact,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let known_from = fact.as_of.map(|a| a.known_from());
    let rank = known_from.unwrap_or(now);
    let current: Option<(i64, Value, DateTime<Utc>)> = sqlx::query_as(
        "SELECT id, value, COALESCE(known_from, observed_at) FROM profile_facts
         WHERE ticker = $1 AND exchange_mic = $2 AND section = $3 AND key = $4
           AND superseded_at IS NULL
         FOR UPDATE",
    )
    .bind(&run.ticker)
    .bind(&run.exchange_mic)
    .bind(&fact.section)
    .bind(&fact.key)
    .fetch_optional(&mut *conn)
    .await?;
    let superseded_at = match current {
        None => None,
        Some((id, value, current_rank)) if rank >= current_rank => {
            if value == fact.value {
                return Ok(false);
            }
            sqlx::query("UPDATE profile_facts SET superseded_at = $2 WHERE id = $1")
                .bind(id)
                .bind(now)
                .execute(&mut *conn)
                .await?;
            None
        }
        Some(_) => Some(now),
    };
    sqlx::query(
        "INSERT INTO profile_facts (ticker, exchange_mic, section, key, value, source_name,
             source_url, as_of, as_of_precision, known_from, timeless, observed_at, run_id, superseded_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(&run.ticker)
    .bind(&run.exchange_mic)
    .bind(&fact.section)
    .bind(&fact.key)
    .bind(&fact.value)
    .bind(&fact.source_name)
    .bind(&fact.source_url)
    .bind(fact.as_of.map(|a| a.at))
    .bind(fact.as_of.map(|a| a.precision.as_str()))
    .bind(known_from)
    .bind(fact.timeless)
    .bind(now)
    .bind(run.id)
    .bind(superseded_at)
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

impl Store {
    /// Starts a profile run and returns its id.
    pub async fn start_profile_run(&self, run: &NewProfileRun) -> Result<i64, sqlx::Error> {
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO profile_runs (ticker, exchange_mic, kind, section, trigger, job_name,
                 upload_token_hash, image, queued_at, started_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9) RETURNING id",
        )
        .bind(&run.ticker)
        .bind(&run.exchange_mic)
        .bind(run.kind.as_str())
        .bind(run.kind.section())
        .bind(run.trigger.as_str())
        .bind(&run.job_name)
        .bind(&run.upload_token_hash)
        .bind(&run.image)
        .bind(run.started_at)
        .fetch_one(&self.pool)
        .await?;
        Ok(id)
    }

    /// The profile run with `id`.
    pub async fn profile_run(&self, id: i64) -> Result<Option<ProfileRun>, sqlx::Error> {
        let sql = format!("SELECT {RUN_COLUMNS} FROM profile_runs WHERE id = $1");
        sqlx::query_as(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
    }

    /// The profile run whose upload token hashes to `hash`.
    pub async fn profile_run_for_upload(
        &self,
        hash: &str,
    ) -> Result<Option<ProfileRun>, sqlx::Error> {
        let sql = format!("SELECT {RUN_COLUMNS} FROM profile_runs WHERE upload_token_hash = $1");
        sqlx::query_as(&sql)
            .bind(hash)
            .fetch_optional(&self.pool)
            .await
    }

    /// Stores a validated upload of a running run and ends the run as
    /// `succeeded` with the Job's record, in one transaction.
    pub async fn store_profile_upload(
        &self,
        run_id: i64,
        facts: &[ValidFact],
        record: &RunRecord,
        now: DateTime<Utc>,
    ) -> Result<StoredUpload, ProfileError> {
        let mut tx = self.pool.begin().await?;
        let run = lock_running(&mut tx, run_id).await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("profile:{}:{}", run.ticker, run.exchange_mic))
            .execute(&mut *tx)
            .await?;
        let mut stored = StoredUpload {
            stored: 0,
            unchanged: 0,
        };
        for fact in facts {
            if insert_fact(&mut tx, &run, fact, now).await? {
                stored.stored += 1;
            } else {
                stored.unchanged += 1;
            }
        }
        write_record(
            &mut tx,
            run_id,
            "succeeded",
            None,
            record,
            Some(stored),
            now,
        )
        .await?;
        tx.commit().await?;
        Ok(stored)
    }

    /// Notes a rejected upload's problems on a running run, which stays
    /// running so the Job can correct and upload again.
    pub async fn note_profile_rejection(
        &self,
        run_id: i64,
        detail: &str,
    ) -> Result<(), ProfileError> {
        let mut tx = self.pool.begin().await?;
        lock_running(&mut tx, run_id).await?;
        sqlx::query("UPDATE profile_runs SET detail = $2 WHERE id = $1")
            .bind(run_id)
            .bind(detail)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Ends a running run without facts, with what the Job reported.
    pub async fn finish_profile_run(
        &self,
        run_id: i64,
        end: ProfileRunEnd,
        detail: Option<&str>,
        record: &RunRecord,
        now: DateTime<Utc>,
    ) -> Result<(), ProfileError> {
        let mut tx = self.pool.begin().await?;
        lock_running(&mut tx, run_id).await?;
        write_record(&mut tx, run_id, end.as_str(), detail, record, None, now).await?;
        tx.commit().await?;
        Ok(())
    }
}
