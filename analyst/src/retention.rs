//! Clears kernel code 30 days after a kernel is finished.
//!
//! A kernel is finished when it becomes `rejected`, `superseded` or `spent`
//! (`kernels.closed_at`). After [`KERNEL_CODE_RETENTION`] its `source`, `wasm`
//! and the tests in `metadata` are cleared and the transcript of the run that
//! made it is deleted. An `accepted` kernel is never cleared, however old: its
//! report may still come. Everything else is kept forever: `sha256`,
//! `kernel.json` (in `metadata`), `checks`, every `prep_runs` number, the
//! decisions and the simulated trades.
//!
//! The transcript of a profile run (`profile_transcripts`) is deleted
//! [`KERNEL_CODE_RETENTION`] after the run finished; the run's numbers and
//! its facts are kept forever. So is the transcript of an order-limit run
//! (`order_limit_transcripts`, NEX-350); its numbers and its limit versions are
//! kept forever.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tracing::{debug, info, warn};

use crate::clock::Clock;
use crate::metrics;
use crate::store::Store;

/// The default time code is kept after a kernel is finished.
pub const KERNEL_CODE_RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);
/// How often the sweep runs.
pub const SWEEP_EVERY: Duration = Duration::from_secs(3600);

/// What one sweep cleared.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cleared {
    /// Kernels whose code was cleared.
    pub kernels: u64,
    /// Preparation transcripts deleted.
    pub transcripts: u64,
    /// Profile run transcripts deleted.
    pub profile_transcripts: u64,
    /// Order-limit run transcripts deleted.
    pub order_limit_transcripts: u64,
}

impl Store {
    /// Clears the code of every finished kernel whose retention period has
    /// passed at `now`, and deletes the transcripts of those kernels' runs, of
    /// runs that finished without a kernel and of profile runs that finished
    /// before the retention period. One transaction.
    pub async fn clear_expired_code(
        &self,
        now: DateTime<Utc>,
        retention: Duration,
    ) -> Result<Cleared, sqlx::Error> {
        let cutoff = now - chrono::Duration::from_std(retention).unwrap_or(chrono::Duration::MAX);
        let mut tx = self.pool.begin().await?;
        let cleared: Vec<(i64,)> = sqlx::query_as(
            "UPDATE kernels SET source = NULL, wasm = NULL, metadata = metadata - 'tests',
                    code_cleared_at = $2
             WHERE status IN ('rejected', 'superseded', 'spent')
               AND code_cleared_at IS NULL
               AND closed_at IS NOT NULL AND closed_at <= $1
             RETURNING id",
        )
        .bind(cutoff)
        .bind(now)
        .fetch_all(&mut *tx)
        .await?;
        let ids: Vec<i64> = cleared.into_iter().map(|(id,)| id).collect();
        let transcripts = sqlx::query(
            "DELETE FROM prep_transcripts t USING prep_runs r
             WHERE r.id = t.run_id
               AND ( r.kernel_id = ANY($1)
                  OR (r.kernel_id IS NULL AND r.finished_at IS NOT NULL AND r.finished_at <= $2) )",
        )
        .bind(&ids)
        .bind(cutoff)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let profile_transcripts = sqlx::query(
            "DELETE FROM profile_transcripts t USING profile_runs r
             WHERE r.id = t.run_id AND r.finished_at IS NOT NULL AND r.finished_at <= $1",
        )
        .bind(cutoff)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let order_limit_transcripts = sqlx::query(
            "DELETE FROM order_limit_transcripts t USING order_limit_runs r
             WHERE r.id = t.run_id AND r.finished_at IS NOT NULL AND r.finished_at <= $1",
        )
        .bind(cutoff)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(Cleared {
            kernels: ids.len() as u64,
            transcripts,
            profile_transcripts,
            order_limit_transcripts,
        })
    }
}

/// Runs the sweep every `every` (first at once) until `shutdown` completes. A
/// failed sweep is logged and tried again at the next tick.
pub async fn run(
    store: Store,
    clock: Arc<dyn Clock>,
    retention: Duration,
    every: Duration,
    shutdown: impl Future<Output = ()>,
) {
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let now = clock.now();
        match store.clear_expired_code(now, retention).await {
            Ok(cleared) => {
                metrics::kernel_code_cleared(cleared.kernels);
                metrics::retention_succeeded(now);
                if cleared != Cleared::default() {
                    info!(
                        kernels = cleared.kernels,
                        transcripts = cleared.transcripts,
                        profile_transcripts = cleared.profile_transcripts,
                        order_limit_transcripts = cleared.order_limit_transcripts,
                        ?retention,
                        "kernel code cleared"
                    );
                } else {
                    debug!("no kernel code to clear");
                }
            }
            Err(error) => warn!(%error, "the kernel code retention sweep failed"),
        }
        tokio::select! {
            () = &mut shutdown => return,
            () = tokio::time::sleep(every) => {}
        }
    }
}
