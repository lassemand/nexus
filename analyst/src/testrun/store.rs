//! The database side of test runs: `test_runs`, `test_decisions`,
//! `test_trades` and `test_observations`, and the preparation run and kernel a
//! test run owns. Nothing here touches `report_targets`, `decisions` or
//! `sim_trades`.

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sqlx::types::Json;

use crate::store::{write_record, ClosedRun, KernelRow, NewKernel, Note, RunRecord, Store};
use crate::testrun::sim::SimTrade;
use crate::testrun::urls::WebCall;
use crate::verdict::{KernelDriver, KernelMetric};

/// Serialises the check-and-insert of a new test run.
const START_LOCK: i64 = 314;

/// Where a test run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestStatus {
    /// Waiting for its preparation to start.
    Queued,
    /// The prep Job is writing the kernel.
    Preparing,
    /// The kernel it uploaded was rejected.
    Rejected,
    /// It could not finish; `error` says why.
    Failed,
    /// The kernel is accepted and runs on the report.
    Deciding,
    /// The decision is made; the trade is simulated from bars.
    Simulating,
    /// Everything finished.
    Done,
}

impl TestStatus {
    /// The stored value.
    pub fn as_str(self) -> &'static str {
        match self {
            TestStatus::Queued => "queued",
            TestStatus::Preparing => "preparing",
            TestStatus::Rejected => "rejected",
            TestStatus::Failed => "failed",
            TestStatus::Deciding => "deciding",
            TestStatus::Simulating => "simulating",
            TestStatus::Done => "done",
        }
    }

    /// True while the run still has work to do.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            TestStatus::Queued
                | TestStatus::Preparing
                | TestStatus::Deciding
                | TestStatus::Simulating
        )
    }
}

/// A test run to create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTestRun {
    /// The company's ticker.
    pub ticker: String,
    /// The company's exchange.
    pub exchange_mic: String,
    /// MFN's news id of the replayed report.
    pub news_id: String,
    /// The language of that release.
    pub lang: String,
    /// `interim` or `annual`.
    pub report_kind: String,
    /// The report's fiscal period, when known.
    pub fiscal_period: Option<String>,
    /// The report's title, when known.
    pub title: Option<String>,
    /// When the report was published.
    pub published_at: DateTime<Utc>,
    /// `published_at` minus `PREP_LEAD`.
    pub cutoff: DateTime<Utc>,
    /// When the run was requested.
    pub created_at: DateTime<Utc>,
    /// The analyst's [`KERNEL_INPUT_VERSION`] when the run was requested.
    ///
    /// [`KERNEL_INPUT_VERSION`]: crate::kernel_input::KERNEL_INPUT_VERSION
    pub input_version: i32,
}

/// What asking for a test run did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    /// The run was queued.
    Queued(i64),
    /// Too many runs are active; this is the oldest of them.
    Busy(i64),
}

/// A stored test run.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct TestRun {
    /// The run's id.
    pub id: i64,
    /// The company's ticker.
    pub ticker: String,
    /// The company's exchange.
    pub exchange_mic: String,
    /// A [`TestStatus`] as stored.
    pub status: String,
    /// MFN's news id of the replayed report.
    pub news_id: String,
    /// The language of that release.
    pub lang: String,
    /// `interim` or `annual`.
    pub report_kind: String,
    /// The report's fiscal period.
    pub fiscal_period: Option<String>,
    /// The report's title, when known.
    pub title: Option<String>,
    /// When the report was published.
    pub published_at: DateTime<Utc>,
    /// Nothing published after this may be used.
    pub cutoff: DateTime<Utc>,
    /// The agent kept web access: its expectations may contain look-ahead.
    pub web_allowed: bool,
    /// Every web call of the run.
    pub web_urls: Json<Vec<WebCall>>,
    /// The web calls dated after the cutoff.
    pub lookahead_flags: Json<Vec<WebCall>>,
    /// Why the run did not finish.
    pub error: Option<String>,
    /// The kernel the preparation produced.
    pub kernel_id: Option<i64>,
    /// When it was queued.
    pub created_at: DateTime<Utc>,
    /// When its preparation started.
    pub preparing_at: Option<DateTime<Utc>>,
    /// When the kernel was accepted.
    pub deciding_at: Option<DateTime<Utc>>,
    /// When the decision was made.
    pub simulating_at: Option<DateTime<Utc>>,
    /// When it ended.
    pub finished_at: Option<DateTime<Utc>>,
    /// Its kernel's agent definition, once a kernel was uploaded; `None`
    /// before, and for runs from before NEX-365.
    pub agent_version: Option<String>,
    /// The kernel input version it runs under (its decision's, once decided);
    /// `None` for runs from before NEX-365.
    pub input_version: Option<i32>,
}

impl TestRun {
    /// The model version, as the dashboards show it.
    pub fn model_version(&self) -> String {
        crate::kernel_input::model_version(self.agent_version.as_deref(), self.input_version)
    }

    /// The status, parsed; `None` for a value the code does not know.
    pub fn status(&self) -> Option<TestStatus> {
        [
            TestStatus::Queued,
            TestStatus::Preparing,
            TestStatus::Rejected,
            TestStatus::Failed,
            TestStatus::Deciding,
            TestStatus::Simulating,
            TestStatus::Done,
        ]
        .into_iter()
        .find(|status| status.as_str() == self.status)
    }
}

const TEST_RUN_COLUMNS: &str = "id, ticker, exchange_mic, status, news_id, lang, report_kind, \
     fiscal_period, title, published_at, cutoff, web_allowed, web_urls, lookahead_flags, error, \
     kernel_id, created_at, preparing_at, deciding_at, simulating_at, finished_at, agent_version, \
     input_version";

/// A test decision to store.
#[derive(Debug, Clone, PartialEq)]
pub struct NewTestDecision {
    /// The test run.
    pub test_run_id: i64,
    /// The kernel that ran.
    pub kernel_id: Option<i64>,
    /// `buy`, `no_buy`, `abstain` or `kernel_error`.
    pub decision: String,
    /// Why, in a sentence.
    pub reason: Option<String>,
    /// The kernel's metrics.
    pub metrics: Vec<KernelMetric>,
    /// The metrics that drove the decision.
    pub drivers: Vec<KernelDriver>,
    /// Microseconds the kernel took.
    pub kernel_micros: Option<i64>,
    /// The error kind of a kernel error.
    pub error: Option<String>,
    /// When it was decided.
    pub decided_at: DateTime<Utc>,
    /// The kernel input version the kernel ran on.
    pub input_version: i32,
}

/// A stored test decision.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct TestDecision {
    /// The test run.
    pub test_run_id: i64,
    /// The kernel that ran.
    pub kernel_id: Option<i64>,
    /// `buy`, `no_buy`, `abstain` or `kernel_error`.
    pub decision: String,
    /// Why.
    pub reason: Option<String>,
    /// The kernel's metrics.
    pub metrics: Json<Vec<KernelMetric>>,
    /// The metrics that drove the decision.
    pub drivers: Json<Vec<KernelDriver>>,
    /// Microseconds the kernel took.
    pub kernel_micros: Option<i64>,
    /// The error kind of a kernel error.
    pub error: Option<String>,
    /// When it was decided.
    pub decided_at: DateTime<Utc>,
    /// The kernel input version the kernel ran on; `None` before NEX-365.
    pub input_version: Option<i32>,
}

/// A stored test trade.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct TestTrade {
    /// The trade's id.
    pub id: i64,
    /// The test run.
    pub test_run_id: i64,
    /// The decision it simulates.
    pub decision: String,
    /// How it ended.
    pub status: String,
    /// `trade` or `bid_ask`.
    pub price_kind: Option<String>,
    /// When the entry was planned.
    pub entry_planned_at: Option<DateTime<Utc>>,
    /// The bar the entry price comes from.
    pub entry_at: Option<DateTime<Utc>>,
    /// The entry price.
    pub entry_price: Option<Decimal>,
    /// When the exit was planned.
    pub exit_planned_at: Option<DateTime<Utc>>,
    /// The bar the exit price comes from.
    pub exit_at: Option<DateTime<Utc>>,
    /// The exit price.
    pub exit_price: Option<Decimal>,
    /// `exit - entry`.
    pub pnl_per_share: Option<Decimal>,
    /// `(exit - entry) / entry * 100`.
    pub pnl_pct: Option<Decimal>,
    /// Why there is no result.
    pub detail: Option<String>,
    /// When it was stored.
    pub created_at: DateTime<Utc>,
}

/// A stored test observation.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct TestObservation {
    /// The horizon's label.
    pub horizon: String,
    /// When it was to be taken.
    pub planned_at: Option<DateTime<Utc>>,
    /// The bar the price comes from.
    pub observed_at: Option<DateTime<Utc>>,
    /// The low (bid low) of the minute.
    pub price: Option<Decimal>,
    /// The result against the entry.
    pub pnl_pct: Option<Decimal>,
    /// `observed`, `no_bar` or `beyond_close`.
    pub status: String,
}

impl Store {
    /// Queues a test run unless `max_active` runs are already active. Two
    /// requests at once cannot both pass the check.
    pub async fn start_test_run(
        &self,
        new: &NewTestRun,
        max_active: i64,
    ) -> Result<Started, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(START_LOCK)
            .execute(&mut *tx)
            .await?;
        let active: Vec<(i64,)> = sqlx::query_as(
            "SELECT id FROM test_runs
             WHERE status IN ('queued', 'preparing', 'deciding', 'simulating')
             ORDER BY id",
        )
        .fetch_all(&mut *tx)
        .await?;
        if i64::try_from(active.len()).unwrap_or(i64::MAX) >= max_active.max(1) {
            tx.rollback().await?;
            return Ok(Started::Busy(active.first().map_or(0, |(id,)| *id)));
        }
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO test_runs (ticker, exchange_mic, news_id, lang, report_kind, fiscal_period,
                                    published_at, cutoff, created_at, title, input_version)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
             RETURNING id",
        )
        .bind(&new.ticker)
        .bind(&new.exchange_mic)
        .bind(&new.news_id)
        .bind(&new.lang)
        .bind(&new.report_kind)
        .bind(&new.fiscal_period)
        .bind(new.published_at)
        .bind(new.cutoff)
        .bind(new.created_at)
        .bind(&new.title)
        .bind(new.input_version)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Started::Queued(id))
    }

    /// One test run.
    pub async fn test_run(&self, id: i64) -> Result<Option<TestRun>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {TEST_RUN_COLUMNS} FROM test_runs WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
    }

    /// The `limit` latest test runs, newest first; only those of
    /// `model_version` (as [`TestRun::model_version`] shows it) when given.
    pub async fn recent_test_runs(
        &self,
        limit: i64,
        model_version: Option<&str>,
    ) -> Result<Vec<TestRun>, sqlx::Error> {
        let version = crate::kernel_input::model_version_sql("test_runs");
        sqlx::query_as(&format!(
            "SELECT {TEST_RUN_COLUMNS} FROM test_runs
             WHERE $2::text IS NULL OR {version} = $2
             ORDER BY id DESC LIMIT $1"
        ))
        .bind(limit)
        .bind(model_version)
        .fetch_all(&self.pool)
        .await
    }

    /// The test runs in `status`, oldest first.
    pub async fn test_runs_in(&self, status: TestStatus) -> Result<Vec<TestRun>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {TEST_RUN_COLUMNS} FROM test_runs WHERE status = $1 ORDER BY id"
        ))
        .bind(status.as_str())
        .fetch_all(&self.pool)
        .await
    }

    /// The test run a preparation run belongs to, when it belongs to one.
    pub async fn test_run_of_prep_run(&self, run_id: i64) -> Result<Option<i64>, sqlx::Error> {
        let row: Option<(Option<i64>,)> =
            sqlx::query_as("SELECT test_run_id FROM prep_runs WHERE id = $1")
                .bind(run_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(id,)| id))
    }

    /// Moves a queued test run to `preparing` and opens its preparation run.
    /// `None` when it is no longer queued.
    pub async fn start_test_preparation(
        &self,
        test_run_id: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<i64>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let started: Option<(DateTime<Utc>,)> = sqlx::query_as(
            "UPDATE test_runs SET status = 'preparing', preparing_at = $2
             WHERE id = $1 AND status = 'queued'
             RETURNING published_at",
        )
        .bind(test_run_id)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((published_at,)) = started else {
            return Ok(None);
        };
        let (run_id,): (i64,) = sqlx::query_as(
            "INSERT INTO prep_runs (test_run_id, started_at, attempt, prepared_for_at)
             VALUES ($1, $2, 1, $3) RETURNING id",
        )
        .bind(test_run_id)
        .bind(now)
        .bind(published_at)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(run_id))
    }

    /// Ends an active test run as `status` (`failed` or `rejected`) with
    /// `error`. False when it had already ended.
    pub async fn end_test_run(
        &self,
        test_run_id: i64,
        status: TestStatus,
        error: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let ended = sqlx::query(
            "UPDATE test_runs SET status = $2, error = $3, finished_at = $4
             WHERE id = $1 AND status IN ('queued', 'preparing', 'deciding', 'simulating')",
        )
        .bind(test_run_id)
        .bind(status.as_str())
        .bind(error)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(ended > 0)
    }

    /// Closes the running preparation run of a test run with `outcome`, stores
    /// what is known of it and, when it uploaded one, its kernel, in one
    /// transaction. An accepted test kernel is stored `spent` (never as a
    /// target's accepted kernel) and a rejected one `rejected`. `None`, and
    /// nothing stored, when the run is not running.
    pub async fn close_test_prep_run(
        &self,
        run_id: i64,
        outcome: &str,
        detail: Option<&str>,
        now: DateTime<Utc>,
        record: &RunRecord,
        kernel: Option<&NewKernel>,
    ) -> Result<Option<ClosedRun>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let closed: Option<(Option<String>, Option<i64>)> = sqlx::query_as(
            "UPDATE prep_runs SET outcome = $2, detail = $3, finished_at = $4
             WHERE id = $1 AND outcome = 'running' AND test_run_id IS NOT NULL
             RETURNING image, test_run_id",
        )
        .bind(run_id)
        .bind(outcome)
        .bind(detail)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((image, Some(test_run_id))) = closed else {
            tx.rollback().await?;
            return Ok(None);
        };
        let kernel_row = match kernel {
            Some(kernel) => {
                let row: KernelRow = sqlx::query_as(
                    "INSERT INTO kernels (test_run_id, version, source, wasm, sha256, metadata, status,
                                          rejection_reason, created_at, agent_version)
                     VALUES ($1, 1, $2, $3, $4, $5, $6, $7, $8, $9)
                     RETURNING id, version",
                )
                .bind(test_run_id)
                .bind(&kernel.source)
                .bind(&kernel.wasm)
                .bind(&kernel.sha256)
                .bind(&kernel.metadata)
                .bind(if kernel.accepted { "spent" } else { "rejected" })
                .bind(&kernel.rejection_reason)
                .bind(kernel.created_at)
                .bind(&kernel.agent_version)
                .fetch_one(&mut *tx)
                .await?;
                sqlx::query("UPDATE test_runs SET agent_version = $2 WHERE id = $1")
                    .bind(test_run_id)
                    .bind(&kernel.agent_version)
                    .execute(&mut *tx)
                    .await?;
                Some(row)
            }
            None => None,
        };
        write_record(&mut tx, run_id, record, kernel_row.map(|row| row.id), now).await?;
        tx.commit().await?;
        Ok(Some(ClosedRun {
            image,
            kernel: kernel_row,
        }))
    }

    /// Stores the web calls of a test run and the ones flagged.
    pub async fn set_web_calls(
        &self,
        test_run_id: i64,
        calls: &[WebCall],
    ) -> Result<(), sqlx::Error> {
        let flagged: Vec<&WebCall> = calls.iter().filter(|call| call.flagged).collect();
        sqlx::query("UPDATE test_runs SET web_urls = $2, lookahead_flags = $3 WHERE id = $1")
            .bind(test_run_id)
            .bind(Json(calls))
            .bind(Json(flagged))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Moves a preparing test run to `deciding` with its accepted kernel.
    pub async fn begin_deciding(
        &self,
        test_run_id: i64,
        kernel_id: i64,
        now: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let moved = sqlx::query(
            "UPDATE test_runs SET status = 'deciding', kernel_id = $2, deciding_at = $3
             WHERE id = $1 AND status = 'preparing'",
        )
        .bind(test_run_id)
        .bind(kernel_id)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(moved > 0)
    }

    /// What a test run's kernel declared (`kernel.json`, as stored in the
    /// kernel's metadata) and the failures of its acceptance, when it got that far.
    pub async fn test_kernel_info(
        &self,
        test_run_id: i64,
    ) -> Result<Option<(serde_json::Value, Option<String>, Option<serde_json::Value>)>, sqlx::Error>
    {
        sqlx::query_as(
            "SELECT k.metadata, k.rejection_reason, p.checks
             FROM kernels k
             LEFT JOIN prep_runs p ON p.kernel_id = k.id
             WHERE k.test_run_id = $1",
        )
        .bind(test_run_id)
        .fetch_optional(&self.pool)
        .await
    }

    /// The WASM of a test run's kernel, unless its code was already cleared.
    pub async fn test_kernel_wasm(
        &self,
        test_run_id: i64,
    ) -> Result<Option<(i64, Vec<u8>)>, sqlx::Error> {
        let row: Option<(i64, Option<Vec<u8>>)> =
            sqlx::query_as("SELECT id, wasm FROM kernels WHERE test_run_id = $1")
                .bind(test_run_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.and_then(|(id, wasm)| wasm.map(|wasm| (id, wasm))))
    }

    /// Stores the decision and moves a deciding run to `simulating`.
    pub async fn record_test_decision(
        &self,
        new: &NewTestDecision,
        now: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO test_decisions (test_run_id, kernel_id, decision, reason, metrics, drivers,
                                         kernel_micros, error, decided_at, input_version)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (test_run_id) DO NOTHING",
        )
        .bind(new.test_run_id)
        .bind(new.kernel_id)
        .bind(&new.decision)
        .bind(&new.reason)
        .bind(Json(&new.metrics))
        .bind(Json(&new.drivers))
        .bind(new.kernel_micros)
        .bind(&new.error)
        .bind(new.decided_at)
        .bind(new.input_version)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE test_runs SET status = 'simulating', simulating_at = $2, input_version = $3
             WHERE id = $1 AND status = 'deciding'",
        )
        .bind(new.test_run_id)
        .bind(now)
        .bind(new.input_version)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// The stored decision of a test run.
    pub async fn test_decision(
        &self,
        test_run_id: i64,
    ) -> Result<Option<TestDecision>, sqlx::Error> {
        sqlx::query_as(
            "SELECT test_run_id, kernel_id, decision, reason, metrics, drivers, kernel_micros, error,
                    decided_at, input_version
             FROM test_decisions WHERE test_run_id = $1",
        )
        .bind(test_run_id)
        .fetch_optional(&self.pool)
        .await
    }

    /// Stores the simulated trade with its observations and finishes a
    /// simulating run, in one transaction.
    pub async fn record_test_trade(
        &self,
        test_run_id: i64,
        decision: &str,
        trade: &SimTrade,
        now: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let inserted: Option<(i64,)> = sqlx::query_as(
            "INSERT INTO test_trades (test_run_id, decision, status, price_kind, entry_planned_at,
                                      entry_at, entry_price, exit_planned_at, exit_at, exit_price,
                                      pnl_per_share, pnl_pct, detail, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
             ON CONFLICT (test_run_id) DO NOTHING
             RETURNING id",
        )
        .bind(test_run_id)
        .bind(decision)
        .bind(trade.outcome.as_str())
        .bind(trade.price_kind.map(|kind| kind.as_str()))
        .bind(trade.entry_planned_at)
        .bind(trade.entry.map(|fill| fill.at))
        .bind(trade.entry.map(|fill| fill.price))
        .bind(trade.exit_planned_at)
        .bind(trade.exit.map(|fill| fill.at))
        .bind(trade.exit.map(|fill| fill.price))
        .bind(trade.pnl_per_share)
        .bind(trade.pnl_pct)
        .bind(&trade.detail)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((trade_id,)) = inserted {
            for observation in &trade.observations {
                sqlx::query(
                    "INSERT INTO test_observations (trade_id, horizon, planned_at, observed_at, price,
                                                    pnl_pct, status)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)",
                )
                .bind(trade_id)
                .bind(&observation.horizon)
                .bind(observation.planned_at)
                .bind(observation.observed_at)
                .bind(observation.price)
                .bind(observation.pnl_pct)
                .bind(observation.outcome.as_str())
                .execute(&mut *tx)
                .await?;
            }
        }
        sqlx::query(
            "UPDATE test_runs SET status = 'done', finished_at = $2
             WHERE id = $1 AND status = 'simulating'",
        )
        .bind(test_run_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Finishes a simulating run that has no trade to simulate (the kernel
    /// failed).
    pub async fn finish_test_run_without_trade(
        &self,
        test_run_id: i64,
        now: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE test_runs SET status = 'done', finished_at = $2
             WHERE id = $1 AND status = 'simulating'",
        )
        .bind(test_run_id)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The stored trade of a test run.
    pub async fn test_trade(&self, test_run_id: i64) -> Result<Option<TestTrade>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, test_run_id, decision, status, price_kind, entry_planned_at, entry_at,
                    entry_price, exit_planned_at, exit_at, exit_price, pnl_per_share, pnl_pct, detail,
                    created_at
             FROM test_trades WHERE test_run_id = $1",
        )
        .bind(test_run_id)
        .fetch_optional(&self.pool)
        .await
    }

    /// The observations of a test trade, in horizon order of storage.
    pub async fn test_observations(
        &self,
        trade_id: i64,
    ) -> Result<Vec<TestObservation>, sqlx::Error> {
        sqlx::query_as(
            "SELECT horizon, planned_at, observed_at, price, pnl_pct, status
             FROM test_observations WHERE trade_id = $1 ORDER BY id",
        )
        .bind(trade_id)
        .fetch_all(&self.pool)
        .await
    }

    /// The notes a test run's preparation may see: only those received before
    /// the cutoff, for its fiscal period, or without a period when they
    /// arrived after `since` (the previous report).
    pub async fn notes_before(
        &self,
        ticker: &str,
        exchange_mic: &str,
        fiscal_period: Option<&str>,
        cutoff: DateTime<Utc>,
        since: Option<DateTime<Utc>>,
    ) -> Result<Vec<Note>, sqlx::Error> {
        sqlx::query_as(
            "SELECT n.id, n.ticker, n.exchange_mic, n.fiscal_period, n.text, n.author, n.created_at,
                    n.received_at
             FROM notes n
             WHERE n.ticker = $1 AND n.exchange_mic = $2 AND n.received_at < $4
               AND ( ($3::text IS NOT NULL AND n.fiscal_period = $3)
                  OR (n.fiscal_period IS NULL
                      AND n.received_at >= COALESCE($5, '-infinity'::timestamptz)) )
             ORDER BY n.received_at, n.id",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(fiscal_period)
        .bind(cutoff)
        .bind(since)
        .fetch_all(&self.pool)
        .await
    }
}
