//! The one shared pause of every Claude Job (NEX-335).
//!
//! The preparation, test run and profile Jobs all run Claude Code on the same
//! subscription. When one of them ends on a usage or rate limit, starting more
//! only burns runs against the limit, so the three schedulers consult
//! [`ClaudePause`] before they launch anything:
//!
//! * While paused (`paused_until` in the future) no new Job starts. Jobs
//!   already running are left alone.
//! * When the pause ends one Job, the probe, is let through. A Job that ends
//!   for a reason other than a limit and got a result (a kernel, profile
//!   facts) resumes normal running and resets the backoff; a rate-limited end
//!   pauses again with the next step.
//! * Preparations go first. The probe goes to the most urgent waiting Job: a
//!   due preparation, then a test run, then an order-limit run, then a
//!   profile. A profile or an order-limit run never starts while a preparation
//!   is waiting to start, paused or not; an order-limit run never starts while
//!   a test run is queued, and a profile never while an order-limit run is; a
//!   test run waits for a preparation while recovering.
//! * Only the probe escalates the backoff. A Job that started before the
//!   current pause began and ends rate-limited is put back but takes no step.
//!
//! The state is one row of `claude_pause`, so a restart during a pause does not
//! start a burst of Jobs.

use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use sqlx::FromRow;
use tracing::info;

use crate::clock::Clock;
use crate::config::Config;
use crate::metrics;
use crate::store::Store;

/// A reported reset time further away than this is clamped to it.
pub const RESET_CAP: Duration = Duration::days(7);
/// A probe that has not reported in this long no longer holds the probe slot.
pub const PROBE_STALE: Duration = Duration::hours(2);

/// How much earlier than the probe claim a run may be stamped and still count as the probe.
pub const PROBE_CLAIM_SLACK: Duration = Duration::seconds(30);
const MAX_STEP: i32 = 16;

/// Which kind of Claude Job asks to start or ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    /// A live kernel preparation.
    Preparation,
    /// A test run's preparation.
    Test,
    /// A company profile run.
    Profile,
    /// An order-limit run (NEX-350): after due preparations and test runs,
    /// before profiles.
    OrderLimits,
}

impl JobKind {
    /// The `kind` label of the metrics.
    pub fn as_str(self) -> &'static str {
        match self {
            JobKind::Preparation => "preparation",
            JobKind::Test => "test",
            JobKind::Profile => "profile",
            JobKind::OrderLimits => "order_limits",
        }
    }
}

/// The pause settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PauseSettings {
    /// The first pause when no reset time is reported.
    pub pause: Duration,
    /// The longest backoff pause.
    pub pause_max: Duration,
    /// A preparation that cannot finish this long before its report is not
    /// started, so it does not count as due.
    pub prep_min_lead: Duration,
}

impl PauseSettings {
    /// The settings in `config`.
    pub fn from_config(config: &Config) -> PauseSettings {
        let secs = |d: std::time::Duration| Duration::from_std(d).unwrap_or(Duration::MAX);
        PauseSettings {
            pause: secs(config.rate_limit_pause),
            pause_max: secs(config.rate_limit_pause_max),
            prep_min_lead: secs(config.prep_min_lead),
        }
    }
}

/// Whether a Job may start now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// Start it.
    Admitted,
    /// Paused until the instant.
    Paused(DateTime<Utc>),
    /// A preparation is waiting to start: it goes first.
    PreparationFirst,
    /// A test run is queued: it goes before an order-limit run (always) and
    /// before a profile (while recovering).
    TestFirst,
    /// Recovering, and the probe Job is still running.
    ProbeInFlight,
    /// An order-limit run is queued: it goes before a profile.
    OrderLimitsFirst,
}

impl Admission {
    /// Whether the Job may start.
    pub fn admitted(self) -> bool {
        self == Admission::Admitted
    }
}

/// The stored state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromRow)]
pub struct PauseState {
    /// Consecutive pauses without a Job that got past the limit.
    pub step: i32,
    /// When the current pause began.
    pub paused_at: Option<DateTime<Utc>>,
    /// No Job starts before this instant.
    pub paused_until: Option<DateTime<Utc>>,
    /// When the probe was admitted.
    pub probe_started_at: Option<DateTime<Utc>>,
}

/// The shared pause of the analyst's Claude Jobs.
pub struct ClaudePause {
    store: Store,
    clock: Arc<dyn Clock>,
    settings: PauseSettings,
    announced_end: Mutex<Option<DateTime<Utc>>>,
}

impl ClaudePause {
    /// A pause over the analyst's database.
    pub fn new(store: Store, clock: Arc<dyn Clock>, settings: PauseSettings) -> ClaudePause {
        ClaudePause {
            store,
            clock,
            settings,
            announced_end: Mutex::new(None),
        }
    }

    /// The stored state.
    pub async fn state(&self) -> Result<PauseState, sqlx::Error> {
        sqlx::query_as(
            "SELECT step, paused_at, paused_until, probe_started_at FROM claude_pause WHERE id = 1",
        )
        .fetch_one(&self.store.pool)
        .await
    }

    async fn preparation_waiting(&self, now: DateTime<Utc>) -> Result<bool, sqlx::Error> {
        let (count,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM report_targets
             WHERE status = 'waiting'
               AND prep_due_at <= $1
               AND (retry_after IS NULL OR retry_after <= $1)
               AND expected_at - $1 >= make_interval(secs => $2)",
        )
        .bind(now)
        .bind(self.settings.prep_min_lead.num_seconds() as f64)
        .fetch_one(&self.store.pool)
        .await?;
        Ok(count > 0)
    }

    async fn order_limits_queued(&self, now: DateTime<Utc>) -> Result<bool, sqlx::Error> {
        let (count,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM order_limit_runs WHERE status = 'queued' AND run_after <= $1",
        )
        .bind(now)
        .fetch_one(&self.store.pool)
        .await?;
        Ok(count > 0)
    }

    async fn test_queued(&self) -> Result<bool, sqlx::Error> {
        let (count,): (i64,) =
            sqlx::query_as("SELECT count(*) FROM test_runs WHERE status = 'queued'")
                .fetch_one(&self.store.pool)
                .await?;
        Ok(count > 0)
    }

    /// When the pause ends, if one is running now.
    pub async fn paused_until(&self) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
        let now = self.clock.now();
        Ok(self
            .state()
            .await?
            .paused_until
            .filter(|until| now < *until))
    }

    /// Asks to start a Job of `kind`. Without a pause it always says yes. After
    /// a pause it says yes once, to the probe, until that Job ends. A caller
    /// that is admitted and then does not start a Job must call
    /// [`ClaudePause::release`].
    pub async fn admit(&self, kind: JobKind) -> Result<Admission, sqlx::Error> {
        let now = self.clock.now();
        let state = self.state().await?;
        if let Some(until) = state.paused_until.filter(|until| now < *until) {
            return Ok(Admission::Paused(until));
        }
        if matches!(kind, JobKind::Profile | JobKind::OrderLimits)
            && self.preparation_waiting(now).await?
        {
            return Ok(Admission::PreparationFirst);
        }
        if kind == JobKind::OrderLimits && self.test_queued().await? {
            return Ok(Admission::TestFirst);
        }
        if kind == JobKind::Profile && self.order_limits_queued(now).await? {
            return Ok(Admission::OrderLimitsFirst);
        }
        if state.step == 0 {
            return Ok(Admission::Admitted);
        }
        if kind != JobKind::Preparation && self.preparation_waiting(now).await? {
            return Ok(Admission::PreparationFirst);
        }
        if kind == JobKind::Profile && self.test_queued().await? {
            return Ok(Admission::TestFirst);
        }
        let claimed = sqlx::query(
            "UPDATE claude_pause SET probe_started_at = $1, updated_at = $1
             WHERE id = 1 AND step > 0 AND (probe_started_at IS NULL OR probe_started_at <= $2)",
        )
        .bind(now)
        .bind(now - PROBE_STALE)
        .execute(&self.store.pool)
        .await?
        .rows_affected();
        if claimed == 0 {
            return Ok(Admission::ProbeInFlight);
        }
        info!(
            kind = kind.as_str(),
            "the Claude pause is over: one Job is started as a probe"
        );
        Ok(Admission::Admitted)
    }

    /// Gives the probe slot back: the admitted Job did not start, or it ended
    /// without telling whether the limit is over.
    pub async fn release(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE claude_pause SET probe_started_at = NULL, updated_at = $1
             WHERE id = 1 AND probe_started_at IS NOT NULL",
        )
        .bind(self.clock.now())
        .execute(&self.store.pool)
        .await?;
        Ok(())
    }

    /// Gives the probe slot back when a run ends without telling whether the
    /// limit is over, but only if that run could be the probe: one that
    /// started before the probe was claimed (a Job that outlived the pause)
    /// leaves the slot alone.
    pub async fn release_run(&self, started_at: DateTime<Utc>) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE claude_pause SET probe_started_at = NULL, updated_at = $1
             WHERE id = 1 AND probe_started_at IS NOT NULL AND probe_started_at <= $2",
        )
        .bind(self.clock.now())
        .bind(started_at + PROBE_CLAIM_SLACK)
        .execute(&self.store.pool)
        .await?;
        Ok(())
    }

    /// A Job got a result (a kernel or profile facts), so Claude is available:
    /// ends the recovery and resets the backoff. Ignored while a pause is
    /// running, which a Job that started before the limit does not end.
    pub async fn resolved(&self) -> Result<(), sqlx::Error> {
        let now = self.clock.now();
        let reset = sqlx::query(
            "UPDATE claude_pause SET step = 0, paused_until = NULL, probe_started_at = NULL,
                    paused_at = NULL, reason = NULL, updated_at = $1
             WHERE id = 1 AND step > 0 AND (paused_until IS NULL OR paused_until <= $1)",
        )
        .bind(now)
        .execute(&self.store.pool)
        .await?
        .rows_affected();
        if reset > 0 {
            info!("a Claude Job ran without hitting the limit: Jobs run normally again");
            self.publish().await?;
        }
        Ok(())
    }

    /// A Job of `kind` ended on a usage or rate limit; `resets_at` is the
    /// instant Claude Code reported for the reset, if any. Returns when the pause
    /// ends, which is when the run goes back in the queue. A limit hit while a
    /// pause is already running (a Job that started before it) keeps the
    /// pause, extended to a later reported reset, and does not take a step.
    pub async fn rate_limited(
        &self,
        kind: JobKind,
        run_id: i64,
        started_at: DateTime<Utc>,
        resets_at: Option<DateTime<Utc>>,
    ) -> Result<DateTime<Utc>, sqlx::Error> {
        let now = self.clock.now();
        metrics::rate_limited_run(kind.as_str());
        let reported = resets_at
            .filter(|at| *at > now)
            .map(|at| at.min(now + RESET_CAP));
        let mut tx = self.store.pool.begin().await?;
        let state: PauseState = sqlx::query_as(
            "SELECT step, paused_at, paused_until, probe_started_at FROM claude_pause WHERE id = 1 FOR UPDATE",
        )
        .fetch_one(&mut *tx)
        .await?;
        let before_pause = state.paused_at.is_some_and(|at| started_at < at);
        let running = state.paused_until.filter(|until| now < *until);
        let (step, until, started) = match (running, state.paused_until) {
            (Some(current), _) => (state.step, current.max(reported.unwrap_or(current)), false),
            (None, Some(last)) if before_pause => (
                state.step,
                reported.map_or(last.max(now), |at| at.max(last)),
                false,
            ),
            _ => {
                let step = (state.step + 1).min(MAX_STEP);
                (
                    step,
                    reported.unwrap_or_else(|| now + self.backoff(step)),
                    true,
                )
            }
        };
        sqlx::query(
            "UPDATE claude_pause SET step = $1, paused_until = $2,
                    paused_at = CASE WHEN $5 THEN $4 ELSE paused_at END,
                    probe_started_at = CASE WHEN $5 THEN NULL ELSE probe_started_at END,
                    reason = $3, updated_at = $4
             WHERE id = 1",
        )
        .bind(step)
        .bind(until)
        .bind(format!("{} run {run_id}", kind.as_str()))
        .bind(now)
        .bind(started)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        if started {
            metrics::claude_pause_started();
            info!(
                kind = kind.as_str(),
                run_id,
                step,
                until = %until,
                reported_reset = reported.is_some(),
                "Claude usage limit: no new Claude Job starts until the pause ends"
            );
        }
        self.publish().await?;
        Ok(until)
    }

    /// The backoff of `step` (from 1): the first pause, doubled for every step
    /// after it, at most the longest.
    pub fn backoff(&self, step: i32) -> Duration {
        let doublings = u32::try_from(step.saturating_sub(1).clamp(0, MAX_STEP)).unwrap_or(0);
        let factor = 1i32.checked_shl(doublings).unwrap_or(i32::MAX);
        self.settings
            .pause
            .checked_mul(factor)
            .map_or(self.settings.pause_max, |pause| {
                pause.min(self.settings.pause_max)
            })
    }

    /// Publishes the pause metrics and logs the end of a pause once. Called on
    /// every scheduler pass, so the gauges also follow the clock.
    pub async fn publish(&self) -> Result<(), sqlx::Error> {
        let now = self.clock.now();
        let state = self.state().await?;
        let paused_until = state.paused_until.filter(|until| now < *until);
        metrics::claude_pause(
            paused_until.is_some(),
            state.paused_until.map_or(0.0, |at| at.timestamp() as f64),
        );
        if let (Some(until), None) = (state.paused_until, paused_until) {
            let mut announced = self
                .announced_end
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.step > 0 && *announced != Some(until) {
                *announced = Some(until);
                info!(until = %until, step = state.step, "the Claude pause ended: one probe Job starts next, preparations first");
            }
        }
        Ok(())
    }
}
