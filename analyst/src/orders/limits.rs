//! Which companies take part in order trading, their versioned limits, and the
//! in-memory book of the active ones.
//!
//! A proposal is stored as a new version, checked against the company's
//! history ([`super::checks`]) and activated when the checks pass; the
//! previous active version is then superseded, in one transaction that locks
//! the company's row, so two activations at the same time leave one active.
//! The owner's override activates at once after the value-range checks, and
//! agent proposals that pass while it is active are `held`.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use model::session::Day;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Row, Transaction};
use tracing::{info, warn};

use super::checks::{check, check_ranges, replay, CheckReport, CheckSettings, MoveBasis};
use super::decide::{FxRate, Limits};
use super::history::{assemble, History, PostMove, PostMoves};
use super::money::Currency;
use super::money::Unit;
use crate::calendar::SessionsCache;
use crate::clock::Clock;
use crate::config::Horizon;
use crate::schedule::SignalSchedule;
use crate::testrun::bars::BarSource;
use crate::testrun::sim::{simulate, SimSettings, TradeOutcome};

/// Settings of the order limits.
#[derive(Debug, Clone)]
pub struct OrderSettings {
    /// The check thresholds.
    pub checks: CheckSettings,
    /// How often the book of active limits is read again (`ORDER_LIMITS_REFRESH`).
    pub refresh: Duration,
    /// Continuous trading ends this long before the close (`CLOSE_BUFFER`).
    pub close_buffer: Duration,
    /// How far back Saxo serves minute bars (`ORDER_BARS_MAX_AGE`, its
    /// 36 months): no bars are asked for an older order (NEX-368).
    pub bars_max_age: Duration,
}

/// A company's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanyState {
    /// Not enabled: nothing is bought.
    Disabled,
    /// Enabled, no version yet: nothing is bought.
    NoLimits,
    /// The latest proposal had too few past orders: nothing is bought.
    InsufficientHistory,
    /// The latest proposal failed its checks and nothing else is active.
    Rejected,
    /// Agent limits that passed their checks are active.
    Active,
    /// The owner's override is active.
    Override,
    /// The order-limit agent found no usable link between the company's
    /// orders and its share price: nothing is bought (NEX-350).
    Declined,
}

impl CompanyState {
    /// Every state, for the metrics.
    pub const ALL: [CompanyState; 7] = [
        CompanyState::Disabled,
        CompanyState::NoLimits,
        CompanyState::InsufficientHistory,
        CompanyState::Rejected,
        CompanyState::Active,
        CompanyState::Override,
        CompanyState::Declined,
    ];

    /// The state as shown and counted.
    pub fn as_str(&self) -> &'static str {
        match self {
            CompanyState::Disabled => "disabled",
            CompanyState::NoLimits => "no_limits",
            CompanyState::InsufficientHistory => "insufficient_history",
            CompanyState::Rejected => "rejected",
            CompanyState::Active => "active",
            CompanyState::Override => "override",
            CompanyState::Declined => "declined",
        }
    }
}

/// Limits proposed by the agent or set by the owner, with why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedLimits {
    /// The limits.
    #[serde(flatten)]
    pub limits: Limits,
    /// Why these limits.
    pub rationale: String,
    /// What they are based on (URLs, documents, notes).
    #[serde(default)]
    pub sources: Vec<String>,
    /// Who proposed them.
    #[serde(default)]
    pub proposed_by: Option<String>,
}

/// Where a version came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Proposed by the preparing agent; checked against the history.
    Agent,
    /// Set by the owner; only the value ranges are checked.
    Override,
}

impl Origin {
    fn as_str(self) -> &'static str {
        match self {
            Origin::Agent => "agent",
            Origin::Override => "override",
        }
    }
}

/// A stored version of a company's limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Version {
    /// The row id.
    pub id: i64,
    /// The company's version number, from 1.
    pub version: i32,
    /// `agent` or `override`.
    pub origin: String,
    /// The limits.
    pub limits: Limits,
    /// Why.
    pub rationale: String,
    /// What they are based on.
    pub sources: Value,
    /// Who proposed them.
    pub proposed_by: Option<String>,
    /// When stored.
    pub created_at: DateTime<Utc>,
    /// `active`, `superseded`, `rejected`, `held`, `removed` or `withdrawn` (the
    /// agent then proposed no limits).
    pub status: String,
    /// When the status last changed.
    pub status_changed_at: DateTime<Utc>,
}

/// The result of storing a version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stored {
    /// The version.
    pub version: Version,
    /// Its checks.
    pub report: CheckReport,
}

/// The active limits of one company, as the live path reads them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveLimits {
    /// The version's row id.
    pub version_id: i64,
    /// The company's version number.
    pub version: i32,
    /// `agent` or `override`.
    pub origin: String,
    /// The limits.
    pub limits: Limits,
}

/// Why a request about a company cannot be done.
#[derive(Debug, thiserror::Error)]
pub enum OrderError {
    /// The company is not registered in signal.
    #[error("{0}:{1} is not a registered company")]
    Unregistered(String, String),
    /// The company is not enabled for order trading.
    #[error("{0}:{1} is not enabled")]
    NotEnabled(String, String),
    /// The company has no active override to remove.
    #[error("{0}:{1} has no active override")]
    NoOverride(String, String),
    /// The limits fail the value-range checks.
    #[error("the limits fail the value-range checks")]
    OutOfRange(Box<CheckReport>),
    /// A database failed.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// The active limits by `(ticker, exchange_mic)`.
pub type ActiveMap = HashMap<(String, String), ActiveLimits>;

/// The enabled companies by `(ticker, exchange_mic)`, with the listing
/// currency (what `kr` means) when signal's `companies` row was read.
pub type EnabledMap = HashMap<(String, String), Option<Currency>>;

/// The enabled companies and the active limits of each, in memory: what the
/// live path reads, without a database call.
#[derive(Debug, Clone, Default)]
pub struct LimitsBook {
    active: Arc<RwLock<Arc<ActiveMap>>>,
    enabled: Arc<RwLock<Arc<EnabledMap>>>,
}

impl LimitsBook {
    /// An empty book.
    pub fn new() -> LimitsBook {
        LimitsBook::default()
    }

    /// The active limits of `(ticker, exchange_mic)`, if the company is
    /// enabled and has some.
    pub fn get(&self, ticker: &str, exchange_mic: &str) -> Option<ActiveLimits> {
        self.snapshot()
            .get(&(ticker.to_owned(), exchange_mic.to_owned()))
            .cloned()
    }

    /// Every company's active limits.
    pub fn snapshot(&self) -> Arc<ActiveMap> {
        Arc::clone(&self.active.read().unwrap_or_else(|p| p.into_inner()))
    }

    /// `Some` (with the listing currency, when known) if the company is
    /// enabled for order trading.
    pub fn enabled(&self, ticker: &str, exchange_mic: &str) -> Option<Option<Currency>> {
        self.enabled_companies()
            .get(&(ticker.to_owned(), exchange_mic.to_owned()))
            .copied()
    }

    /// Every enabled company.
    pub fn enabled_companies(&self) -> Arc<EnabledMap> {
        Arc::clone(&self.enabled.read().unwrap_or_else(|p| p.into_inner()))
    }

    /// Replaces the book; tests use it to build one without a database.
    pub fn set(&self, active: ActiveMap, enabled: EnabledMap) {
        *self.active.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(active);
        *self.enabled.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(enabled);
    }
}

/// A company in the listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompanySummary {
    /// The ticker.
    pub ticker: String,
    /// The exchange.
    pub exchange_mic: String,
    /// Whether it takes part.
    pub enabled: bool,
    /// Its state.
    pub state: CompanyState,
    /// Its active limits.
    pub active: Option<Version>,
}

/// Everything about one company.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompanyView {
    /// The listing's fields.
    #[serde(flatten)]
    pub summary: CompanySummary,
    /// Why it was disabled.
    pub disabled_reason: Option<String>,
    /// Why the order-limit agent proposed no limits, while that stands.
    pub declined_reason: Option<String>,
    /// The newest version, whatever its status.
    pub latest: Option<Version>,
    /// The newest check of the newest version.
    pub latest_check: Option<Value>,
    /// The history as of now, with the cached minute-bar moves only.
    pub history: History,
}

/// The order limits service.
#[derive(Clone)]
pub struct OrderLimits {
    pool: PgPool,
    signal: SignalSchedule,
    sessions: SessionsCache,
    bars: Option<Arc<dyn BarSource>>,
    clock: Arc<dyn Clock>,
    settings: OrderSettings,
    book: LimitsBook,
    hooks: Option<RunHooks>,
    pause: Option<Arc<crate::pause::ClaudePause>>,
    currencies: Arc<RwLock<HashMap<(String, String), Currency>>>,
    quote_book: Option<Arc<crate::quote_book::QuoteBook>>,
}

const VERSION_COLUMNS: &str =
    "id, ticker, exchange_mic, version, origin, unit, min_firm_value, min_framework_value, \
     min_day_value, hold_minutes, fx_rates, rationale, sources, proposed_by, created_at, status, \
     status_changed_at";

fn version_of(row: &sqlx::postgres::PgRow) -> Result<Version, sqlx::Error> {
    let unit: String = row.try_get("unit")?;
    let fx: Value = row.try_get("fx_rates")?;
    let fx_rates: Vec<FxRate> =
        serde_json::from_value(fx).map_err(|e| sqlx::Error::Decode(Box::new(e)))?;
    let hold: i32 = row.try_get("hold_minutes")?;
    let limits = Limits {
        unit: Unit::parse(&unit)
            .ok_or_else(|| sqlx::Error::Decode(format!("bad limit unit {unit}").into()))?,
        min_firm_value: row.try_get("min_firm_value")?,
        min_framework_value: row.try_get("min_framework_value")?,
        min_day_value: row.try_get("min_day_value")?,
        hold_minutes: u32::try_from(hold).unwrap_or(0),
        fx_rates,
    };
    Ok(Version {
        id: row.try_get("id")?,
        version: row.try_get("version")?,
        origin: row.try_get("origin")?,
        limits,
        rationale: row.try_get("rationale")?,
        sources: row.try_get("sources")?,
        proposed_by: row.try_get("proposed_by")?,
        created_at: row.try_get("created_at")?,
        status: row.try_get("status")?,
        status_changed_at: row.try_get("status_changed_at")?,
    })
}

/// Which agent version removing the override `removed` restores, from the
/// company's `versions` (each with whether its latest check passed):
///
/// * The chain of owner's overrides that ends with `removed` is followed
///   back: each superseded the version before it at the instant it was
///   created (`status_changed_at` of the superseded row equals its
///   `created_at`). The chain starts at the first override and the agent
///   version it superseded is the one active before the owner's limits.
/// * The newest `held` agent version created during the chain whose latest
///   check passed wins; else the version active before, if its latest check
///   passed. An agent version superseded by another agent version, or one
///   created before the agent's last "no limits", is never restored.
pub fn restore_candidate(
    removed: &Version,
    versions: &[(Version, bool)],
    declined_at: Option<DateTime<Utc>>,
) -> Option<Version> {
    let after_decline = |v: &Version| declined_at.is_none_or(|declined| v.created_at > declined);
    let mut current = removed;
    let mut before = None;
    for _ in 0..versions.len() {
        let previous = versions
            .iter()
            .map(|(v, _)| v)
            .filter(|v| {
                v.status == "superseded"
                    && v.status_changed_at == current.created_at
                    && v.version < current.version
            })
            .max_by_key(|v| v.version);
        match previous {
            Some(v) if v.origin == "override" => current = v,
            Some(v) => {
                before = Some(v);
                break;
            }
            None => break,
        }
    }
    let chain_start = current.created_at;
    let held = versions
        .iter()
        .filter(|(v, passed)| {
            *passed
                && v.origin == "agent"
                && v.status == "held"
                && v.created_at >= chain_start
                && after_decline(v)
        })
        .map(|(v, _)| v)
        .max_by_key(|v| v.version);
    held.or_else(|| {
        before.filter(|v| {
            after_decline(v)
                && versions
                    .iter()
                    .any(|(other, passed)| other.id == v.id && *passed)
        })
    })
    .cloned()
}

/// Whether an order published at `published_at` is older than Saxo's minute
/// bars as of `now`, which reach `max_age` back (`ORDER_BARS_MAX_AGE`), so
/// its post-order moves cannot be read. An order at the edge is still asked
/// for: Saxo's refusal comes back as `no_history` and is cached too.
pub fn before_minute_bars(
    published_at: DateTime<Utc>,
    now: DateTime<Utc>,
    max_age: Duration,
) -> bool {
    chrono::Duration::from_std(max_age)
        .ok()
        .and_then(|age| now.checked_sub_signed(age))
        .is_some_and(|edge| published_at < edge)
}

fn move_horizons() -> Vec<Horizon> {
    super::checks::HORIZONS
        .iter()
        .map(|(_, minutes)| Horizon::After(Duration::from_secs(u64::from(*minutes) * 60)))
        .chain([Horizon::Close])
        .collect()
}

/// What enabling, disabling and the owner's request do to the order-limit
/// runs (NEX-350).
#[derive(Clone)]
pub struct RunHooks {
    /// The run queue.
    pub runs: super::runs::OrderRuns,
    /// Wakes the order-limit scheduler.
    pub wake: Arc<tokio::sync::Notify>,
    /// Deletes the Jobs of cancelled runs.
    pub launcher: Arc<dyn super::job::OrderJobLauncher>,
}

impl OrderLimits {
    /// Queues an order-limit run when a company is enabled or the owner asks,
    /// and cancels a company's runs (deleting their Jobs) when it is disabled.
    pub fn with_runs(mut self, hooks: RunHooks) -> OrderLimits {
        self.hooks = Some(hooks);
        self
    }

    /// Lets the admin API say until when the Claude Jobs are paused.
    pub fn with_pause(mut self, pause: Arc<crate::pause::ClaudePause>) -> OrderLimits {
        self.pause = Some(pause);
        self
    }

    /// Until when the Claude Jobs are paused, if they are now.
    pub async fn paused_until(&self) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
        match &self.pause {
            Some(pause) => pause.paused_until().await,
            None => Ok(None),
        }
    }

    /// The registered listings of `ticker` (any exchange, case-insensitive).
    pub async fn listings(&self, ticker: &str) -> Result<Vec<(String, String)>, sqlx::Error> {
        self.signal.listings(ticker).await
    }

    /// Runs the checks on `limits` against the company's history as of now,
    /// and stores nothing: what the limits would have bought, in-sample.
    pub async fn preview(
        &self,
        ticker: &str,
        exchange_mic: &str,
        limits: &Limits,
    ) -> Result<CheckReport, OrderError> {
        if !self.signal.is_registered(ticker, exchange_mic).await? {
            return Err(OrderError::Unregistered(ticker.into(), exchange_mic.into()));
        }
        let history = self
            .history_for(ticker, exchange_mic, self.clock.now(), limits)
            .await?;
        Ok(check(limits, &history, &self.settings.checks))
    }

    /// The company's newest live order decisions, newest first. The money
    /// columns (`value_amount`, `limit_value`, `converted_value`, `fx_rate`,
    /// `day_total`)
    /// are decimal strings, never JSON numbers, so no amount passes through
    /// floating point.
    pub async fn decisions(
        &self,
        ticker: &str,
        exchange_mic: &str,
        limit: i64,
    ) -> Result<Vec<Value>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT to_jsonb(d) || jsonb_build_object(
                        'value_amount', d.value_amount::text,
                        'limit_value', d.limit_value::text,
                        'converted_value', d.converted_value::text,
                        'fx_rate', d.fx_rate::text,
                        'day_total', d.day_total::text)
             FROM order_decisions d
             WHERE d.ticker = $1 AND d.exchange_mic = $2
             ORDER BY d.published_at DESC, d.id DESC LIMIT $3",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
    }

    /// One order-limit run; `None` when runs are off or there is no such run.
    pub async fn run(&self, id: i64) -> Result<Option<super::runs::OrderRun>, sqlx::Error> {
        match &self.hooks {
            Some(hooks) => hooks.runs.run(id).await,
            None => Ok(None),
        }
    }

    /// Queues an order-limit run for an enabled company.
    pub async fn request_run(
        &self,
        ticker: &str,
        exchange_mic: &str,
        trigger: super::runs::RunTrigger,
    ) -> Result<Option<super::runs::Queued>, OrderError> {
        let Some(hooks) = &self.hooks else {
            return Ok(None);
        };
        if !self.enabled(ticker, exchange_mic).await? {
            return Err(OrderError::NotEnabled(ticker.into(), exchange_mic.into()));
        }
        let queued = hooks
            .runs
            .enqueue(ticker, exchange_mic, trigger, self.clock.now())
            .await?;
        if matches!(queued, super::runs::Queued::Queued(_)) {
            info!(%ticker, %exchange_mic, trigger = trigger.as_str(), "order-limit run queued");
            hooks.wake.notify_one();
        }
        Ok(Some(queued))
    }

    /// The company's newest order-limit runs; `None` when runs are off.
    pub async fn runs(
        &self,
        ticker: &str,
        exchange_mic: &str,
        limit: i64,
    ) -> Result<Option<Vec<super::runs::OrderRun>>, sqlx::Error> {
        match &self.hooks {
            Some(hooks) => Ok(Some(
                hooks.runs.company_runs(ticker, exchange_mic, limit).await?,
            )),
            None => Ok(None),
        }
    }

    async fn cancel_runs(&self, ticker: &str, exchange_mic: &str, why: &str) {
        let Some(hooks) = &self.hooks else {
            return;
        };
        let cancelled = match hooks
            .runs
            .cancel_company(ticker, exchange_mic, why, self.clock.now())
            .await
        {
            Ok(cancelled) => cancelled,
            Err(error) => {
                warn!(%ticker, %exchange_mic, %error, "cannot cancel the order-limit runs of a disabled company; the scheduler will not start them");
                return;
            }
        };
        crate::metrics::order_limit_runs_cancelled(cancelled.len());
        for (run, was_running) in cancelled {
            let Some(name) = run.job_name.as_deref().filter(|_| was_running) else {
                continue;
            };
            match hooks.launcher.delete(name).await {
                Ok(()) => {
                    info!(run_id = run.id, job_name = %name, "order-limit run cancelled: Job deleted")
                }
                Err(error) => {
                    warn!(run_id = run.id, job_name = %name, %error, "cannot delete the Job of a cancelled order-limit run; the watcher's sweep will")
                }
            }
        }
    }

    /// Stores the agent's "no limits": the company's active and held agent
    /// versions, and its newest agent version if an override superseded it,
    /// are withdrawn, so removing the owner's override (which stays) restores
    /// nothing. The reason is kept on the company until a newer version.
    pub async fn decline(
        &self,
        ticker: &str,
        exchange_mic: &str,
        reason: &str,
    ) -> Result<(), OrderError> {
        if !self.enabled(ticker, exchange_mic).await? {
            return Err(OrderError::NotEnabled(ticker.into(), exchange_mic.into()));
        }
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        Self::lock_company(&mut tx, ticker, exchange_mic).await?;
        let withdrawn = sqlx::query(
            "UPDATE order_limit_versions SET status = 'withdrawn', status_changed_at = $3
             WHERE ticker = $1 AND exchange_mic = $2 AND origin = 'agent'
               AND (status IN ('active', 'held')
                    OR (status = 'superseded'
                        AND version = (SELECT max(version) FROM order_limit_versions
                                       WHERE ticker = $1 AND exchange_mic = $2
                                         AND origin = 'agent')))",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(now)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query(
            "UPDATE order_companies SET declined_at = $3, declined_reason = $4, updated_at = $3
             WHERE ticker = $1 AND exchange_mic = $2",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(now)
        .bind(reason)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        info!(%ticker, %exchange_mic, withdrawn, %reason, "no order limits: agent limits withdrawn");
        self.refresh_after_write().await;
        Ok(())
    }

    /// The service on the analyst's `pool` and signal's read-only `signal`.
    /// Without `bars`, histories use only the moves already cached.
    pub fn new(
        pool: PgPool,
        signal: SignalSchedule,
        sessions: SessionsCache,
        bars: Option<Arc<dyn BarSource>>,
        clock: Arc<dyn Clock>,
        settings: OrderSettings,
    ) -> OrderLimits {
        OrderLimits {
            pool,
            signal,
            sessions,
            bars,
            clock,
            settings,
            book: LimitsBook::new(),
            hooks: None,
            pause: None,
            currencies: Arc::default(),
            quote_book: None,
        }
    }

    /// Keeps every enabled company on the quote stream's watch list (its
    /// standing part), updated with every reload.
    pub fn with_quote_book(mut self, quote_book: Arc<crate::quote_book::QuoteBook>) -> OrderLimits {
        self.quote_book = Some(quote_book);
        self
    }

    fn remember_currency(&self, ticker: &str, exchange_mic: &str, currency: Option<&str>) {
        if let Some(currency) = currency.and_then(Currency::new) {
            self.currencies
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .insert((ticker.to_owned(), exchange_mic.to_owned()), currency);
        }
    }

    /// The in-memory book of active limits.
    pub fn book(&self) -> LimitsBook {
        self.book.clone()
    }

    /// The settings.
    pub fn settings(&self) -> &OrderSettings {
        &self.settings
    }

    /// Reads the active limits of every enabled company into the book. On a
    /// failed read the book keeps the last known limits.
    pub async fn reload(&self) -> Result<usize, sqlx::Error> {
        let sql = "SELECT v.* FROM order_limit_versions v
             JOIN order_companies c ON c.ticker = v.ticker AND c.exchange_mic = v.exchange_mic
             WHERE v.status = 'active' AND c.enabled";
        let rows = match sqlx::query(sql).fetch_all(&self.pool).await {
            Ok(rows) => rows,
            Err(error) => {
                crate::metrics::order_limits_reload_failed();
                return Err(error);
            }
        };
        let mut map = HashMap::new();
        for row in &rows {
            let ticker: String = row.try_get("ticker")?;
            let mic: String = row.try_get("exchange_mic")?;
            match version_of(row) {
                Ok(version) => {
                    map.insert(
                        (ticker, mic),
                        ActiveLimits {
                            version_id: version.id,
                            version: version.version,
                            origin: version.origin,
                            limits: version.limits,
                        },
                    );
                }
                Err(error) => {
                    warn!(%ticker, exchange_mic = %mic, %error, "cannot read active order limits; the company is left out");
                }
            }
        }
        let enabled_rows: Vec<(String, String)> =
            match sqlx::query_as("SELECT ticker, exchange_mic FROM order_companies WHERE enabled")
                .fetch_all(&self.pool)
                .await
            {
                Ok(rows) => rows,
                Err(error) => {
                    crate::metrics::order_limits_reload_failed();
                    return Err(error);
                }
            };
        let currencies = self
            .currencies
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let enabled: EnabledMap = enabled_rows
            .into_iter()
            .map(|key| {
                let currency = currencies.get(&key).copied();
                (key, currency)
            })
            .collect();
        if let Some(quote_book) = &self.quote_book {
            quote_book.set_standing(
                enabled
                    .keys()
                    .map(|(ticker, mic)| crate::quote_book::key(ticker, mic))
                    .collect(),
            );
        }
        let loaded = map.len();
        self.book.set(map, enabled);
        crate::metrics::order_limits_reloaded(self.clock.now(), loaded);
        Ok(loaded)
    }

    /// Reloads the book every `refresh` until `shutdown` completes, and counts
    /// the companies by state every minute.
    pub async fn run_refresh(&self, shutdown: impl std::future::Future<Output = ()>) {
        let mut shutdown = std::pin::pin!(shutdown);
        let mut ticks: u64 = 0;
        let per_minute = (60 / self.settings.refresh.as_secs().max(1)).max(1);
        loop {
            if let Err(error) = self.reload().await {
                warn!(%error, "cannot read the active order limits; keeping the last known ones");
            }
            if ticks.is_multiple_of(per_minute) {
                if let Err(error) = self.sweep().await {
                    warn!(%error, "cannot count or sweep the order-trading companies");
                }
            }
            ticks += 1;
            tokio::select! {
                () = &mut shutdown => return,
                () = tokio::time::sleep(self.settings.refresh) => {}
            }
        }
    }

    /// Disables enabled companies that are no longer registered and updates
    /// the companies-by-state gauge.
    pub async fn sweep(&self) -> Result<(), OrderError> {
        let enabled: Vec<(String, String)> =
            sqlx::query_as("SELECT ticker, exchange_mic FROM order_companies WHERE enabled")
                .fetch_all(&self.pool)
                .await?;
        for (ticker, mic) in enabled {
            match self.signal.company(&ticker, &mic).await? {
                Some(company) => self.remember_currency(&ticker, &mic, Some(&company.currency)),
                None => {
                    self.disable(&ticker, &mic, "unregistered").await?;
                }
            }
        }
        let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
        for company in self.companies().await? {
            *counts.entry(company.state.as_str()).or_default() += 1;
        }
        crate::metrics::order_companies(&counts);
        Ok(())
    }

    /// Enables a registered company. `Ok(false)` when it already was.
    pub async fn enable(&self, ticker: &str, exchange_mic: &str) -> Result<bool, OrderError> {
        let Some(company) = self.signal.company(ticker, exchange_mic).await? else {
            return Err(OrderError::Unregistered(ticker.into(), exchange_mic.into()));
        };
        self.remember_currency(ticker, exchange_mic, Some(&company.currency));
        let now = self.clock.now();
        let changed = sqlx::query(
            "INSERT INTO order_companies (ticker, exchange_mic, enabled, enabled_at, updated_at)
             VALUES ($1, $2, TRUE, $3, $3)
             ON CONFLICT (ticker, exchange_mic) DO UPDATE
                 SET enabled = TRUE, enabled_at = $3, disabled_at = NULL,
                     disabled_reason = NULL, updated_at = $3
                 WHERE NOT order_companies.enabled",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(now)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0;
        if changed {
            info!(%ticker, %exchange_mic, "order trading enabled");
            self.refresh_after_write().await;
            if let Err(error) = self
                .request_run(ticker, exchange_mic, super::runs::RunTrigger::Enabled)
                .await
            {
                warn!(%ticker, %exchange_mic, %error, "cannot queue the first order-limit run");
            }
        }
        Ok(changed)
    }

    /// Disables a company (`reason` `owner` or `unregistered`). Its versions
    /// stay; its limits leave the book. `Ok(false)` when it was not enabled.
    pub async fn disable(
        &self,
        ticker: &str,
        exchange_mic: &str,
        reason: &str,
    ) -> Result<bool, OrderError> {
        let now = self.clock.now();
        let changed = sqlx::query(
            "UPDATE order_companies
             SET enabled = FALSE, disabled_at = $3, disabled_reason = $4, updated_at = $3
             WHERE ticker = $1 AND exchange_mic = $2 AND enabled",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .bind(now)
        .bind(reason)
        .execute(&self.pool)
        .await?
        .rows_affected()
            > 0;
        if changed {
            info!(%ticker, %exchange_mic, %reason, "order trading disabled");
            self.refresh_after_write().await;
        }
        self.cancel_runs(ticker, exchange_mic, &format!("company_{reason}"))
            .await;
        Ok(changed)
    }

    async fn refresh_after_write(&self) {
        if let Err(error) = self.reload().await {
            warn!(%error, "cannot read the active order limits after a change; the refresh loop will");
        }
    }

    /// Whether the company is enabled for order trading.
    pub async fn is_enabled(&self, ticker: &str, exchange_mic: &str) -> Result<bool, sqlx::Error> {
        self.enabled(ticker, exchange_mic).await
    }

    async fn enabled(&self, ticker: &str, exchange_mic: &str) -> Result<bool, sqlx::Error> {
        Ok(sqlx::query_scalar::<_, bool>(
            "SELECT enabled FROM order_companies WHERE ticker = $1 AND exchange_mic = $2",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .fetch_optional(&self.pool)
        .await?
        .unwrap_or(false))
    }

    /// The company's order history as of `as_of`. With `fetch_moves`, the
    /// minute-bar moves of included orders that are not cached yet are read
    /// from the bar source and cached (a transient failure is not cached).
    pub async fn history(
        &self,
        ticker: &str,
        exchange_mic: &str,
        as_of: DateTime<Utc>,
        fetch_moves: bool,
    ) -> Result<History, OrderError> {
        self.build_history(ticker, exchange_mic, as_of, fetch_moves, None)
            .await
    }

    /// The history the checks of `limits` replay: [`OrderLimits::history`],
    /// and with a day total also the minute-bar moves after the
    /// announcements it would have bought on days with several (only those,
    /// so a company with hundreds of such orders costs a few requests).
    async fn history_for(
        &self,
        ticker: &str,
        exchange_mic: &str,
        as_of: DateTime<Utc>,
        limits: &Limits,
    ) -> Result<History, OrderError> {
        self.build_history(ticker, exchange_mic, as_of, true, Some(limits))
            .await
    }

    async fn build_history(
        &self,
        ticker: &str,
        exchange_mic: &str,
        as_of: DateTime<Utc>,
        fetch_moves: bool,
        limits: Option<&Limits>,
    ) -> Result<History, OrderError> {
        let company = self.signal.company(ticker, exchange_mic).await?;
        let home = company
            .as_ref()
            .and_then(|c| Currency::new(&c.currency))
            .unwrap_or(Currency::SEK);
        let announcements = self
            .signal
            .order_announcements(ticker, exchange_mic, as_of)
            .await?;
        let report_days = self
            .signal
            .report_reaction_days(ticker, exchange_mic, as_of)
            .await?;
        let mut moves = self.cached_moves(ticker, exchange_mic).await?;
        let sessions = self.sessions.get();
        let closed_by = |day| match sessions.day(exchange_mic, day) {
            Day::Trading(window) => window.close <= as_of,
            Day::Closed | Day::Unknown => false,
        };
        let history = assemble(as_of, home, &announcements, &report_days, &moves, closed_by);
        let Some(bars) = self.bars.as_ref().filter(|_| fetch_moves) else {
            return Ok(history);
        };
        let bought_in_days = limits
            .filter(|l| l.min_day_value.is_some())
            .map(|l| replay(l, &history))
            .unwrap_or_default()
            .into_iter()
            .map(|(row, _)| row)
            .filter(|row| row.only_several);
        let missing: Vec<(String, DateTime<Utc>)> = history
            .included()
            .chain(bought_in_days)
            .filter(|row| row.value.is_some() && !moves.contains_key(&row.news_id))
            .map(|row| (row.news_id.clone(), row.published_at))
            .collect();
        if missing.is_empty() {
            return Ok(history);
        }
        let settings = SimSettings {
            hold: Duration::from_secs(120 * 60),
            horizons: move_horizons(),
            close_buffer: self.settings.close_buffer,
            retry_pause: Duration::from_secs(1),
        };
        let now = self.clock.now();
        for (news_id, published_at) in missing {
            if before_minute_bars(published_at, now, self.settings.bars_max_age) {
                let post = PostMoves {
                    outcome: TradeOutcome::NoHistory.as_str().to_owned(),
                    entry_at: None,
                    moves: Vec::new(),
                };
                self.cache_moves(ticker, exchange_mic, &news_id, published_at, &post)
                    .await?;
                moves.insert(news_id, post);
                continue;
            }
            let trade = simulate(
                bars.as_ref(),
                &sessions,
                ticker,
                exchange_mic,
                published_at,
                &settings,
            )
            .await;
            if trade.outcome == TradeOutcome::BarsError {
                warn!(%ticker, %exchange_mic, %news_id, detail = ?trade.detail, "cannot read the minute bars after an order; tried again next time");
                continue;
            }
            let post = PostMoves {
                outcome: trade.outcome.as_str().to_owned(),
                entry_at: trade.entry.map(|e| e.at),
                moves: trade
                    .observations
                    .iter()
                    .filter_map(|o| {
                        Some(PostMove {
                            horizon: o.horizon.clone(),
                            at: o.observed_at?,
                            pct: o.pnl_pct?,
                        })
                    })
                    .collect(),
            };
            self.cache_moves(ticker, exchange_mic, &news_id, published_at, &post)
                .await?;
            moves.insert(news_id, post);
        }
        Ok(assemble(
            as_of,
            home,
            &announcements,
            &report_days,
            &moves,
            |day| match sessions.day(exchange_mic, day) {
                Day::Trading(window) => window.close <= as_of,
                Day::Closed | Day::Unknown => false,
            },
        ))
    }

    async fn cached_moves(
        &self,
        ticker: &str,
        exchange_mic: &str,
    ) -> Result<HashMap<String, PostMoves>, sqlx::Error> {
        let rows: Vec<(String, String, Option<DateTime<Utc>>, Value)> = sqlx::query_as(
            "SELECT news_id, outcome, entry_at, moves FROM order_announcement_moves
             WHERE ticker = $1 AND exchange_mic = $2",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(|(news_id, outcome, entry_at, moves)| {
                let moves: Vec<PostMove> = serde_json::from_value(moves).ok()?;
                Some((
                    news_id,
                    PostMoves {
                        outcome,
                        entry_at,
                        moves,
                    },
                ))
            })
            .collect())
    }

    async fn cache_moves(
        &self,
        ticker: &str,
        exchange_mic: &str,
        news_id: &str,
        published_at: DateTime<Utc>,
        moves: &PostMoves,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO order_announcement_moves
                 (news_id, ticker, exchange_mic, published_at, outcome, entry_at, moves, computed_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (news_id) DO NOTHING",
        )
        .bind(news_id)
        .bind(ticker)
        .bind(exchange_mic)
        .bind(published_at)
        .bind(&moves.outcome)
        .bind(moves.entry_at)
        .bind(serde_json::to_value(&moves.moves).unwrap_or(Value::Null))
        .bind(self.clock.now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Stores and checks limits the agent proposes for an enabled company;
    /// they become active when every check passes (held while the owner's
    /// override is active), else they are rejected and the active version
    /// stays.
    pub async fn propose(
        &self,
        ticker: &str,
        exchange_mic: &str,
        proposed: ProposedLimits,
    ) -> Result<Stored, OrderError> {
        if !self.enabled(ticker, exchange_mic).await? {
            return Err(OrderError::NotEnabled(ticker.into(), exchange_mic.into()));
        }
        let now = self.clock.now();
        let history = self
            .history_for(ticker, exchange_mic, now, &proposed.limits)
            .await?;
        let report = check(&proposed.limits, &history, &self.settings.checks);
        self.store(ticker, exchange_mic, Origin::Agent, proposed, report)
            .await
    }

    /// Sets the owner's override: it activates at once after the value-range
    /// checks, without the history checks.
    pub async fn set_override(
        &self,
        ticker: &str,
        exchange_mic: &str,
        proposed: ProposedLimits,
    ) -> Result<Stored, OrderError> {
        if !self.enabled(ticker, exchange_mic).await? {
            return Err(OrderError::NotEnabled(ticker.into(), exchange_mic.into()));
        }
        let report = check_ranges(
            &proposed.limits,
            &self.settings.checks,
            self.clock.now().date_naive(),
        );
        if !report.outcome.activates() {
            crate::metrics::order_limit_checked(report.outcome.as_str());
            return Err(OrderError::OutOfRange(Box::new(report)));
        }
        self.store(ticker, exchange_mic, Origin::Override, proposed, report)
            .await
    }

    async fn lock_company(
        tx: &mut Transaction<'_, Postgres>,
        ticker: &str,
        exchange_mic: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "SELECT 1 FROM order_companies WHERE ticker = $1 AND exchange_mic = $2 FOR UPDATE",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn store(
        &self,
        ticker: &str,
        exchange_mic: &str,
        origin: Origin,
        proposed: ProposedLimits,
        report: CheckReport,
    ) -> Result<Stored, OrderError> {
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        Self::lock_company(&mut tx, ticker, exchange_mic).await?;
        let active_origin: Option<String> = sqlx::query_scalar(
            "SELECT origin FROM order_limit_versions
             WHERE ticker = $1 AND exchange_mic = $2 AND status = 'active'",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .fetch_optional(&mut *tx)
        .await?;
        let status = if !report.outcome.activates() {
            "rejected"
        } else if origin == Origin::Agent && active_origin.as_deref() == Some("override") {
            "held"
        } else {
            "active"
        };
        if status == "active" {
            sqlx::query(
                "UPDATE order_limit_versions SET status = 'superseded', status_changed_at = $3
                 WHERE ticker = $1 AND exchange_mic = $2 AND status = 'active'",
            )
            .bind(ticker)
            .bind(exchange_mic)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        let next: i32 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(version), 0) + 1 FROM order_limit_versions
             WHERE ticker = $1 AND exchange_mic = $2",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .fetch_one(&mut *tx)
        .await?;
        let limits = &proposed.limits;
        let row = sqlx::query(&format!(
            "INSERT INTO order_limit_versions
                 (ticker, exchange_mic, version, origin, unit, min_firm_value,
                  min_framework_value, hold_minutes, fx_rates, rationale, sources, proposed_by,
                  created_at, status, status_changed_at, min_day_value)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $13, $15)
             RETURNING {VERSION_COLUMNS}"
        ))
        .bind(ticker)
        .bind(exchange_mic)
        .bind(next)
        .bind(origin.as_str())
        .bind(limits.unit.as_str().to_owned())
        .bind(limits.min_firm_value)
        .bind(limits.min_framework_value)
        .bind(i32::try_from(limits.hold_minutes).unwrap_or(i32::MAX))
        .bind(serde_json::to_value(&limits.fx_rates).unwrap_or(Value::Null))
        .bind(&proposed.rationale)
        .bind(serde_json::to_value(&proposed.sources).unwrap_or(Value::Null))
        .bind(&proposed.proposed_by)
        .bind(now)
        .bind(status)
        .bind(limits.min_day_value)
        .fetch_one(&mut *tx)
        .await?;
        let version = version_of(&row)?;
        Self::insert_check(&mut tx, version.id, now, &report).await?;
        tx.commit().await?;
        crate::metrics::order_limit_checked(report.outcome.as_str());
        info!(
            %ticker, %exchange_mic, version = version.version, origin = origin.as_str(),
            outcome = report.outcome.as_str(), %status,
            failed = ?report.failed().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            "order limits stored"
        );
        self.refresh_after_write().await;
        Ok(Stored { version, report })
    }

    async fn insert_check(
        tx: &mut Transaction<'_, Postgres>,
        version_id: i64,
        now: DateTime<Utc>,
        report: &CheckReport,
    ) -> Result<(), sqlx::Error> {
        let count = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
        let (basis, horizon) = match &report.move_basis {
            Some(MoveBasis::PostEntry { horizon }) => (Some("post_entry"), Some(horizon.clone())),
            Some(MoveBasis::Daily) => (Some("daily"), None),
            None => (None, None),
        };
        let failed: Vec<String> = report.failed().iter().map(|c| c.name.clone()).collect();
        sqlx::query(
            "INSERT INTO order_limit_checks
                 (version_id, checked_at, as_of, outcome, in_sample, orders_total,
                  orders_with_value, orders_bought, bar_orders, move_basis, move_horizon, moves,
                  mean_move_pct, median_move_pct, worst_move_pct, largest_order, unconverted,
                  exclusions, checks, failed)
             VALUES ($1, $2, $3, $4, TRUE, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                     $16, $17, $18, $19)",
        )
        .bind(version_id)
        .bind(now)
        .bind(report.as_of)
        .bind(report.outcome.as_str())
        .bind(count(report.orders_total))
        .bind(count(report.orders_with_value))
        .bind(count(report.orders_bought))
        .bind(count(report.bar_orders))
        .bind(basis)
        .bind(horizon)
        .bind(count(report.moves))
        .bind(report.mean_move)
        .bind(report.median_move)
        .bind(report.worst_move)
        .bind(report.largest_order)
        .bind(count(report.unconverted))
        .bind(serde_json::to_value(&report.exclusions).unwrap_or(Value::Null))
        .bind(serde_json::to_value(&report.checks).unwrap_or(Value::Null))
        .bind(&failed)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Removes the owner's override and restores an agent version: the
    /// newest one that passed its checks while the override was in place
    /// (`held`), else the one that was active before the override (the newest
    /// `superseded` one that passed), never one from before the agent's last
    /// "no limits". It must still pass the value ranges today
    /// (`check_ranges`, the fixed rates' age included); otherwise nothing is
    /// active, and the failed range check is stored with it. A proposal
    /// rejected under the override restores nothing and blocks nothing, as a
    /// rejection without an override leaves the active version.
    pub async fn remove_override(
        &self,
        ticker: &str,
        exchange_mic: &str,
    ) -> Result<Option<Version>, OrderError> {
        let now = self.clock.now();
        let mut tx = self.pool.begin().await?;
        Self::lock_company(&mut tx, ticker, exchange_mic).await?;
        let removed = sqlx::query(&format!(
            "UPDATE order_limit_versions SET status = 'removed', status_changed_at = $3
             WHERE ticker = $1 AND exchange_mic = $2 AND status = 'active' AND origin = 'override'
             RETURNING {VERSION_COLUMNS}"
        ))
        .bind(ticker)
        .bind(exchange_mic)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(removed) = removed else {
            return Err(OrderError::NoOverride(ticker.into(), exchange_mic.into()));
        };
        let removed = version_of(&removed)?;
        let rows = sqlx::query(&format!(
            "SELECT {VERSION_COLUMNS},
                    (SELECT c.outcome FROM order_limit_checks c WHERE c.version_id = v.id
                     ORDER BY c.checked_at DESC, c.id DESC LIMIT 1) AS last_outcome
             FROM order_limit_versions v
             WHERE v.ticker = $1 AND v.exchange_mic = $2
             ORDER BY v.version DESC"
        ))
        .bind(ticker)
        .bind(exchange_mic)
        .fetch_all(&mut *tx)
        .await?;
        let mut versions = Vec::with_capacity(rows.len());
        for row in &rows {
            let last_outcome: Option<String> = row.try_get("last_outcome")?;
            versions.push((version_of(row)?, last_outcome.as_deref() == Some("passed")));
        }
        let declined_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT declined_at FROM order_companies WHERE ticker = $1 AND exchange_mic = $2",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
        let candidate = restore_candidate(&removed, &versions, declined_at);
        let mut restored = None;
        if let Some(version) = candidate {
            let ranges = check_ranges(&version.limits, &self.settings.checks, now.date_naive());
            if ranges.outcome.activates() {
                sqlx::query(
                    "UPDATE order_limit_versions SET status = 'active', status_changed_at = $2
                     WHERE id = $1",
                )
                .bind(version.id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                restored = Some(Version {
                    status: "active".to_owned(),
                    status_changed_at: now,
                    ..version
                });
            } else {
                Self::insert_check(&mut tx, version.id, now, &ranges).await?;
                crate::metrics::order_limit_checked(ranges.outcome.as_str());
                info!(
                    %ticker, %exchange_mic, version = version.version,
                    failed = ?ranges.failed().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
                    "the agent version to restore under the removed override fails its value ranges now; nothing is active"
                );
            }
        }
        tx.commit().await?;
        info!(%ticker, %exchange_mic, restored = ?restored.as_ref().map(|v| v.version), "order limits override removed");
        self.refresh_after_write().await;
        Ok(restored)
    }

    async fn versions(
        &self,
        ticker: &str,
        exchange_mic: &str,
    ) -> Result<Vec<Version>, sqlx::Error> {
        let rows = sqlx::query(&format!(
            "SELECT {VERSION_COLUMNS} FROM order_limit_versions
             WHERE ticker = $1 AND exchange_mic = $2 ORDER BY version DESC"
        ))
        .bind(ticker)
        .bind(exchange_mic)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(version_of).collect()
    }

    async fn latest_check(&self, version_id: i64) -> Result<Option<Value>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT to_jsonb(c) FROM order_limit_checks c WHERE version_id = $1
             ORDER BY checked_at DESC, id DESC LIMIT 1",
        )
        .bind(version_id)
        .fetch_optional(&self.pool)
        .await
    }

    fn state(
        enabled: bool,
        versions: &[Version],
        latest_outcome: Option<&str>,
        declined_at: Option<DateTime<Utc>>,
    ) -> CompanyState {
        if !enabled {
            return CompanyState::Disabled;
        }
        if let Some(active) = versions.iter().find(|v| v.status == "active") {
            return if active.origin == "override" {
                CompanyState::Override
            } else {
                CompanyState::Active
            };
        }
        let newest = versions.first().map(|v| v.created_at);
        if declined_at.is_some_and(|declined| newest.is_none_or(|created| declined >= created)) {
            return CompanyState::Declined;
        }
        match latest_outcome {
            None => CompanyState::NoLimits,
            Some("insufficient_history") => CompanyState::InsufficientHistory,
            Some(_) => CompanyState::Rejected,
        }
    }

    async fn summary(
        &self,
        ticker: String,
        exchange_mic: String,
        enabled: bool,
        declined_at: Option<DateTime<Utc>>,
    ) -> Result<(CompanySummary, Option<Version>, Option<Value>), sqlx::Error> {
        let versions = self.versions(&ticker, &exchange_mic).await?;
        let latest = versions.first().cloned();
        let latest_check = match &latest {
            Some(version) => self.latest_check(version.id).await?,
            None => None,
        };
        let outcome = latest_check
            .as_ref()
            .and_then(|c| c.get("outcome"))
            .and_then(Value::as_str);
        let state = Self::state(enabled, &versions, outcome, declined_at);
        let active = versions.into_iter().find(|v| v.status == "active");
        Ok((
            CompanySummary {
                ticker,
                exchange_mic,
                enabled,
                state,
                active,
            },
            latest,
            latest_check,
        ))
    }

    /// Every company that was ever enabled, with its state.
    pub async fn companies(&self) -> Result<Vec<CompanySummary>, sqlx::Error> {
        let rows: Vec<(String, String, bool, Option<DateTime<Utc>>)> = sqlx::query_as(
            "SELECT ticker, exchange_mic, enabled, declined_at FROM order_companies
             ORDER BY ticker, exchange_mic",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for (ticker, mic, enabled, declined_at) in rows {
            out.push(self.summary(ticker, mic, enabled, declined_at).await?.0);
        }
        Ok(out)
    }

    /// One company: state, active limits, latest checks and history (with
    /// the cached minute-bar moves only). `None` if it was never enabled.
    pub async fn company(
        &self,
        ticker: &str,
        exchange_mic: &str,
    ) -> Result<Option<CompanyView>, OrderError> {
        type CompanyRow = (bool, Option<String>, Option<DateTime<Utc>>, Option<String>);
        let row: Option<CompanyRow> = sqlx::query_as(
            "SELECT enabled, disabled_reason, declined_at, declined_reason FROM order_companies
             WHERE ticker = $1 AND exchange_mic = $2",
        )
        .bind(ticker)
        .bind(exchange_mic)
        .fetch_optional(&self.pool)
        .await?;
        let Some((enabled, disabled_reason, declined_at, declined_reason)) = row else {
            return Ok(None);
        };
        let (summary, latest, latest_check) = self
            .summary(
                ticker.to_owned(),
                exchange_mic.to_owned(),
                enabled,
                declined_at,
            )
            .await?;
        let declined_reason = declined_reason.filter(|_| summary.state == CompanyState::Declined);
        let history = self
            .history(ticker, exchange_mic, self.clock.now(), false)
            .await?;
        Ok(Some(CompanyView {
            summary,
            disabled_reason,
            declined_reason,
            latest,
            latest_check,
            history,
        }))
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use rust_decimal::Decimal;

    use super::*;

    #[test]
    fn an_order_older_than_the_minute_bars_is_not_asked_for() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 14, 0, 0).unwrap();
        let at = |y, m, d| Utc.with_ymd_and_hms(y, m, d, 9, 0, 0).unwrap();
        let window = Duration::from_secs(1_096 * 86_400);
        assert!(before_minute_bars(at(2022, 9, 30), now, window));
        assert!(before_minute_bars(at(2023, 12, 21), now, window));
        assert!(!before_minute_bars(at(2023, 12, 23), now, window));
        assert!(!before_minute_bars(at(2026, 12, 18), now, window));
    }

    #[test]
    fn proposed_limits_take_a_currency_or_mw_as_unit() {
        let proposed: ProposedLimits = serde_json::from_value(serde_json::json!({
            "unit": "MW",
            "min_firm_value": "300",
            "hold_minutes": 120,
            "rationale": "orders are stated in MW",
            "sources": ["owner"]
        }))
        .expect("limits in MW");
        assert_eq!(
            proposed.limits,
            Limits::new(Unit::Mw, Decimal::from(300), None, 120, Vec::new())
        );
        let json = serde_json::to_value(&proposed).expect("json");
        assert_eq!(json["unit"], "MW");
        assert_eq!(json["min_firm_value"], "300");
        assert_eq!(json["rationale"], "orders are stated in MW");
        let money: ProposedLimits = serde_json::from_value(serde_json::json!({
            "currency": "SEK", "min_firm_value": "20000000", "hold_minutes": 120,
            "rationale": "r", "sources": []
        }))
        .expect("an old proposal with currency");
        assert_eq!(money.limits.unit, Unit::Currency(Currency::SEK));
    }

    fn version(status: &str, origin: &str) -> Version {
        Version {
            id: 1,
            version: 1,
            origin: origin.into(),
            limits: Limits::new(
                Unit::Currency(Currency::SEK),
                Decimal::ONE,
                None,
                120,
                Vec::new(),
            ),
            rationale: String::new(),
            sources: Value::Null,
            proposed_by: None,
            created_at: Utc::now(),
            status: status.into(),
            status_changed_at: Utc::now(),
        }
    }

    fn at(minute: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_800_000_000 + minute * 60, 0).expect("instant")
    }

    fn v(number: i32, origin: &str, status: &str, created: i64, changed: i64) -> Version {
        Version {
            id: i64::from(number),
            version: number,
            created_at: at(created),
            status_changed_at: at(changed),
            ..version(status, origin)
        }
    }

    fn restored(
        removed: &Version,
        versions: &[(Version, bool)],
        declined: Option<i64>,
    ) -> Option<i32> {
        restore_candidate(removed, versions, declined.map(at)).map(|v| v.version)
    }

    #[test]
    fn removing_an_override_restores_what_was_active_before_it() {
        let a = v(3, "override", "removed", 20, 30);
        let versions = [
            (v(1, "agent", "superseded", 0, 10), true),
            (v(2, "agent", "superseded", 10, 20), true),
        ];
        assert_eq!(
            restored(&a, &versions, None),
            Some(2),
            "v2, not v1 that v2 replaced"
        );

        let with_rejection = [
            versions[0].clone(),
            versions[1].clone(),
            (v(4, "agent", "rejected", 25, 25), false),
        ];
        assert_eq!(restored(&a, &with_rejection, None), Some(2));

        let with_held = [
            versions[0].clone(),
            versions[1].clone(),
            (v(4, "agent", "held", 22, 22), true),
            (v(5, "agent", "held", 24, 24), true),
            (v(6, "agent", "rejected", 26, 26), false),
        ];
        assert_eq!(
            restored(&a, &with_held, None),
            Some(5),
            "the newest that passed under it"
        );
    }

    #[test]
    fn an_older_version_is_never_restored_after_a_failed_unset() {
        let versions = [
            (v(1, "agent", "superseded", 0, 10), true),
            (v(2, "agent", "superseded", 10, 20), false),
            (v(3, "override", "removed", 20, 30), true),
        ];
        let b = v(4, "override", "removed", 40, 50);
        assert_eq!(
            restored(&b, &versions, None),
            None,
            "v2 failed its ranges at the first unset; override B superseded nothing"
        );
        let a = v(3, "override", "removed", 20, 30);
        assert_eq!(
            restored(&a, &versions, None),
            None,
            "v2's latest check failed"
        );
    }

    #[test]
    fn a_chain_of_overrides_leads_back_to_the_agent_version_before_the_first() {
        let versions = [
            (v(1, "agent", "superseded", 0, 10), true),
            (v(2, "override", "superseded", 10, 20), true),
            (v(3, "agent", "held", 5, 5), true),
            (v(4, "agent", "held", 15, 15), false),
        ];
        let b = v(5, "override", "removed", 20, 30);
        assert_eq!(
            restored(&b, &versions, None),
            Some(1),
            "v3 is from before the chain, v4 has a failed check: the version before the first override"
        );
        assert_eq!(
            restored(&b, &versions, Some(12)),
            None,
            "nothing from before a no-limits answer"
        );
    }

    #[test]
    fn states() {
        let state = |enabled, versions: &[Version], outcome| {
            OrderLimits::state(enabled, versions, outcome, None)
        };
        assert_eq!(
            state(false, &[version("active", "agent")], None),
            CompanyState::Disabled
        );
        assert_eq!(state(true, &[], None), CompanyState::NoLimits);
        assert_eq!(
            state(
                true,
                &[version("rejected", "agent")],
                Some("insufficient_history")
            ),
            CompanyState::InsufficientHistory
        );
        assert_eq!(
            state(true, &[version("rejected", "agent")], Some("failed")),
            CompanyState::Rejected
        );
        assert_eq!(
            state(
                true,
                &[version("rejected", "agent"), version("active", "agent")],
                Some("failed")
            ),
            CompanyState::Active
        );
        assert_eq!(
            state(true, &[version("active", "override")], None),
            CompanyState::Override
        );
    }

    #[test]
    fn no_limits_from_the_agent_stands_until_a_newer_version() {
        let withdrawn = version("withdrawn", "agent");
        let after = Some(withdrawn.created_at + chrono::Duration::seconds(1));
        let before = Some(withdrawn.created_at - chrono::Duration::seconds(1));
        let state = OrderLimits::state;
        assert_eq!(state(true, &[], None, after), CompanyState::Declined);
        assert_eq!(
            state(
                true,
                std::slice::from_ref(&withdrawn),
                Some("passed"),
                after
            ),
            CompanyState::Declined
        );
        assert_eq!(
            state(
                true,
                &[version("rejected", "agent")],
                Some("failed"),
                before
            ),
            CompanyState::Rejected
        );
        assert_eq!(
            state(true, &[version("active", "override")], None, after),
            CompanyState::Override,
            "the owner's override outlives a no-limits answer"
        );
        assert_eq!(state(false, &[], None, after), CompanyState::Disabled);
    }
}
