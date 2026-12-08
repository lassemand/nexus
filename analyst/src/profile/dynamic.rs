//! The scheduled refresh of the dynamic profile: every company is refreshed
//! once per `PROFILE_DYNAMIC_INTERVAL`, at its own phase inside the interval
//! ([`super::phase`]), so the runs spread over the interval and the day.
//!
//! The planner only queues. A pass (every minute) gives each registered company
//! without a phase one, then looks at each company that has a successful static
//! profile:
//!
//! * **its first run** follows the static profile: at the company's next slot,
//!   or when that slot is more than [`FIRST_RUN_HORIZON`] away, [`FIRST_RUN_DELAY`]
//!   after the static profile (the daily window does not apply to it). A first
//!   run that is already overdue by more than [`TOLERANCE`] (the feature was just
//!   turned on, or the analyst was down) is a missed slot, below;
//! * **a due slot** is the company's newest slot after its last scheduled run
//!   (and after its static profile). Within [`TOLERANCE`] of the slot it is
//!   queued at once; the scheduler then starts it when a slot is free, never
//!   above `PROFILE_MAX_CONCURRENT`;
//! * **a missed slot** (older than [`TOLERANCE`]: the analyst was down) is run
//!   once, and the missed companies are queued in schedule order with
//!   `run_after` times spread over `catchup_spread`, inside the daily window,
//!   so they never start at once. The spread is counted in window time: hours
//!   outside the window do not count, and what does not fit in a day's window
//!   carries over to the next. The times are stored with the runs, so a restart
//!   neither forgets nor repeats them;
//! * **a manual run** (`POST /profiles/<ticker>/<mic>/dynamic`) is its own run: it
//!   does not move the company's phase, does not count as a scheduled run (a
//!   slot it ran next to is still due, and the next one is not cancelled by
//!   it), and while one is queued or running the planner leaves the company
//!   alone, queueing its due slot after the manual run ends;
//! * **a failed scheduled run** is tried once more [`RETRY_BACKOFF`] after it
//!   ended (the retry has `trigger_key` `retry`); after that the company waits
//!   for its next slot.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use super::phase::{assign_phase, stable_hash, Phase, Schedule};
use super::queue::Enqueued;
use super::runs::{ProfileKind, Trigger};
use crate::clock::Clock;
use crate::metrics;
use crate::schedule::SignalSchedule;
use crate::store::Store;

/// A slot older than this at the time it is noticed was missed.
pub const TOLERANCE: Duration = Duration::from_secs(3600);
/// A company whose next slot is further away than this gets its first dynamic
/// run soon after its static profile instead.
pub const FIRST_RUN_HORIZON: Duration = Duration::from_secs(3 * 24 * 3600);
/// How long after the static profile that first run is.
pub const FIRST_RUN_DELAY: Duration = Duration::from_secs(30 * 60);
/// How often the planner looks at the schedule.
pub const PLAN_EVERY: Duration = Duration::from_secs(60);
/// A scheduled run that failed is tried once more this long after it ended.
pub const RETRY_BACKOFF: Duration = Duration::from_secs(3600);
/// The `trigger_key` of the retry of a failed scheduled run.
pub const RETRY_KEY: &str = "retry";

/// What one planning pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PlanReport {
    /// Companies given a phase.
    pub assigned: u32,
    /// Slots queued at once.
    pub queued: u32,
    /// First runs queued after a static profile.
    pub first_runs: u32,
    /// Missed slots queued with a spread `run_after`.
    pub caught_up: u32,
    /// Failed scheduled runs tried once more.
    pub retried: u32,
    /// Runs not queued because the company already has one queued or running.
    pub already_active: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Due {
    First,
    Slot,
    Retry,
}

/// The newest dynamic run of a company that was not cancelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynamicRunState {
    /// When it was queued.
    pub queued_at: DateTime<Utc>,
    /// When it may start.
    pub run_after: DateTime<Utc>,
    /// Its status.
    pub status: String,
    /// When it ended.
    pub finished_at: Option<DateTime<Utc>>,
    /// Whether it is itself the retry of a failed run.
    pub is_retry: bool,
}

impl DynamicRunState {
    /// Whether this failed run is to be tried once more at `now`: it failed or
    /// timed out at least `backoff` ago and is not a retry itself.
    pub fn needs_retry(&self, now: DateTime<Utc>, backoff: chrono::Duration) -> bool {
        matches!(self.status.as_str(), "failed" | "timed_out")
            && !self.is_retry
            && self
                .finished_at
                .is_some_and(|finished| now - finished >= backoff)
    }
}

type Company = (String, String);

#[derive(Default)]
struct Published {
    next_run: HashSet<Company>,
    last_success: HashSet<(String, String, String)>,
}

/// Queues the scheduled dynamic refreshes.
pub struct DynamicPlanner {
    store: Store,
    signal: SignalSchedule,
    clock: Arc<dyn Clock>,
    wake: Arc<Notify>,
    schedule: Schedule,
    catchup_spread: Duration,
    published: Mutex<Published>,
}

fn key_of(ticker: &str, mic: &str) -> String {
    format!("{ticker}:{mic}")
}

impl DynamicPlanner {
    /// A planner of `schedule`, queueing into `store`, reading companies from
    /// `signal` and waking the profile scheduler through `wake`. A catch-up
    /// after downtime is spread over `catchup_spread`.
    pub fn new(
        store: Store,
        signal: SignalSchedule,
        clock: Arc<dyn Clock>,
        wake: Arc<Notify>,
        schedule: Schedule,
        catchup_spread: Duration,
    ) -> DynamicPlanner {
        metrics::profile_dynamic_interval(schedule.interval_seconds());
        DynamicPlanner {
            store,
            signal,
            clock,
            wake,
            schedule,
            catchup_spread,
            published: Mutex::new(Published::default()),
        }
    }

    /// When a company's first dynamic run is, given when its static profile
    /// was built.
    pub fn first_run_at(&self, phase: Phase, static_at: DateTime<Utc>) -> DateTime<Utc> {
        let next = self.schedule.next_slot(phase, static_at);
        let horizon = chrono::Duration::from_std(FIRST_RUN_HORIZON).unwrap_or_default();
        if next - static_at <= horizon {
            next
        } else {
            static_at + chrono::Duration::from_std(FIRST_RUN_DELAY).unwrap_or_default()
        }
    }

    async fn assign_phases(
        &self,
        companies: &[Company],
        now: DateTime<Utc>,
        report: &mut PlanReport,
    ) -> Result<HashMap<Company, Phase>, sqlx::Error> {
        let registered: HashSet<&Company> = companies.iter().collect();
        let mut phases: HashMap<Company, Phase> = self
            .store
            .profile_phases()
            .await?
            .into_iter()
            .filter(|(company, phase)| registered.contains(company) && self.schedule.fits(*phase))
            .collect();
        let mut missing: Vec<&Company> = companies
            .iter()
            .filter(|company| !phases.contains_key(*company))
            .collect();
        missing.sort_by_key(|(ticker, mic)| stable_hash(&key_of(ticker, mic)));
        for company in missing {
            let taken: Vec<Phase> = phases.values().copied().collect();
            let phase = assign_phase(&key_of(&company.0, &company.1), &self.schedule, &taken);
            self.store
                .set_profile_phase(&company.0, &company.1, phase, now)
                .await?;
            info!(ticker = %company.0, exchange_mic = %company.1, day = phase.day, minute = phase.minute, "dynamic profile phase assigned");
            phases.insert(company.clone(), phase);
            report.assigned += 1;
        }
        Ok(phases)
    }

    /// Looks at every registered company, queues what is due and publishes
    /// the next-run gauges.
    pub async fn pass(&self) -> Result<PlanReport, sqlx::Error> {
        let (report, next_runs) = self.plan().await?;
        let companies: Vec<Company> = next_runs
            .iter()
            .map(|(company, _)| company.clone())
            .collect();
        let registered = self.registered().await?;
        self.publish(&next_runs, &registered).await?;
        debug!(
            ?report,
            companies = companies.len(),
            "dynamic profile planning pass"
        );
        Ok(report)
    }

    async fn registered(&self) -> Result<Vec<Company>, sqlx::Error> {
        Ok(self
            .signal
            .registered_companies()
            .await?
            .into_iter()
            .filter(|company| self.signal.allows(&company.ticker, &company.exchange_mic))
            .map(|company| (company.ticker, company.exchange_mic))
            .collect())
    }

    /// Queues what is due and returns what it did with, for each company that
    /// is scheduled (one with a successful static profile), when its next
    /// refresh is: the time of the run already queued for it, else its next
    /// slot.
    pub async fn plan(&self) -> Result<(PlanReport, Vec<(Company, DateTime<Utc>)>), sqlx::Error> {
        let now = self.clock.now();
        let mut report = PlanReport::default();
        let companies = self.registered().await?;
        let phases = self.assign_phases(&companies, now, &mut report).await?;
        let static_done = self.store.static_success_times().await?;
        let states = self.store.dynamic_run_states().await?;
        let manual = self
            .store
            .companies_with_active_manual_dynamic_run()
            .await?;
        let tolerance = chrono::Duration::from_std(TOLERANCE).unwrap_or_default();
        let backoff = chrono::Duration::from_std(RETRY_BACKOFF).unwrap_or_default();

        let mut at_once: Vec<(&Company, Due)> = Vec::new();
        let mut missed: Vec<(DateTime<Utc>, &Company)> = Vec::new();
        let mut next_runs: HashMap<&Company, DateTime<Utc>> = HashMap::new();
        for company in &companies {
            let Some(phase) = phases.get(company).copied() else {
                continue;
            };
            let Some(static_at) = static_done.get(company).copied() else {
                continue;
            };
            if manual.contains(company) {
                next_runs.insert(company, self.schedule.next_slot(phase, now));
                continue;
            }
            match states.get(company) {
                None => {
                    let first = self.first_run_at(phase, static_at);
                    if now < first {
                        next_runs.insert(company, first);
                    } else if now - first > tolerance {
                        missed.push((first, company));
                    } else {
                        at_once.push((company, Due::First));
                    }
                }
                Some(state) => {
                    let (_, slot) = self.schedule.latest_slot(phase, now);
                    if slot > state.queued_at.max(static_at) {
                        if now - slot > tolerance {
                            missed.push((slot, company));
                        } else {
                            at_once.push((company, Due::Slot));
                        }
                    } else if state.needs_retry(now, backoff) {
                        at_once.push((company, Due::Retry));
                    } else if state.status == "queued" {
                        next_runs.insert(company, state.run_after);
                    } else {
                        next_runs.insert(company, self.schedule.next_slot(phase, now));
                    }
                }
            }
        }

        for (company, due) in at_once {
            let key = (due == Due::Retry).then_some(RETRY_KEY);
            match self.queue(company, now, now, key).await? {
                Enqueued::Queued(id) => {
                    info!(run_id = id, ticker = %company.0, exchange_mic = %company.1, due = ?due, "dynamic profile run queued");
                    match due {
                        Due::First => report.first_runs += 1,
                        Due::Slot => report.queued += 1,
                        Due::Retry => report.retried += 1,
                    }
                    next_runs.insert(company, now);
                }
                Enqueued::AlreadyActive(_) | Enqueued::AlreadyFired => report.already_active += 1,
            }
        }
        missed.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        let count = missed.len();
        for (index, (slot, company)) in missed.into_iter().enumerate() {
            let offset = self.catchup_spread.mul_f64(index as f64 / count as f64);
            let release = self.schedule.add_window_time(now, offset);
            match self.queue(company, now, release, None).await? {
                Enqueued::Queued(id) => {
                    info!(run_id = id, ticker = %company.0, exchange_mic = %company.1, %slot, %release, "missed dynamic profile run queued for catch-up");
                    report.caught_up += 1;
                    next_runs.insert(company, release);
                }
                Enqueued::AlreadyActive(_) | Enqueued::AlreadyFired => report.already_active += 1,
            }
        }
        if report.queued + report.first_runs + report.retried > 0 {
            self.wake.notify_one();
        }
        let mut next_runs: Vec<(Company, DateTime<Utc>)> = next_runs
            .into_iter()
            .map(|(company, at)| (company.clone(), at))
            .collect();
        next_runs.sort();
        Ok((report, next_runs))
    }

    async fn queue(
        &self,
        company: &Company,
        now: DateTime<Utc>,
        run_after: DateTime<Utc>,
        key: Option<&str>,
    ) -> Result<Enqueued, sqlx::Error> {
        self.store
            .enqueue_profile_run_after(
                &company.0,
                &company.1,
                &ProfileKind::Dynamic,
                Trigger::Schedule,
                key,
                now,
                run_after,
            )
            .await
    }

    async fn publish(
        &self,
        next_runs: &[(Company, DateTime<Utc>)],
        companies: &[Company],
    ) -> Result<(), sqlx::Error> {
        let registered: HashSet<&Company> = companies.iter().collect();
        let successes: Vec<(String, String, String, DateTime<Utc>)> = self
            .store
            .profile_success_times()
            .await?
            .into_iter()
            .filter(|(ticker, mic, _, _)| registered.contains(&(ticker.clone(), mic.clone())))
            .collect();
        let mut published = self.published.lock().unwrap_or_else(|p| p.into_inner());
        let mut next = HashSet::new();
        for (company, at) in next_runs {
            metrics::profile_next_run(&company.0, &company.1, at.timestamp() as f64);
            next.insert(company.clone());
        }
        for gone in published.next_run.difference(&next) {
            metrics::profile_next_run(&gone.0, &gone.1, 0.0);
        }
        published.next_run = next;
        let mut last = HashSet::new();
        for (ticker, mic, kind, at) in &successes {
            metrics::profile_last_success(ticker, mic, kind, at.timestamp() as f64);
            last.insert((ticker.clone(), mic.clone(), kind.clone()));
        }
        for gone in published.last_success.difference(&last) {
            metrics::profile_last_success(&gone.0, &gone.1, &gone.2, 0.0);
        }
        published.last_success = last;
        Ok(())
    }

    /// Plans every [`PLAN_EVERY`] (first at once) until `shutdown` completes. A
    /// failed pass is logged and the loop goes on.
    pub async fn run(&self, shutdown: impl std::future::Future<Output = ()>) {
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            if let Err(error) = self.pass().await {
                warn!(%error, "dynamic profile planning failed");
            }
            tokio::select! {
                () = &mut shutdown => return,
                () = tokio::time::sleep(PLAN_EVERY) => {}
            }
        }
    }
}

impl Store {
    /// Every stored phase.
    pub async fn profile_phases(&self) -> Result<Vec<(Company, Phase)>, sqlx::Error> {
        let rows: Vec<(String, String, i32, i32)> =
            sqlx::query_as("SELECT ticker, exchange_mic, day, minute FROM profile_phases")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(ticker, mic, day, minute)| {
                (
                    (ticker, mic),
                    Phase {
                        day: u32::try_from(day).unwrap_or(u32::MAX),
                        minute: u32::try_from(minute).unwrap_or(u32::MAX),
                    },
                )
            })
            .collect())
    }

    /// Stores a company's phase, replacing an earlier one that no longer fits.
    pub async fn set_profile_phase(
        &self,
        ticker: &str,
        exchange_mic: &str,
        phase: Phase,
        now: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO profile_phases (ticker, exchange_mic, day, minute, assigned_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (ticker, exchange_mic)
             DO UPDATE SET day = EXCLUDED.day, minute = EXCLUDED.minute, assigned_at = EXCLUDED.assigned_at",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(i32::try_from(phase.day).unwrap_or(i32::MAX))
        .bind(i32::try_from(phase.minute).unwrap_or(i32::MAX))
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// When each company's last successful static run finished.
    pub async fn static_success_times(
        &self,
    ) -> Result<HashMap<Company, DateTime<Utc>>, sqlx::Error> {
        let rows: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT ticker, exchange_mic, max(finished_at) FROM profile_runs
             WHERE kind = 'static' AND status = 'succeeded' GROUP BY ticker, exchange_mic",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(ticker, mic, at)| ((ticker, mic), at))
            .collect())
    }

    /// The companies with a manual dynamic run queued or running.
    pub async fn companies_with_active_manual_dynamic_run(
        &self,
    ) -> Result<HashSet<Company>, sqlx::Error> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT DISTINCT ticker, exchange_mic FROM profile_runs
             WHERE kind = 'dynamic' AND trigger = 'manual' AND status IN ('queued', 'running')",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// Each company's newest **scheduled** dynamic run (not cancelled): a manual
    /// run is its own run and neither satisfies a slot nor counts as the last
    /// scheduled one.
    pub async fn dynamic_run_states(
        &self,
    ) -> Result<HashMap<Company, DynamicRunState>, sqlx::Error> {
        #[allow(clippy::type_complexity)]
        let rows: Vec<(
            String,
            String,
            DateTime<Utc>,
            DateTime<Utc>,
            String,
            Option<DateTime<Utc>>,
            Option<String>,
        )> = sqlx::query_as(
            "SELECT DISTINCT ON (ticker, exchange_mic)
                    ticker, exchange_mic, queued_at, run_after, status, finished_at, trigger_key
             FROM profile_runs
             WHERE kind = 'dynamic' AND status <> 'cancelled' AND trigger <> 'manual'
             ORDER BY ticker, exchange_mic, queued_at DESC, id DESC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(ticker, mic, queued_at, run_after, status, finished_at, key)| {
                    (
                        (ticker, mic),
                        DynamicRunState {
                            queued_at,
                            run_after,
                            status,
                            finished_at,
                            is_retry: key.as_deref() == Some(RETRY_KEY),
                        },
                    )
                },
            )
            .collect())
    }

    /// When each company's runs of each kind last succeeded.
    pub async fn profile_success_times(
        &self,
    ) -> Result<Vec<(String, String, String, DateTime<Utc>)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT ticker, exchange_mic, kind, max(finished_at) FROM profile_runs
             WHERE status = 'succeeded' GROUP BY ticker, exchange_mic, kind",
        )
        .fetch_all(&self.pool)
        .await
    }

    /// When the company's profile was last refreshed by a Job that read its
    /// announcements: the start of its newest successful dynamic run, or of a
    /// section run of `section`.
    pub async fn last_refresh_started(
        &self,
        ticker: &str,
        exchange_mic: &str,
        section: Option<&str>,
    ) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
        let (at,): (Option<DateTime<Utc>>,) = sqlx::query_as(
            "SELECT max(started_at) FROM profile_runs
             WHERE ticker = $1 AND exchange_mic = $2 AND status = 'succeeded'
               AND (kind = 'dynamic' OR (kind = 'section' AND section = $3))",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(section)
        .fetch_one(&self.pool)
        .await?;
        Ok(at)
    }
}
