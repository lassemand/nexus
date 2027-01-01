//! The tables of the main CI watch: `main_ci_runs` and `main_ci_failures`.

use chrono::{DateTime, Utc};
use sqlx::{PgExecutor, PgPool, Row};
use uuid::Uuid;

use crate::github_api::types::WorkflowRun;

/// A re-run whose result has not been seen yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rerun {
    pub run_id: i64,
    /// The attempt that failed; the re-run is a later one.
    pub run_attempt: i32,
    pub failed_checks: Vec<String>,
}

/// Who an open failure was handed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// The set with this slug was woken.
    Set(String),
    /// A Linear issue, with its identifier once Linear is known to have it.
    Issue {
        id: Uuid,
        identifier: Option<String>,
    },
}

/// The open failure of a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub id: i64,
    pub sha: String,
    pub run_id: i64,
    pub run_number: i64,
    pub failed_checks: Vec<String>,
    pub owner: Owner,
    /// When it was handed to the owner.
    pub created_at: DateTime<Utc>,
    pub green_at: Option<DateTime<Utc>>,
}

/// Whether this attempt of a run was acted on.
pub async fn acted(pool: &PgPool, repo: &str, run: &WorkflowRun) -> Result<bool, sqlx::Error> {
    sqlx::query("SELECT 1 FROM main_ci_runs WHERE repo = $1 AND run_id = $2 AND run_attempt = $3")
        .bind(repo)
        .bind(run.id)
        .bind(run.run_attempt)
        .fetch_optional(pool)
        .await
        .map(|r| r.is_some())
}

/// Records the action taken for an attempt; `false` when one was recorded.
pub async fn record_run(
    db: impl PgExecutor<'_>,
    repo: &str,
    run: &WorkflowRun,
    action: &str,
    failed_checks: &[String],
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    sqlx::query(
        "INSERT INTO main_ci_runs (repo, run_id, run_attempt, sha, action, failed_checks, at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
    )
    .bind(repo)
    .bind(run.id)
    .bind(run.run_attempt)
    .bind(&run.head_sha)
    .bind(action)
    .bind(failed_checks)
    .bind(now)
    .execute(db)
    .await
    .map(|r| r.rows_affected() == 1)
}

/// The re-runs whose result has not been seen.
pub async fn open_reruns(pool: &PgPool, repo: &str) -> Result<Vec<Rerun>, sqlx::Error> {
    sqlx::query(
        "SELECT run_id, run_attempt, failed_checks FROM main_ci_runs \
         WHERE repo = $1 AND action = 'rerun' AND NOT settled ORDER BY at DESC LIMIT 50",
    )
    .bind(repo)
    .fetch_all(pool)
    .await?
    .iter()
    .map(|r| {
        Ok(Rerun {
            run_id: r.try_get("run_id")?,
            run_attempt: r.try_get("run_attempt")?,
            failed_checks: r.try_get("failed_checks")?,
        })
    })
    .collect()
}

/// Marks a re-run's result as seen; `false` when it already was.
pub async fn settle_rerun(pool: &PgPool, repo: &str, rerun: &Rerun) -> Result<bool, sqlx::Error> {
    sqlx::query(
        "UPDATE main_ci_runs SET settled = TRUE \
         WHERE repo = $1 AND run_id = $2 AND run_attempt = $3 AND NOT settled",
    )
    .bind(repo)
    .bind(rerun.run_id)
    .bind(rerun.run_attempt)
    .execute(pool)
    .await
    .map(|r| r.rows_affected() == 1)
}

/// The repository's open failure.
pub async fn open_failure(pool: &PgPool, repo: &str) -> Result<Option<Failure>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, sha, run_id, run_number, failed_checks, set_slug, issue_id, \
                issue_identifier, created_at, green_at \
         FROM main_ci_failures WHERE repo = $1 AND closed_at IS NULL",
    )
    .bind(repo)
    .fetch_optional(pool)
    .await?;
    row.map(|r| {
        let owner = match r.try_get::<Option<String>, _>("set_slug")? {
            Some(slug) => Owner::Set(slug),
            None => Owner::Issue {
                id: r.try_get("issue_id")?,
                identifier: r.try_get("issue_identifier")?,
            },
        };
        Ok(Failure {
            id: r.try_get("id")?,
            sha: r.try_get("sha")?,
            run_id: r.try_get("run_id")?,
            run_number: r.try_get("run_number")?,
            failed_checks: r.try_get("failed_checks")?,
            owner,
            created_at: r.try_get("created_at")?,
            green_at: r.try_get("green_at")?,
        })
    })
    .transpose()
}

/// Opens a failure for `run`, handed to `owner`. The repository must have no
/// open one.
pub async fn open(
    db: impl PgExecutor<'_>,
    repo: &str,
    run: &WorkflowRun,
    failed_checks: &[String],
    owner: &Owner,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let (slug, issue) = match owner {
        Owner::Set(slug) => (Some(slug), None),
        Owner::Issue { id, .. } => (None, Some(id)),
    };
    sqlx::query(
        "INSERT INTO main_ci_failures \
           (repo, sha, run_id, run_number, failed_checks, set_slug, issue_id, created_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(repo)
    .bind(&run.head_sha)
    .bind(run.id)
    .bind(run.run_number)
    .bind(failed_checks)
    .bind(slug)
    .bind(issue)
    .bind(now)
    .execute(db)
    .await
    .map(|_| ())
}

/// Makes `run` the last red run reported for a failure.
pub async fn update(
    db: impl PgExecutor<'_>,
    id: i64,
    run: &WorkflowRun,
    failed_checks: &[String],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE main_ci_failures SET sha = $2, run_id = $3, run_number = $4, \
                failed_checks = $5, green_at = NULL WHERE id = $1",
    )
    .bind(id)
    .bind(&run.head_sha)
    .bind(run.id)
    .bind(run.run_number)
    .bind(failed_checks)
    .execute(db)
    .await
    .map(|_| ())
}

/// Records that Linear has the issue with this id.
pub async fn identify(
    db: impl PgExecutor<'_>,
    issue_id: Uuid,
    identifier: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE main_ci_failures SET issue_identifier = $2 WHERE issue_id = $1")
        .bind(issue_id)
        .bind(identifier)
        .execute(db)
        .await
        .map(|_| ())
}

/// Records that main turned green after the failure.
pub async fn set_green(pool: &PgPool, id: i64, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE main_ci_failures SET green_at = $2 WHERE id = $1")
        .bind(id)
        .bind(now)
        .execute(pool)
        .await
        .map(|_| ())
}

/// Closes the repository's open failure, if it has one.
pub async fn close(
    db: impl PgExecutor<'_>,
    repo: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE main_ci_failures SET closed_at = $2 WHERE repo = $1 AND closed_at IS NULL")
        .bind(repo)
        .bind(now)
        .execute(db)
        .await
        .map(|_| ())
}
