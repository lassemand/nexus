//! The queue of architect jobs in conductor's database (`architect_jobs`).

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Row};

use super::Kind;

/// A job to queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewJob {
    /// Names the ticket: `dependabot-pr-<n>` or `release-<image>`.
    pub dedupe_key: String,
    /// Why a ticket is needed.
    pub kind: Kind,
    /// The head SHA the job is about, or `<run id>/<attempt>` of a release.
    pub subject: String,
    /// `owner/name` of the repository.
    pub repo: String,
    /// The pull request's number; 0 for a release.
    pub pr_number: u64,
}

/// One row of the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Job {
    pub id: i64,
    pub dedupe_key: String,
    pub kind: Kind,
    pub subject: String,
    pub repo: String,
    pub pr_number: u64,
    /// `queued`, `running`, `done` or `failed`.
    pub state: String,
    /// Attempts started, the running one included.
    pub attempts: i32,
    /// Not started before this instant.
    pub not_before: DateTime<Utc>,
    /// The ticket, once there is one.
    pub issue_identifier: Option<String>,
    /// The last error, or why the job ended without a ticket.
    pub note: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

fn job_from_row(r: &sqlx::postgres::PgRow) -> Result<Job, sqlx::Error> {
    let kind: String = r.try_get("kind")?;
    Ok(Job {
        id: r.try_get("id")?,
        dedupe_key: r.try_get("dedupe_key")?,
        kind: Kind::parse(&kind)
            .ok_or_else(|| sqlx::Error::Decode(format!("unknown job kind {kind:?}").into()))?,
        subject: r.try_get("subject")?,
        repo: r.try_get("repo")?,
        pr_number: r.try_get::<i64, _>("pr_number")? as u64,
        state: r.try_get("state")?,
        attempts: r.try_get("attempts")?,
        not_before: r.try_get("not_before")?,
        issue_identifier: r.try_get("issue_identifier")?,
        note: r.try_get("note")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

/// Queues a job; `false` when this key, subject and kind already has one.
pub async fn enqueue(pool: &PgPool, job: &NewJob, now: DateTime<Utc>) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "INSERT INTO architect_jobs \
         (dedupe_key, kind, subject, repo, pr_number, not_before, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $6, $6) \
         ON CONFLICT (dedupe_key, subject, kind) DO NOTHING",
    )
    .bind(&job.dedupe_key)
    .bind(job.kind.as_str())
    .bind(&job.subject)
    .bind(&job.repo)
    .bind(job.pr_number as i64)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Starts the oldest due job and counts the attempt. Two jobs of one dedupe
/// key never run at the same time, so the second always sees the first one's
/// ticket.
pub async fn claim(pool: &PgPool, now: DateTime<Utc>) -> Result<Option<Job>, sqlx::Error> {
    sqlx::query(
        "UPDATE architect_jobs SET state = 'running', attempts = attempts + 1, updated_at = $1 \
         WHERE id = (SELECT q.id FROM architect_jobs q \
                     WHERE q.state = 'queued' AND q.not_before <= $1 \
                       AND NOT EXISTS (SELECT 1 FROM architect_jobs r \
                                       WHERE r.dedupe_key = q.dedupe_key AND r.state = 'running') \
                     ORDER BY q.created_at, q.id LIMIT 1 FOR UPDATE SKIP LOCKED) \
         RETURNING *",
    )
    .bind(now)
    .fetch_optional(pool)
    .await?
    .as_ref()
    .map(job_from_row)
    .transpose()
}

/// Ends a job as `done` or `failed`.
pub async fn finish(
    pool: &PgPool,
    id: i64,
    state: &str,
    issue: Option<&str>,
    note: Option<&str>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE architect_jobs SET state = $2, issue_identifier = COALESCE($3, issue_identifier), \
         note = $4, updated_at = $5 WHERE id = $1",
    )
    .bind(id)
    .bind(state)
    .bind(issue)
    .bind(note)
    .bind(now)
    .execute(pool)
    .await
    .map(|_| ())
}

/// Puts a running job back in the queue, not to start before `not_before`.
/// `refund` gives the attempt back.
pub async fn requeue(
    pool: &PgPool,
    id: i64,
    not_before: DateTime<Utc>,
    refund: bool,
    note: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE architect_jobs SET state = 'queued', not_before = $2, note = $3, updated_at = $4, \
         attempts = CASE WHEN $5 THEN GREATEST(attempts - 1, 0) ELSE attempts END WHERE id = $1",
    )
    .bind(id)
    .bind(not_before)
    .bind(note)
    .bind(now)
    .bind(refund)
    .execute(pool)
    .await
    .map(|_| ())
}

/// The jobs left `running` by a conductor that stopped.
pub async fn interrupted(pool: &PgPool) -> Result<Vec<Job>, sqlx::Error> {
    sqlx::query("SELECT * FROM architect_jobs WHERE state = 'running' ORDER BY id")
        .fetch_all(pool)
        .await?
        .iter()
        .map(job_from_row)
        .collect()
}

/// Ends the waiting jobs of a dedupe key without a ticket; returns how many.
pub async fn drop_queued(
    pool: &PgPool,
    dedupe_key: &str,
    note: &str,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    sqlx::query(
        "UPDATE architect_jobs SET state = 'done', note = $2, updated_at = $3 \
         WHERE dedupe_key = $1 AND state = 'queued'",
    )
    .bind(dedupe_key)
    .bind(note)
    .bind(now)
    .execute(pool)
    .await
    .map(|done| done.rows_affected())
}

/// Whether a finished job already names this ticket.
pub async fn ticket_recorded(pool: &PgPool, identifier: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM architect_jobs WHERE issue_identifier = $1)")
        .bind(identifier)
        .fetch_one(pool)
        .await
}

/// Whether a job of this dedupe key is waiting or running.
pub async fn is_open(pool: &PgPool, dedupe_key: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM architect_jobs \
         WHERE dedupe_key = $1 AND state IN ('queued', 'running'))",
    )
    .bind(dedupe_key)
    .fetch_one(pool)
    .await
}

/// Whether `image` in this attempt of a release run is handled; an empty
/// image asks for the whole attempt.
pub async fn run_seen(
    pool: &PgPool,
    run: i64,
    attempt: i32,
    image: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM release_runs_seen \
         WHERE run_id = $1 AND run_attempt = $2 AND image = $3)",
    )
    .bind(run)
    .bind(attempt)
    .bind(image)
    .fetch_one(pool)
    .await
}

/// Records what [`run_seen`] asks for and, if the run released the image, when
/// it ended and the version.
pub async fn mark_run_seen(
    pool: &PgPool,
    run: i64,
    attempt: i32,
    image: &str,
    released: Option<(DateTime<Utc>, Option<&str>)>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO release_runs_seen (run_id, run_attempt, image, released_at, released_version) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT DO NOTHING",
    )
    .bind(run)
    .bind(attempt)
    .bind(image)
    .bind(released.map(|(at, _)| at))
    .bind(released.and_then(|(_, version)| version))
    .execute(pool)
    .await
    .map(|_| ())
}

/// Whether a run released `version` of `image`, or released it after `at`.
pub async fn released_since(
    pool: &PgPool,
    image: &str,
    at: DateTime<Utc>,
    version: Option<&str>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM release_runs_seen \
         WHERE image = $1 AND (released_at > $2 OR released_version = $3))",
    )
    .bind(image)
    .bind(at)
    .bind(version)
    .fetch_one(pool)
    .await
}

/// The instant release runs are handled up to; `first` is stored and returned
/// when there is none yet.
pub async fn release_watermark(
    pool: &PgPool,
    repo: &str,
    first: DateTime<Utc>,
) -> Result<DateTime<Utc>, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO release_poll (repo, watermark) VALUES ($1, $2) \
         ON CONFLICT (repo) DO UPDATE SET watermark = release_poll.watermark RETURNING watermark",
    )
    .bind(repo)
    .bind(first)
    .fetch_one(pool)
    .await
}

/// Moves the watermark to `to`, never back.
pub async fn move_release_watermark(
    pool: &PgPool,
    repo: &str,
    to: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE release_poll SET watermark = GREATEST(watermark, $2) WHERE repo = $1")
        .bind(repo)
        .bind(to)
        .execute(pool)
        .await
        .map(|_| ())
}

/// Jobs waiting or running.
pub async fn depth(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM architect_jobs WHERE state IN ('queued', 'running')")
        .fetch_one(pool)
        .await
}

/// The newest `limit` jobs, open ones first.
pub async fn list(pool: &PgPool, limit: i64) -> Result<Vec<Job>, sqlx::Error> {
    sqlx::query(
        "SELECT * FROM architect_jobs \
         ORDER BY (state IN ('queued', 'running')) DESC, updated_at DESC, id DESC LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?
    .iter()
    .map(job_from_row)
    .collect()
}
