//! The queue of architect jobs in conductor's database (`architect_jobs`).

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

use super::Kind;
use crate::review::PullRequest;

/// One row of the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Job {
    pub id: i64,
    pub dedupe_key: String,
    #[sqlx(try_from = "String")]
    pub kind: Kind,
    pub subject: String,
    pub repo: String,
    #[sqlx(try_from = "i64")]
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

/// Queues a job; `false` when this key, subject and kind already has one.
pub async fn enqueue(
    pool: &PgPool,
    key: &str,
    kind: Kind,
    pr: &PullRequest,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "INSERT INTO architect_jobs \
         (dedupe_key, kind, subject, repo, pr_number, not_before, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $6, $6) \
         ON CONFLICT (dedupe_key, subject, kind) DO NOTHING",
    )
    .bind(key)
    .bind(kind.as_str())
    .bind(&pr.head_sha)
    .bind(&pr.repo)
    .bind(pr.number as i64)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Starts the oldest due job and counts the attempt. Two jobs of one dedupe
/// key never run at the same time, so the second always sees the first one's
/// ticket.
pub async fn claim(pool: &PgPool, now: DateTime<Utc>) -> Result<Option<Job>, sqlx::Error> {
    sqlx::query_as(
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
    .await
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
    sqlx::query_as("SELECT * FROM architect_jobs WHERE state = 'running' ORDER BY id")
        .fetch_all(pool)
        .await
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

/// Whether a job of this dedupe key is running.
pub async fn is_running(pool: &PgPool, dedupe_key: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM architect_jobs WHERE dedupe_key = $1 AND state = 'running')",
    )
    .bind(dedupe_key)
    .fetch_one(pool)
    .await
}

/// Jobs waiting or running.
pub async fn depth(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM architect_jobs WHERE state IN ('queued', 'running')")
        .fetch_one(pool)
        .await
}

/// The newest `limit` jobs, open ones first.
pub async fn list(pool: &PgPool, limit: i64) -> Result<Vec<Job>, sqlx::Error> {
    sqlx::query_as(
        "SELECT * FROM architect_jobs \
         ORDER BY (state IN ('queued', 'running')) DESC, updated_at DESC, id DESC LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}
