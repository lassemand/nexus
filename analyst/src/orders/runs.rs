//! The queue of order-limit runs (NEX-350) in `order_limit_runs`: a sibling of
//! `profile_runs`, so an order-limit run never counts as a profile success.
//!
//! At most one run per company is queued or running (a unique index). A
//! report's run fires once per key (its fiscal period, else the publish day),
//! however many language versions it has. A failed run is retried at most
//! twice, as a new row that names the one it retries.

use chrono::{DateTime, Duration, Utc};
use sqlx::{PgPool, Postgres, Transaction};

use crate::store::RunRecord;

/// The most attempts of one run, the first included.
pub const MAX_ATTEMPTS: i32 = 3;
/// How long a failed run waits before its retry may start.
pub const RETRY_AFTER: Duration = Duration::minutes(10);
/// The most uploads of limits one run may make; the third failed one ends it
/// as `rejected`.
pub const MAX_UPLOADS: i32 = 3;

/// Why an order-limit run was queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunTrigger {
    /// The company was enabled.
    Enabled,
    /// The company published a quarterly or annual report.
    Report,
    /// The owner asked for it.
    Manual,
    /// A failed run is tried again.
    Retry,
}

impl RunTrigger {
    /// As stored.
    pub fn as_str(self) -> &'static str {
        match self {
            RunTrigger::Enabled => "enabled",
            RunTrigger::Report => "report",
            RunTrigger::Manual => "manual",
            RunTrigger::Retry => "retry",
        }
    }
}

/// A stored order-limit run.
#[derive(Debug, Clone, PartialEq, serde::Serialize, sqlx::FromRow)]
pub struct OrderRun {
    /// The run's id.
    pub id: i64,
    /// The ticker.
    pub ticker: String,
    /// The exchange.
    pub exchange_mic: String,
    /// `enabled`, `report`, `manual` or `retry`.
    pub trigger: String,
    /// The report's key, for a `report` run.
    pub trigger_key: Option<String>,
    /// The key of a report that arrived while this run was running; it is
    /// queued as its own `report` run when this one ends.
    pub follow_up_key: Option<String>,
    /// 1 for a first run, up to [`MAX_ATTEMPTS`].
    pub attempt: i32,
    /// The run this one retries.
    pub retry_of: Option<i64>,
    /// `queued`, `running`, `succeeded`, `no_limits`, `rejected`, `failed`,
    /// `timed_out` or `cancelled`.
    pub status: String,
    /// Why it ended, or the failed checks of its last upload.
    pub detail: Option<String>,
    /// Uploads of limits so far.
    pub uploads: i32,
    /// The version its accepted upload stored.
    pub limit_version_id: Option<i64>,
    /// The Kubernetes Job.
    pub job_name: Option<String>,
    /// The SHA-256 (hex) of the upload token.
    #[serde(skip)]
    pub upload_token_hash: Option<String>,
    /// The image.
    pub image: Option<String>,
    /// When a trigger queued it.
    pub queued_at: DateTime<Utc>,
    /// When it started (the queue time while queued).
    pub started_at: DateTime<Utc>,
    /// Not before this instant.
    pub run_after: DateTime<Utc>,
    /// When it ended.
    pub finished_at: Option<DateTime<Utc>>,
}

const COLUMNS: &str =
    "id, ticker, exchange_mic, trigger, trigger_key, follow_up_key, attempt, retry_of, status, \
     detail, uploads, limit_version_id, job_name, upload_token_hash, image, queued_at, started_at, \
     run_after, finished_at";

/// What queueing did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queued {
    /// A new run was queued.
    Queued(i64),
    /// The company already has a queued or running run.
    AlreadyActive,
    /// This report already queued its run.
    AlreadyFired,
    /// The company's run is running and started before this report: the
    /// report is queued as its own run when that run ends (the id is the
    /// running run's).
    FollowUp(i64),
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    /// Limits were accepted and stored.
    Succeeded,
    /// The agent found no usable link between orders and the share price.
    NoLimits,
    /// The third upload of limits failed its checks.
    Rejected,
    /// The Job gave up or died.
    Failed,
    /// The Job ran past its deadline.
    TimedOut,
}

impl RunEnd {
    /// As stored, and the `outcome` label of `analyst_order_limit_runs_total`.
    pub fn as_str(self) -> &'static str {
        match self {
            RunEnd::Succeeded => "succeeded",
            RunEnd::NoLimits => "no_limits",
            RunEnd::Rejected => "rejected",
            RunEnd::Failed => "failed",
            RunEnd::TimedOut => "timed_out",
        }
    }

    /// True when the run is retried.
    pub fn retried(self) -> bool {
        matches!(self, RunEnd::Failed | RunEnd::TimedOut)
    }
}

/// A run that ended, and the retry it queued, if any.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    /// The run, as it ended.
    pub run: OrderRun,
    /// The retry queued for a failed run.
    pub retry: Option<i64>,
    /// The report run queued for a report that arrived while it ran (none
    /// when a retry was queued: the retry starts later and reads it).
    pub follow_up: Option<i64>,
}

/// The order-limit runs in the analyst database.
#[derive(Debug, Clone)]
pub struct OrderRuns {
    pool: PgPool,
}

impl OrderRuns {
    /// The runs on `pool`.
    pub fn new(pool: PgPool) -> OrderRuns {
        OrderRuns { pool }
    }

    /// The pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Queues a run for a company, unless one is queued or running, or a
    /// report with the same `trigger_key` already queued one.
    pub async fn enqueue(
        &self,
        ticker: &str,
        exchange_mic: &str,
        trigger: RunTrigger,
        trigger_key: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Queued, sqlx::Error> {
        let inserted: Option<i64> = sqlx::query_scalar(
            "INSERT INTO order_limit_runs (ticker, exchange_mic, trigger, trigger_key, status,
                 queued_at, started_at, run_after)
             VALUES ($1, $2, $3, $4, 'queued', $5, $5, $5)
             ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(trigger.as_str())
        .bind(trigger_key)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(id) = inserted {
            return Ok(Queued::Queued(id));
        }
        let fired = self
            .fired(ticker, exchange_mic, trigger, trigger_key)
            .await?;
        if fired {
            return Ok(Queued::AlreadyFired);
        }
        if let (RunTrigger::Report, Some(key)) = (trigger, trigger_key) {
            let running: Option<i64> = sqlx::query_scalar(
                "UPDATE order_limit_runs SET follow_up_key = $3
                 WHERE ticker = $1 AND exchange_mic = $2 AND status = 'running'
                 RETURNING id",
            )
            .bind(ticker)
            .bind(exchange_mic)
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
            if let Some(id) = running {
                return Ok(Queued::FollowUp(id));
            }
            let again: Option<i64> = sqlx::query_scalar(
                "INSERT INTO order_limit_runs (ticker, exchange_mic, trigger, trigger_key, status,
                     queued_at, started_at, run_after)
                 VALUES ($1, $2, 'report', $3, 'queued', $4, $4, $4)
                 ON CONFLICT DO NOTHING RETURNING id",
            )
            .bind(ticker)
            .bind(exchange_mic)
            .bind(key)
            .bind(now)
            .fetch_optional(&self.pool)
            .await?;
            if let Some(id) = again {
                return Ok(Queued::Queued(id));
            }
        }
        Ok(Queued::AlreadyActive)
    }

    async fn fired(
        &self,
        ticker: &str,
        exchange_mic: &str,
        trigger: RunTrigger,
        trigger_key: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        if let Some(key) = trigger_key {
            let fired: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM order_limit_runs
                 WHERE ticker = $1 AND exchange_mic = $2 AND trigger = $3 AND trigger_key = $4",
            )
            .bind(ticker)
            .bind(exchange_mic)
            .bind(trigger.as_str())
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
            return Ok(fired.is_some());
        }
        Ok(false)
    }

    /// The run with `id`.
    pub async fn run(&self, id: i64) -> Result<Option<OrderRun>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM order_limit_runs WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
    }

    /// The run whose upload token hashes to `hash`.
    pub async fn run_for_upload(&self, hash: &str) -> Result<Option<OrderRun>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM order_limit_runs WHERE upload_token_hash = $1"
        ))
        .bind(hash)
        .fetch_optional(&self.pool)
        .await
    }

    /// The company's runs, newest first.
    pub async fn company_runs(
        &self,
        ticker: &str,
        exchange_mic: &str,
        limit: i64,
    ) -> Result<Vec<OrderRun>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM order_limit_runs WHERE ticker = $1 AND exchange_mic = $2
             ORDER BY id DESC LIMIT $3"
        ))
        .bind(ticker)
        .bind(exchange_mic)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
    }

    /// Runs holding a slot.
    pub async fn running_count(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT count(*) FROM order_limit_runs WHERE status = 'running'")
            .fetch_one(&self.pool)
            .await
    }

    /// Runs waiting for a slot at `now`.
    pub async fn queue_depth(&self, now: DateTime<Utc>) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT count(*) FROM order_limit_runs WHERE status = 'queued' AND run_after <= $1",
        )
        .bind(now)
        .fetch_one(&self.pool)
        .await
    }

    /// The running runs.
    pub async fn running(&self) -> Result<Vec<OrderRun>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM order_limit_runs WHERE status = 'running' ORDER BY id"
        ))
        .fetch_all(&self.pool)
        .await
    }

    /// The next due queued run (not in `exclude`), without claiming it: a
    /// manual run first, then by when it became due. Its input is built
    /// while it is still queued, so the watcher never sees it running
    /// without a Job.
    pub async fn next_due(
        &self,
        now: DateTime<Utc>,
        exclude: &[i64],
    ) -> Result<Option<OrderRun>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM order_limit_runs
             WHERE status = 'queued' AND run_after <= $1 AND NOT (id = ANY($2))
             ORDER BY (trigger = 'manual') DESC, run_after, id
             LIMIT 1"
        ))
        .bind(now)
        .bind(exclude)
        .fetch_optional(&self.pool)
        .await
    }

    /// Moves the queued run `id` to running, right before its Job is
    /// created. `None` when it is no longer queued (cancelled meanwhile).
    pub async fn claim(
        &self,
        id: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<OrderRun>, sqlx::Error> {
        sqlx::query_as(&format!(
            "UPDATE order_limit_runs SET status = 'running', started_at = $2
             WHERE id = $1 AND status = 'queued'
             RETURNING {COLUMNS}"
        ))
        .bind(id)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
    }

    /// Records the Job a claimed run was launched as. False when the run was
    /// cancelled meanwhile.
    pub async fn set_launch(
        &self,
        id: i64,
        job_name: &str,
        upload_token_hash: &str,
        image: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query(
            "UPDATE order_limit_runs SET job_name = $2, upload_token_hash = $3, image = $4
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(job_name)
        .bind(upload_token_hash)
        .bind(image)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0)
    }

    /// Puts a running run back in the queue after a usage limit: due again at
    /// `run_after`, without using an attempt; the Job and token are forgotten.
    pub async fn requeue_rate_limited(
        &self,
        id: i64,
        run_after: DateTime<Utc>,
        detail: &str,
    ) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query(
            "UPDATE order_limit_runs SET status = 'queued', started_at = queued_at,
                    run_after = $2, job_name = NULL, upload_token_hash = NULL, detail = $3,
                    follow_up_key = NULL,
                    uploads = 0, failure_reason = 'rate_limited',
                    rate_limited_count = rate_limited_count + 1
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(run_after)
        .bind(detail)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0)
    }

    /// Counts a failed upload of a running run and notes its failed checks.
    /// Returns the uploads so far, or `None` when the run is not running.
    pub async fn count_failed_upload(
        &self,
        id: i64,
        detail: &str,
    ) -> Result<Option<i32>, sqlx::Error> {
        sqlx::query_scalar(
            "UPDATE order_limit_runs SET uploads = uploads + 1, detail = $2
             WHERE id = $1 AND status = 'running' RETURNING uploads",
        )
        .bind(id)
        .bind(detail)
        .fetch_optional(&self.pool)
        .await
    }

    /// Ends a running run with the Job's record (numbers and transcript); a
    /// failed or timed-out run below [`MAX_ATTEMPTS`] queues its retry in the
    /// same transaction. `None` when the run was not running.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish(
        &self,
        id: i64,
        end: RunEnd,
        detail: Option<&str>,
        record: &RunRecord,
        limit_version_id: Option<i64>,
        count_upload: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<Ended>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let Some(run) = finish_in(
            &mut tx,
            id,
            end,
            detail,
            record,
            limit_version_id,
            count_upload,
            now,
        )
        .await?
        else {
            tx.rollback().await?;
            return Ok(None);
        };
        let retry = if end.retried() && run.attempt < MAX_ATTEMPTS {
            sqlx::query_scalar(
                "INSERT INTO order_limit_runs (ticker, exchange_mic, trigger, attempt, retry_of,
                     status, queued_at, started_at, run_after)
                 VALUES ($1, $2, 'retry', $3, $4, 'queued', $5, $5, $6)
                 ON CONFLICT DO NOTHING RETURNING id",
            )
            .bind(&run.ticker)
            .bind(&run.exchange_mic)
            .bind(run.attempt + 1)
            .bind(run.id)
            .bind(now)
            .bind(now + RETRY_AFTER)
            .fetch_optional(&mut *tx)
            .await?
        } else {
            None
        };
        let follow_up = match (&run.follow_up_key, retry) {
            (Some(key), None) => {
                sqlx::query_scalar(
                    "INSERT INTO order_limit_runs (ticker, exchange_mic, trigger, trigger_key,
                         status, queued_at, started_at, run_after)
                     VALUES ($1, $2, 'report', $3, 'queued', $4, $4, $4)
                     ON CONFLICT DO NOTHING RETURNING id",
                )
                .bind(&run.ticker)
                .bind(&run.exchange_mic)
                .bind(key)
                .bind(now)
                .fetch_optional(&mut *tx)
                .await?
            }
            _ => None,
        };
        tx.commit().await?;
        Ok(Some(Ended {
            run,
            retry,
            follow_up,
        }))
    }

    /// Cancels the company's queued and running runs and returns them with
    /// whether each was running, so the caller can delete their Jobs.
    pub async fn cancel_company(
        &self,
        ticker: &str,
        exchange_mic: &str,
        detail: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<(OrderRun, bool)>, sqlx::Error> {
        let rows: Vec<(i64, bool)> = sqlx::query_as(
            "WITH target AS (
                 SELECT id, status AS was FROM order_limit_runs
                 WHERE ticker = $1 AND exchange_mic = $2 AND status IN ('queued', 'running')
                 FOR UPDATE),
             done AS (
                 UPDATE order_limit_runs SET status = 'cancelled', detail = $3, finished_at = $4
                 WHERE id IN (SELECT id FROM target) RETURNING id)
             SELECT done.id, target.was = 'running' FROM done JOIN target USING (id) ORDER BY id",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(detail)
        .bind(now)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, was_running) in rows {
            if let Some(run) = self.run(id).await? {
                out.push((run, was_running));
            }
        }
        Ok(out)
    }

    /// Cancels one claimed run that cannot start (its company is not enabled).
    pub async fn cancel(
        &self,
        id: i64,
        detail: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query(
            "UPDATE order_limit_runs SET status = 'cancelled', detail = $2, finished_at = $3
             WHERE id = $1 AND status IN ('queued', 'running') AND job_name IS NULL",
        )
        .bind(id)
        .bind(detail)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0)
    }

    /// The cancelled runs among `ids`, whose Jobs a cancel may have left.
    pub async fn cancelled(&self, ids: &[i64]) -> Result<Vec<OrderRun>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM order_limit_runs WHERE status = 'cancelled' AND id = ANY($1)"
        ))
        .bind(ids)
        .fetch_all(&self.pool)
        .await
    }

    /// Per enabled company without an override: the later of its last
    /// successful run (`succeeded` or `no_limits`) and when it was last
    /// enabled, so a re-enable restarts the clock; for the staleness gauge.
    pub async fn last_success_per_company(
        &self,
    ) -> Result<Vec<(String, String, DateTime<Utc>)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT c.ticker, c.exchange_mic,
                    COALESCE(GREATEST((SELECT max(r.finished_at) FROM order_limit_runs r
                                       WHERE r.ticker = c.ticker AND r.exchange_mic = c.exchange_mic
                                         AND r.status IN ('succeeded', 'no_limits')),
                                      c.enabled_at),
                             c.updated_at)
             FROM order_companies c
             WHERE c.enabled
               AND NOT EXISTS (SELECT 1 FROM order_limit_versions v
                               WHERE v.ticker = c.ticker AND v.exchange_mic = c.exchange_mic
                                 AND v.status = 'active' AND v.origin = 'override')
             ORDER BY 1, 2",
        )
        .fetch_all(&self.pool)
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_in(
    tx: &mut Transaction<'_, Postgres>,
    id: i64,
    end: RunEnd,
    detail: Option<&str>,
    record: &RunRecord,
    limit_version_id: Option<i64>,
    count_upload: bool,
    now: DateTime<Utc>,
) -> Result<Option<OrderRun>, sqlx::Error> {
    let stats = &record.stats;
    let run: Option<OrderRun> = sqlx::query_as(&format!(
        "UPDATE order_limit_runs SET status = $2, detail = COALESCE($3, detail), finished_at = $4,
             limit_version_id = COALESCE($5, limit_version_id),
             uploads = uploads + CASE WHEN $6 THEN 1 ELSE 0 END,
             claude_code_version = $7, model = $8, cpu_seconds = $9, memory_peak_bytes = $10,
             wall_seconds = $11, claude_seconds = $12, turns = $13, input_tokens = $14,
             output_tokens = $15, failure_reason = $16
         WHERE id = $1 AND status = 'running' RETURNING {COLUMNS}"
    ))
    .bind(id)
    .bind(end.as_str())
    .bind(detail)
    .bind(now)
    .bind(limit_version_id)
    .bind(count_upload)
    .bind(&stats.claude_code_version)
    .bind(&stats.model)
    .bind(stats.cpu_seconds)
    .bind(stats.memory_peak_bytes)
    .bind(stats.wall_seconds)
    .bind(stats.claude_seconds)
    .bind(stats.turns)
    .bind(stats.input_tokens)
    .bind(stats.output_tokens)
    .bind(
        record
            .failure_reason
            .map(crate::store::FailureReason::as_str),
    )
    .fetch_optional(&mut **tx)
    .await?;
    let Some(run) = run else {
        return Ok(None);
    };
    if let Some(transcript) = &record.transcript {
        sqlx::query(
            "INSERT INTO order_limit_transcripts (run_id, transcript, truncated, created_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (run_id) DO UPDATE SET transcript = EXCLUDED.transcript,
                 truncated = EXCLUDED.truncated, created_at = EXCLUDED.created_at",
        )
        .bind(run.id)
        .bind(&transcript.gzip)
        .bind(transcript.truncated)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    }
    Ok(Some(run))
}
