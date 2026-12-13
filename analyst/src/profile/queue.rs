//! The profile run queue in the analyst database: queueing a run, claiming the
//! oldest one when a slot is free, and the lookups the triggers need.

use chrono::{DateTime, Utc};

use super::runs::{ProfileKind, ProfileRun, ProfileRunEnd, Trigger, RUN_COLUMNS};
use crate::store::Store;

/// A run cancelled by [`Store::cancel_company_profile_runs`].
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct CancelledRun {
    /// The run, as cancelled.
    #[sqlx(flatten)]
    pub run: ProfileRun,
    /// Whether it was running (claimed or launched) rather than queued.
    pub was_running: bool,
}

/// What queueing a run did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueued {
    /// A new run was queued.
    Queued(i64),
    /// The company already has a queued or running static run.
    AlreadyActive(i64),
    /// This trigger already fired for its key (an annual report of a fiscal year).
    AlreadyFired,
}

impl Store {
    /// Queues a run of `kind` for a company. At most one run of a kind (and
    /// section) is queued or running per company, and a trigger with a
    /// `trigger_key` fires once per key (and section).
    pub async fn enqueue_profile_run(
        &self,
        ticker: &str,
        exchange_mic: &str,
        kind: &ProfileKind,
        trigger: Trigger,
        trigger_key: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Enqueued, sqlx::Error> {
        self.enqueue_profile_run_after(ticker, exchange_mic, kind, trigger, trigger_key, now, now)
            .await
    }

    /// Like [`Store::enqueue_profile_run`], for a run that may not start
    /// before `run_after`.
    #[allow(clippy::too_many_arguments)]
    pub async fn enqueue_profile_run_after(
        &self,
        ticker: &str,
        exchange_mic: &str,
        kind: &ProfileKind,
        trigger: Trigger,
        trigger_key: Option<&str>,
        now: DateTime<Utc>,
        run_after: DateTime<Utc>,
    ) -> Result<Enqueued, sqlx::Error> {
        let inserted: Option<(i64,)> = sqlx::query_as(
            "INSERT INTO profile_runs (ticker, exchange_mic, kind, section, trigger, trigger_key,
                 status, queued_at, started_at, run_after)
             VALUES ($1, $2, $3, $4, $5, $6, 'queued', $7, $7, $8)
             ON CONFLICT DO NOTHING RETURNING id",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(kind.as_str())
        .bind(kind.section())
        .bind(trigger.as_str())
        .bind(trigger_key)
        .bind(now)
        .bind(run_after)
        .fetch_optional(&self.pool)
        .await?;
        if let Some((id,)) = inserted {
            return Ok(Enqueued::Queued(id));
        }
        if let Some(key) = trigger_key {
            let fired: Option<(i64,)> = sqlx::query_as(
                "SELECT id FROM profile_runs
                 WHERE ticker = $1 AND exchange_mic = $2 AND trigger = $3 AND trigger_key = $4
                   AND section IS NOT DISTINCT FROM $5",
            )
            .bind(ticker)
            .bind(exchange_mic)
            .bind(trigger.as_str())
            .bind(key)
            .bind(kind.section())
            .fetch_optional(&self.pool)
            .await?;
            if fired.is_some() {
                return Ok(Enqueued::AlreadyFired);
            }
        }
        let active: Option<(i64,)> = sqlx::query_as(
            "SELECT id FROM profile_runs
             WHERE ticker = $1 AND exchange_mic = $2 AND kind = $3
               AND section IS NOT DISTINCT FROM $4 AND status IN ('queued', 'running')",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(kind.as_str())
        .bind(kind.section())
        .fetch_optional(&self.pool)
        .await?;
        Ok(match active {
            Some((id,)) => Enqueued::AlreadyActive(id),
            None => Enqueued::AlreadyFired,
        })
    }

    /// When the company's last successful static run finished.
    pub async fn last_static_success(
        &self,
        ticker: &str,
        exchange_mic: &str,
    ) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
        let (at,): (Option<DateTime<Utc>>,) = sqlx::query_as(
            "SELECT max(finished_at) FROM profile_runs
             WHERE ticker = $1 AND exchange_mic = $2 AND kind = 'static' AND status = 'succeeded'",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .fetch_one(&self.pool)
        .await?;
        Ok(at)
    }

    /// When the company's last successful run of `kind` (`static` or `dynamic`)
    /// finished, not after `until` when given. `dynamic` counts a `section` run
    /// too: it refreshes dynamic sections as well, so "when was the dynamic
    /// profile last refreshed" is the newest of the two (the scheduled
    /// refresh's own gauge, `analyst_profile_last_success_timestamp`, keeps the
    /// kinds apart).
    pub async fn last_profile_success(
        &self,
        ticker: &str,
        exchange_mic: &str,
        kind: &str,
        until: Option<DateTime<Utc>>,
    ) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
        let (at,): (Option<DateTime<Utc>>,) = sqlx::query_as(
            "SELECT max(finished_at) FROM profile_runs
             WHERE ticker = $1 AND exchange_mic = $2 AND status = 'succeeded'
               AND (kind = $3 OR ($3 = 'dynamic' AND kind = 'section'))
               AND ($4::timestamptz IS NULL OR finished_at <= $4)",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(kind)
        .bind(until)
        .fetch_one(&self.pool)
        .await?;
        Ok(at)
    }

    /// The company's queued or running run of `kind`, if any.
    pub async fn active_profile_run(
        &self,
        ticker: &str,
        exchange_mic: &str,
        kind: &str,
    ) -> Result<Option<i64>, sqlx::Error> {
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT id FROM profile_runs
             WHERE ticker = $1 AND exchange_mic = $2 AND kind = $3 AND status IN ('queued', 'running')
             ORDER BY id LIMIT 1",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(kind)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(id,)| id))
    }

    /// Cancels the company's queued and running runs of every kind, in one
    /// statement, and returns them with their `job_name` and whether each was
    /// running, so the caller can delete the Jobs. A running run is cancelled
    /// before its Job is deleted, so an upload racing with the cancel finds the
    /// run no longer running and is refused.
    pub async fn cancel_company_profile_runs(
        &self,
        ticker: &str,
        exchange_mic: &str,
        detail: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<CancelledRun>, sqlx::Error> {
        let sql = format!(
            "WITH target AS (
                 SELECT id, status AS was FROM profile_runs
                 WHERE ticker = $1 AND exchange_mic = $2 AND status IN ('queued', 'running')
                 FOR UPDATE),
             done AS (
                 UPDATE profile_runs SET status = 'cancelled', detail = $3, finished_at = $4
                 WHERE id IN (SELECT id FROM target)
                 RETURNING {RUN_COLUMNS})
             SELECT done.*, target.was = 'running' AS was_running
             FROM done JOIN target USING (id) ORDER BY id"
        );
        sqlx::query_as(&sql)
            .bind(ticker)
            .bind(exchange_mic)
            .bind(detail)
            .bind(now)
            .fetch_all(&self.pool)
            .await
    }

    /// The cancelled runs among `ids`: whose Jobs, if any still exist, a cancel
    /// left behind.
    pub async fn cancelled_profile_runs(
        &self,
        ids: &[i64],
    ) -> Result<Vec<ProfileRun>, sqlx::Error> {
        let sql = format!(
            "SELECT {RUN_COLUMNS} FROM profile_runs
             WHERE status = 'cancelled' AND id = ANY($1) ORDER BY id"
        );
        sqlx::query_as(&sql).bind(ids).fetch_all(&self.pool).await
    }

    /// Cancels one claimed or queued run that cannot start.
    pub async fn cancel_profile_run(
        &self,
        id: i64,
        detail: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query(
            "UPDATE profile_runs SET status = 'cancelled', detail = $2, finished_at = $3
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

    /// Runs waiting for a slot at `now`: queued and past their `run_after`.
    pub async fn profile_queue_depth(&self, now: DateTime<Utc>) -> Result<i64, sqlx::Error> {
        let (count,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM profile_runs WHERE status = 'queued' AND run_after <= $1",
        )
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    /// Runs queued for later (`run_after` after `now`).
    pub async fn profile_runs_scheduled_later(
        &self,
        now: DateTime<Utc>,
    ) -> Result<i64, sqlx::Error> {
        let (count,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM profile_runs WHERE status = 'queued' AND run_after > $1",
        )
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    /// Runs holding a slot.
    pub async fn running_profile_count(&self) -> Result<i64, sqlx::Error> {
        let (count,): (i64,) =
            sqlx::query_as("SELECT count(*) FROM profile_runs WHERE status = 'running'")
                .fetch_one(&self.pool)
                .await?;
        Ok(count)
    }

    /// Moves the first queued run that is due at `now` (not in `exclude`) to
    /// running and returns it, in this order: a static run (a new company is
    /// profiled at once); a run someone asked for (`manual`) or an announcement
    /// caused (`event`), which a person or a news item should not wait for a
    /// backlog after a restart; the other section runs; the other dynamic runs.
    /// Within a group the one due longest ago.
    pub async fn claim_profile_run(
        &self,
        now: DateTime<Utc>,
        exclude: &[i64],
    ) -> Result<Option<ProfileRun>, sqlx::Error> {
        let sql = format!(
            "UPDATE profile_runs SET status = 'running', started_at = $1
             WHERE id = (SELECT id FROM profile_runs
                         WHERE status = 'queued' AND NOT (id = ANY($2)) AND run_after <= $1
                         ORDER BY CASE
                                    WHEN kind = 'static' THEN 0
                                    WHEN trigger IN ('manual', 'event') THEN 1
                                    WHEN kind = 'section' THEN 2
                                    ELSE 3
                                  END, run_after, id
                         LIMIT 1 FOR UPDATE SKIP LOCKED)
             RETURNING {RUN_COLUMNS}"
        );
        sqlx::query_as(&sql)
            .bind(now)
            .bind(exclude)
            .fetch_optional(&self.pool)
            .await
    }

    /// Puts a claimed run back in the queue, keeping its place.
    pub async fn requeue_profile_run(&self, id: i64) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE profile_runs SET status = 'queued', started_at = queued_at
             WHERE id = $1 AND status = 'running' AND job_name IS NULL",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Puts a running run back in the queue after its Job hit a usage or rate
    /// limit: due again at `run_after`, its place and its queue time kept, the
    /// Job and token forgotten, `failure_reason` and `rate_limited_count` set.
    /// False when the run is no longer running.
    pub async fn requeue_rate_limited_profile_run(
        &self,
        id: i64,
        run_after: DateTime<Utc>,
        detail: &str,
    ) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query(
            "UPDATE profile_runs SET status = 'queued', started_at = queued_at, run_after = $2,
                    job_name = NULL, upload_token_hash = NULL, detail = $3,
                    failure_reason = 'rate_limited', rate_limited_count = rate_limited_count + 1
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

    /// Records the Job a claimed run was launched as. False when the run is no
    /// longer running (it was cancelled while its Job was created).
    pub async fn set_profile_launch(
        &self,
        id: i64,
        job_name: &str,
        upload_token_hash: &str,
        image: Option<&str>,
    ) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query(
            "UPDATE profile_runs SET job_name = $2, upload_token_hash = $3, image = $4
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

    /// The runs holding a slot.
    pub async fn running_profile_runs(&self) -> Result<Vec<ProfileRun>, sqlx::Error> {
        let sql =
            format!("SELECT {RUN_COLUMNS} FROM profile_runs WHERE status = 'running' ORDER BY id");
        sqlx::query_as(&sql).fetch_all(&self.pool).await
    }

    /// Ends a run that never launched, as failed.
    pub async fn fail_unlaunched_profile_run(
        &self,
        id: i64,
        detail: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query(
            "UPDATE profile_runs SET status = 'failed', detail = $2, finished_at = $3
             WHERE id = $1 AND status = 'running'",
        )
        .bind(id)
        .bind(detail)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0)
    }
}

impl ProfileRunEnd {
    /// The `outcome` label of `analyst_profile_runs_total`.
    pub fn outcome(self) -> &'static str {
        match self {
            ProfileRunEnd::Failed => "failed",
            ProfileRunEnd::TimedOut => "timed_out",
        }
    }
}
