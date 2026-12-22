use std::time::Duration;

use thiserror::Error;

use crate::profile::phase::{DailyWindow, Schedule};

/// How long a failed preparation waits before it is tried again.
pub const PREP_RETRY_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// A secret setting. Its `Debug` form never shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps `value`.
    pub fn new(value: impl Into<String>) -> Secret {
        Secret(value.into())
    }

    /// The secret itself, for the one place that uses it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// A setting that is missing or unreadable.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ConfigError {
    /// A required variable is not set.
    #[error("{0} is required")]
    Missing(&'static str),
    /// A duration could not be read.
    #[error("{name}: {source}")]
    Duration {
        /// The variable.
        name: &'static str,
        /// What was wrong.
        source: humantime::DurationError,
    },
    /// A number could not be read, or is out of range.
    #[error("{name}: `{value}` is not a valid number")]
    Number {
        /// The variable.
        name: &'static str,
        /// What it held.
        value: String,
    },
    /// `HOLD` is zero or longer than a trading day.
    #[error("HOLD must be above zero and at most 24h")]
    Hold,
    /// `REPLAY_MAX_AGE` is below `MAX_RELEASE_AGE`.
    #[error("REPLAY_MAX_AGE must not be below MAX_RELEASE_AGE")]
    ReplayAge,
    /// `OBS_HORIZONS` is not a list of durations and `close`, sorted, with `close` last.
    #[error("OBS_HORIZONS `{0}` is not a sorted list of durations, optionally ending in close")]
    Horizons(String),
    /// An `ANALYST_TICKERS` entry is not `TICKER:MIC`.
    #[error("ANALYST_TICKERS entry `{0}` is not TICKER:MIC")]
    Ticker(String),
    /// A duration that must be above zero is zero.
    #[error("{0} must be above zero")]
    Positive(&'static str),
    /// The dynamic refresh interval or daily window is not usable.
    #[error("{0}")]
    Schedule(String),
    /// `QUOTE_STREAM_URL` is not a `ws://` URL.
    #[error("QUOTE_STREAM_URL `{0}` is not a ws:// URL")]
    QuoteStreamUrl(String),
}

/// The analyst's settings, read from the environment (see the crate README).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The analyst's own database.
    pub database_url: String,
    /// Signal's database, opened read-only.
    pub signal_database_url: String,
    /// Kafka bootstrap servers; the notes consumer needs them.
    pub kafka_brokers: String,
    /// How long before a report its preparation starts.
    pub prep_lead: Duration,
    /// A preparation that cannot finish this long before the report is not started.
    pub prep_min_lead: Duration,
    /// The most preparations running at once.
    pub prep_max_concurrent: u32,
    /// The most preparations started for one report in one cycle.
    pub prep_max_attempts: u32,
    /// The first pause of all Claude Jobs after a usage limit (`RATE_LIMIT_PAUSE`), doubled per
    /// consecutive limit.
    pub rate_limit_pause: Duration,
    /// The longest backoff pause (`RATE_LIMIT_PAUSE_MAX`).
    pub rate_limit_pause_max: Duration,
    /// How often the scheduler reads the schedule.
    pub scheduler_tick: Duration,
    /// When not empty, only these `(ticker, exchange_mic)` pairs are scheduled.
    pub analyst_tickers: Vec<(String, String)>,
    /// How long a kernel may run on a release.
    pub kernel_deadline: Duration,
    /// The Kafka topic of report notes.
    pub notes_topic: String,
    /// The Kafka topic report releases arrive on.
    pub special_events_topic: String,
    /// The Kafka topic the analyst's decisions are produced on.
    pub decisions_topic: String,
    /// A release published longer ago than this is recorded as `stale` and never traded.
    pub max_release_age: Duration,
    /// A release published longer ago than this when consumed is too old: it starts no
    /// profile run and writes no decision (`REPLAY_MAX_AGE`, never below `max_release_age`).
    pub replay_max_age: Duration,
    /// How long a simulated trade is held, in trading time.
    pub hold: Duration,
    /// When, after entry, the bid is observed.
    pub obs_horizons: Vec<Horizon>,
    /// The end of continuous trading is this long before the close.
    pub close_buffer: Duration,
    /// How long the entry quote is retried before the trade has no entry.
    pub entry_max_wait: Duration,
    /// The most quote requests in flight at once.
    pub quote_concurrency: u32,
    /// Base URL of `saxo-stream`'s internal quote endpoint.
    pub saxo_quotes_url: String,
    /// The Kafka topic simulated trades are produced on.
    pub trades_topic: String,
    /// The WebSocket `saxo-stream` streams quotes on (`QUOTE_STREAM_URL`).
    pub quote_stream_url: String,
    /// The stream counts as unhealthy when no `saxo-stream` heartbeat arrived
    /// for this long (`QUOTE_STREAM_HEARTBEAT_TIMEOUT`).
    pub quote_stream_heartbeat_timeout: Duration,
    /// A quote fetched by request is used only if Saxo's timestamp on it is at
    /// most this old (`QUOTE_MAX_AGE`).
    pub quote_max_age: Duration,
    /// Instruments with a report due within this long are watched (`WATCH_LEAD`).
    pub watch_lead: Duration,
    /// The preparation Job image; unset means no Job is started (`PREP_IMAGE`).
    pub prep_image: Option<String>,
    /// The namespace the preparation Jobs run in (`PREP_NAMESPACE`).
    pub prep_namespace: String,
    /// How long a preparation Job may run (`PREP_TIMEOUT`, seconds or a duration).
    pub prep_timeout: Duration,
    /// Where a preparation Job uploads its kernel (`PREP_UPLOAD_URL`); required with `PREP_IMAGE`.
    pub prep_upload_url: Option<String>,
    /// A preparation Job's CPU request (`PREP_CPU_REQUEST`).
    pub prep_cpu_request: String,
    /// A preparation Job's memory request (`PREP_MEMORY_REQUEST`).
    pub prep_memory_request: String,
    /// A preparation Job's memory limit (`PREP_MEMORY_LIMIT`).
    pub prep_memory_limit: String,
    /// The port of the HTTP API: probes and kernel uploads (`API_PORT`).
    pub api_port: u16,
    /// How long the code of a finished kernel is kept (`KERNEL_CODE_RETENTION`).
    pub kernel_code_retention: Duration,
    /// The most profile Jobs at once, apart from the preparations
    /// (`PROFILE_MAX_CONCURRENT`).
    pub profile_max_concurrent: u32,
    /// A static profile older than this is rebuilt when its company is
    /// registered again (`PROFILE_STATIC_MAX_AGE`).
    pub profile_static_max_age: Duration,
    /// The model of a static profile Job (`PROFILE_STATIC_MODEL`).
    pub profile_static_model: String,
    /// The Claude Code budget of a static profile Job, in USD
    /// (`PROFILE_STATIC_BUDGET_USD`).
    pub profile_static_budget_usd: String,
    /// The turn limit of a static profile Job (`PROFILE_STATIC_MAX_TURNS`).
    pub profile_static_max_turns: u32,
    /// How long a static profile Job may run (`PROFILE_STATIC_TIMEOUT`).
    pub profile_static_timeout: Duration,
    /// Where a profile Job uploads its facts (`PROFILE_UPLOAD_URL`); by default
    /// `PREP_UPLOAD_URL` with `/kernels` replaced by `/profiles`.
    pub profile_upload_url: Option<String>,
    /// How often the profile scheduler looks for a free slot (`PROFILE_TICK`),
    /// besides when a run is queued.
    pub profile_tick: Duration,
    /// The Kafka topic of company registrations (`TICKERS_TOPIC`).
    pub tickers_topic: String,
    /// The loopback-only port of the admin API (`ADMIN_PORT`): the profile
    /// triggers and the test runs; never the API port.
    pub admin_port: u16,
    /// The most test runs active at once, apart from live preparations
    /// (`TEST_MAX_CONCURRENT`).
    pub test_max_concurrent: u32,
    /// Where MFN's feeds are read from, for the report text of a test run
    /// (`MFN_BASE_URL`).
    pub mfn_base_url: String,
    /// The Linear key the service files data requests with (`LINEAR_API_KEY`).
    /// Unset: requests are stored and not filed. Never passed to a Job.
    pub linear_api_key: Option<Secret>,
    /// Linear's GraphQL endpoint (`LINEAR_API_URL`).
    pub linear_api_url: String,
    /// The Linear team the data request issues are filed in (`PROFILE_REQUEST_TEAM`).
    pub profile_request_team: String,
    /// Who the issues are assigned to, a display name or user id
    /// (`PROFILE_REQUEST_ASSIGNEE`).
    pub profile_request_assignee: String,
    /// The most new issues in 24 hours (`PROFILE_REQUEST_MAX_NEW_PER_DAY`).
    pub profile_request_max_new_per_day: u32,
    /// Whether the dynamic profile is refreshed (`PROFILE_DYNAMIC_ENABLED`):
    /// the schedule and the event-driven refresh. Needs [`Config::profiles_enabled`],
    /// and stays off until the preparation image holds `PROFILE_MODE=dynamic`.
    pub profile_dynamic_enabled: bool,
    /// How often every company's dynamic profile is refreshed, in whole days
    /// (`PROFILE_DYNAMIC_INTERVAL`).
    pub profile_dynamic_interval: Duration,
    /// The hours of the Europe/Stockholm day scheduled refreshes are placed in
    /// (`PROFILE_DAILY_WINDOW`, `HH:MM-HH:MM`).
    pub profile_daily_window: DailyWindow,
    /// Whether an announcement that reads like a board or management change
    /// queues a refresh of that section (`PROFILE_EVENT_REFRESH`).
    pub profile_event_refresh: bool,
    /// The model of a dynamic or section profile Job (`PROFILE_DYNAMIC_MODEL`).
    pub profile_dynamic_model: String,
    /// The Claude Code budget of a dynamic or section Job, in USD
    /// (`PROFILE_DYNAMIC_BUDGET_USD`).
    pub profile_dynamic_budget_usd: String,
    /// The turn limit of a dynamic or section Job (`PROFILE_DYNAMIC_MAX_TURNS`).
    pub profile_dynamic_max_turns: u32,
    /// How long a dynamic or section Job may run (`PROFILE_DYNAMIC_TIMEOUT`).
    pub profile_dynamic_timeout: Duration,
    /// Over how long the refreshes missed during downtime are spread
    /// (`PROFILE_CATCHUP_SPREAD`).
    pub profile_catchup_spread: Duration,
    /// The thresholds of the order limit checks (`ORDER_*`).
    pub order_checks: crate::orders::checks::CheckSettings,
    /// How often the active order limits are read again (`ORDER_LIMITS_REFRESH`).
    pub order_limits_refresh: Duration,
    /// How far back Saxo serves minute bars (`ORDER_BARS_MAX_AGE`, 36 months):
    /// an older order's moves are not asked for.
    pub order_bars_max_age: Duration,
    /// The most order-limit Jobs at once, apart from the other Jobs
    /// (`ORDER_LIMITS_MAX_CONCURRENT`).
    pub order_limits_max_concurrent: u32,
    /// The model of an order-limit Job (`ORDER_LIMITS_MODEL`; by default the
    /// static profile's, `PROFILE_STATIC_MODEL`).
    pub order_limits_model: String,
    /// The Claude Code budget of an order-limit Job, in USD
    /// (`ORDER_LIMITS_BUDGET_USD`).
    pub order_limits_budget_usd: String,
    /// The turn limit of an order-limit Job (`ORDER_LIMITS_MAX_TURNS`).
    pub order_limits_max_turns: u32,
    /// How long an order-limit Job may run (`ORDER_LIMITS_TIMEOUT`).
    pub order_limits_timeout: Duration,
    /// Where an order-limit Job uploads (`ORDER_LIMITS_UPLOAD_URL`); by
    /// default `PREP_UPLOAD_URL` with `/kernels` replaced by `/order-limits`.
    pub order_limits_upload_url: Option<String>,
    /// How often the order-limit scheduler looks for a free slot
    /// (`ORDER_LIMITS_TICK`), besides when a run is queued.
    pub order_limits_tick: Duration,
}

/// The warnings to log once at startup about retired settings that are still
/// set (read through `lookup`) and no longer have an effect.
pub fn retired_settings(lookup: impl Fn(&str) -> Option<String>) -> Vec<&'static str> {
    let set = |name: &str| lookup(name).is_some_and(|value| !value.trim().is_empty());
    let mut warnings = Vec::new();
    if set("PROFILE_ENABLED") {
        warnings.push(
            "PROFILE_ENABLED no longer has an effect and is ignored: profile runs are on whenever PREP_IMAGE is set",
        );
    }
    warnings
}

/// When, after entry, the bid is observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Horizon {
    /// This long after entry.
    After(Duration),
    /// The end of continuous trading (the close minus the buffer).
    Close,
}

impl Horizon {
    /// The horizon as stored in `sim_observations.horizon`, like `5m` or `close`.
    pub fn label(&self) -> String {
        match self {
            Horizon::After(d) if d.as_secs() % 60 == 0 && d.subsec_nanos() == 0 => {
                format!("{}m", d.as_secs() / 60)
            }
            Horizon::After(d) if d.subsec_nanos() == 0 => format!("{}s", d.as_secs()),
            Horizon::After(d) => format!("{}ms", d.as_millis()),
            Horizon::Close => "close".to_owned(),
        }
    }
}

/// Parses `1m,5m,close`: durations in ascending order, `close` only last.
pub fn parse_horizons(text: &str) -> Result<Vec<Horizon>, ConfigError> {
    let bad = || ConfigError::Horizons(text.to_owned());
    let mut horizons: Vec<Horizon> = Vec::new();
    for token in text.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let horizon = if token == "close" {
            Horizon::Close
        } else {
            let d = humantime::parse_duration(token).map_err(|_| bad())?;
            if d.is_zero() {
                return Err(bad());
            }
            Horizon::After(d)
        };
        match (horizons.last(), &horizon) {
            (Some(Horizon::Close), _) => return Err(bad()),
            (Some(Horizon::After(previous)), Horizon::After(d)) if d <= previous => {
                return Err(bad())
            }
            _ => {}
        }
        horizons.push(horizon);
    }
    Ok(horizons)
}

impl Config {
    /// Whether profile runs are queued and started: always when the analyst can
    /// start Jobs (`PREP_IMAGE`) and profile Jobs have an upload URL.
    pub fn profiles_enabled(&self) -> bool {
        self.prep_image.is_some() && self.profile_upload_url.is_some()
    }

    /// Reads the settings from the process environment.
    pub fn from_env() -> Result<Config, ConfigError> {
        Config::from_lookup(|name| std::env::var(name).ok())
    }

    /// Reads the settings through `lookup`, so tests need no environment.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Config, ConfigError> {
        let text = |name: &'static str| {
            lookup(name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let required = |name: &'static str| text(name).ok_or(ConfigError::Missing(name));
        let duration = |name: &'static str, default: &str| {
            humantime::parse_duration(&text(name).unwrap_or_else(|| default.to_owned()))
                .map_err(|source| ConfigError::Duration { name, source })
        };
        let positive = |name: &'static str, value: Duration| {
            if value.is_zero() {
                Err(ConfigError::Positive(name))
            } else {
                Ok(value)
            }
        };
        let budget = |name: &'static str, default: &str| match text(name) {
            None => Ok(default.to_owned()),
            Some(value) => match value.parse::<f64>() {
                Ok(usd) if usd.is_finite() && usd > 0.0 => Ok(value),
                _ => Err(ConfigError::Number { name, value }),
            },
        };
        let number = |name: &'static str, default: u32| match text(name) {
            None => Ok(default),
            Some(value) => value
                .parse::<u32>()
                .ok()
                .filter(|n| *n >= 1)
                .ok_or(ConfigError::Number { name, value }),
        };
        let flag = |name: &'static str, default: bool| match text(name).as_deref() {
            None => Ok(default),
            Some("true" | "1" | "yes") => Ok(true),
            Some("false" | "0" | "no") => Ok(false),
            Some(value) => Err(ConfigError::Number {
                name,
                value: value.to_owned(),
            }),
        };
        let daily_window = || {
            text("PROFILE_DAILY_WINDOW")
                .unwrap_or_else(|| "00:00-24:00".to_owned())
                .parse::<DailyWindow>()
                .map_err(|error| ConfigError::Schedule(format!("PROFILE_DAILY_WINDOW: {error}")))
        };
        let port = |name: &'static str, default: u16| match text(name) {
            None => Ok(default),
            Some(value) => value
                .parse::<u16>()
                .ok()
                .filter(|port| *port > 0)
                .ok_or(ConfigError::Number { name, value }),
        };
        let api_port = port("API_PORT", 8081)?;
        let admin_port = port("ADMIN_PORT", 8082)?;
        if admin_port == api_port {
            return Err(ConfigError::Number {
                name: "ADMIN_PORT",
                value: admin_port.to_string(),
            });
        }
        Ok(Config {
            database_url: required("DATABASE_URL")?,
            signal_database_url: required("SIGNAL_DATABASE_URL")?,
            kafka_brokers: required("KAFKA_BROKERS")?,
            prep_lead: duration("PREP_LEAD", "12h")?,
            prep_min_lead: duration("PREP_MIN_LEAD", "1h")?,
            prep_max_concurrent: number("PREP_MAX_CONCURRENT", 2)?,
            prep_max_attempts: number("PREP_MAX_ATTEMPTS", 3)?,
            rate_limit_pause: duration("RATE_LIMIT_PAUSE", "30m")?,
            rate_limit_pause_max: duration("RATE_LIMIT_PAUSE_MAX", "5h")?,
            scheduler_tick: duration("SCHEDULER_TICK", "60s")?,
            analyst_tickers: parse_tickers(&text("ANALYST_TICKERS").unwrap_or_default())?,
            kernel_deadline: duration("KERNEL_DEADLINE", "50ms")?,
            notes_topic: text("NOTES_TOPIC").unwrap_or_else(|| "analyst.notes".to_owned()),
            special_events_topic: text("SPECIAL_EVENTS_TOPIC")
                .unwrap_or_else(|| "special.events".to_owned()),
            decisions_topic: text("DECISIONS_TOPIC")
                .unwrap_or_else(|| "analyst.decisions".to_owned()),
            max_release_age: duration("MAX_RELEASE_AGE", "15m")?,
            replay_max_age: {
                let replay = duration("REPLAY_MAX_AGE", "7d")?;
                if replay < duration("MAX_RELEASE_AGE", "15m")? {
                    return Err(ConfigError::ReplayAge);
                }
                replay
            },
            hold: {
                let hold = duration("HOLD", "2h")?;
                if hold.is_zero() || hold > Duration::from_secs(24 * 3600) {
                    return Err(ConfigError::Hold);
                }
                hold
            },
            obs_horizons: parse_horizons(
                &text("OBS_HORIZONS").unwrap_or_else(|| "1m,5m,15m,30m,60m,close".to_owned()),
            )?,
            close_buffer: duration("CLOSE_BUFFER", "5m")?,
            entry_max_wait: duration("ENTRY_MAX_WAIT", "5m")?,
            quote_concurrency: number("QUOTE_CONCURRENCY", 8)?,
            saxo_quotes_url: text("SAXO_QUOTES_URL").unwrap_or_else(|| {
                "http://saxo-quotes.chronicle.svc.cluster.local:8080".to_owned()
            }),
            trades_topic: text("TRADES_TOPIC").unwrap_or_else(|| "analyst.trades".to_owned()),
            quote_stream_url: {
                let url = text("QUOTE_STREAM_URL").unwrap_or_else(|| {
                    "ws://saxo-quotes.chronicle.svc.cluster.local:8080/quotes/stream".to_owned()
                });
                if !url.starts_with("ws://") {
                    return Err(ConfigError::QuoteStreamUrl(url));
                }
                url
            },
            quote_stream_heartbeat_timeout: positive(
                "QUOTE_STREAM_HEARTBEAT_TIMEOUT",
                duration("QUOTE_STREAM_HEARTBEAT_TIMEOUT", "3s")?,
            )?,
            quote_max_age: positive("QUOTE_MAX_AGE", duration("QUOTE_MAX_AGE", "1h")?)?,
            watch_lead: positive("WATCH_LEAD", duration("WATCH_LEAD", "12h")?)?,
            prep_image: text("PREP_IMAGE"),
            prep_namespace: text("PREP_NAMESPACE").unwrap_or_else(|| "analyst".to_owned()),
            prep_timeout: {
                let value = text("PREP_TIMEOUT").unwrap_or_else(|| "30m".to_owned());
                let timeout = match value.parse::<u64>() {
                    Ok(secs) => Duration::from_secs(secs),
                    Err(_) => humantime::parse_duration(&value).map_err(|source| {
                        ConfigError::Duration {
                            name: "PREP_TIMEOUT",
                            source,
                        }
                    })?,
                };
                positive("PREP_TIMEOUT", timeout)?
            },
            prep_upload_url: match (text("PREP_IMAGE"), text("PREP_UPLOAD_URL")) {
                (Some(_), None) => return Err(ConfigError::Missing("PREP_UPLOAD_URL")),
                (_, url) => url,
            },
            prep_cpu_request: text("PREP_CPU_REQUEST").unwrap_or_else(|| "1".to_owned()),
            prep_memory_request: text("PREP_MEMORY_REQUEST").unwrap_or_else(|| "2Gi".to_owned()),
            prep_memory_limit: text("PREP_MEMORY_LIMIT").unwrap_or_else(|| "4Gi".to_owned()),
            kernel_code_retention: positive(
                "KERNEL_CODE_RETENTION",
                duration("KERNEL_CODE_RETENTION", "30d")?,
            )?,
            api_port,
            profile_max_concurrent: number("PROFILE_MAX_CONCURRENT", 1)?,
            profile_static_max_age: positive(
                "PROFILE_STATIC_MAX_AGE",
                duration("PROFILE_STATIC_MAX_AGE", "365d")?,
            )?,
            profile_static_model: text("PROFILE_STATIC_MODEL").unwrap_or_else(|| "opus".to_owned()),
            profile_static_budget_usd: match text("PROFILE_STATIC_BUDGET_USD") {
                None => "10".to_owned(),
                Some(value) => match value.parse::<f64>() {
                    Ok(usd) if usd.is_finite() && usd > 0.0 => value,
                    _ => {
                        return Err(ConfigError::Number {
                            name: "PROFILE_STATIC_BUDGET_USD",
                            value,
                        })
                    }
                },
            },
            profile_static_max_turns: number("PROFILE_STATIC_MAX_TURNS", 80)?,
            profile_static_timeout: positive(
                "PROFILE_STATIC_TIMEOUT",
                duration("PROFILE_STATIC_TIMEOUT", "45m")?,
            )?,
            profile_upload_url: text("PROFILE_UPLOAD_URL").or_else(|| {
                text("PREP_UPLOAD_URL").map(|url| match url.strip_suffix("/kernels") {
                    Some(base) => format!("{base}/profiles"),
                    None => url,
                })
            }),
            profile_tick: positive("PROFILE_TICK", duration("PROFILE_TICK", "10s")?)?,
            tickers_topic: text("TICKERS_TOPIC").unwrap_or_else(|| "company.tickers".to_owned()),
            admin_port,
            test_max_concurrent: number("TEST_MAX_CONCURRENT", 1)?,
            mfn_base_url: text("MFN_BASE_URL").unwrap_or_else(|| "https://mfn.se".to_owned()),
            linear_api_key: text("LINEAR_API_KEY").map(Secret::new),
            linear_api_url: text("LINEAR_API_URL")
                .unwrap_or_else(|| "https://api.linear.app/graphql".to_owned()),
            profile_request_team: text("PROFILE_REQUEST_TEAM")
                .unwrap_or_else(|| "NexusBoard".to_owned()),
            profile_request_assignee: text("PROFILE_REQUEST_ASSIGNEE")
                .unwrap_or_else(|| "Lasse Alm".to_owned()),
            profile_request_max_new_per_day: number("PROFILE_REQUEST_MAX_NEW_PER_DAY", 3)?,
            profile_dynamic_enabled: flag("PROFILE_DYNAMIC_ENABLED", false)?,
            profile_dynamic_interval: {
                let interval = duration("PROFILE_DYNAMIC_INTERVAL", "21d")?;
                Schedule::new(interval, daily_window()?).map_err(|error| {
                    ConfigError::Schedule(format!("PROFILE_DYNAMIC_INTERVAL: {error}"))
                })?;
                interval
            },
            profile_daily_window: daily_window()?,
            profile_event_refresh: flag("PROFILE_EVENT_REFRESH", true)?,
            profile_dynamic_model: text("PROFILE_DYNAMIC_MODEL")
                .unwrap_or_else(|| "sonnet".to_owned()),
            profile_dynamic_budget_usd: match text("PROFILE_DYNAMIC_BUDGET_USD") {
                None => "3".to_owned(),
                Some(value) => match value.parse::<f64>() {
                    Ok(usd) if usd.is_finite() && usd > 0.0 => value,
                    _ => {
                        return Err(ConfigError::Number {
                            name: "PROFILE_DYNAMIC_BUDGET_USD",
                            value,
                        })
                    }
                },
            },
            profile_dynamic_max_turns: number("PROFILE_DYNAMIC_MAX_TURNS", 60)?,
            profile_dynamic_timeout: positive(
                "PROFILE_DYNAMIC_TIMEOUT",
                duration("PROFILE_DYNAMIC_TIMEOUT", "30m")?,
            )?,
            profile_catchup_spread: positive(
                "PROFILE_CATCHUP_SPREAD",
                duration("PROFILE_CATCHUP_SPREAD", "4h")?,
            )?,
            order_checks: {
                let decimal = |name: &'static str| match text(name) {
                    None => Ok(rust_decimal::Decimal::ZERO),
                    Some(value) => value
                        .parse::<rust_decimal::Decimal>()
                        .map_err(|_| ConfigError::Number { name, value }),
                };
                let hold_min = number("ORDER_HOLD_MIN_MINUTES", 5)?;
                let hold_max = number("ORDER_HOLD_MAX_MINUTES", 480)?;
                if hold_max < hold_min {
                    return Err(ConfigError::Number {
                        name: "ORDER_HOLD_MAX_MINUTES",
                        value: hold_max.to_string(),
                    });
                }
                let fx_max_age = duration("ORDER_FX_MAX_AGE", "7d")?;
                crate::orders::checks::CheckSettings {
                    min_past_orders: number("ORDER_MIN_PAST_ORDERS", 5)?,
                    min_bought: number("ORDER_MIN_BOUGHT", 3)?,
                    min_mean_move_pct: decimal("ORDER_MIN_MEAN_MOVE_PCT")?,
                    min_median_move_pct: decimal("ORDER_MIN_MEDIAN_MOVE_PCT")?,
                    hold_min_minutes: hold_min,
                    hold_max_minutes: hold_max,
                    default_hold_minutes: u32::try_from(duration("HOLD", "2h")?.as_secs() / 60)
                        .unwrap_or(u32::MAX),
                    min_bar_orders: number("ORDER_MIN_BAR_ORDERS", 5)?,
                    fx_max_age_days: i64::try_from(fx_max_age.as_secs() / 86_400)
                        .unwrap_or(i64::MAX),
                    min_post_entry_moves: number("ORDER_MIN_POST_ENTRY_MOVES", 5)?,
                }
            },
            order_limits_refresh: positive(
                "ORDER_LIMITS_REFRESH",
                duration("ORDER_LIMITS_REFRESH", "1s")?,
            )?,
            order_bars_max_age: positive(
                "ORDER_BARS_MAX_AGE",
                duration("ORDER_BARS_MAX_AGE", "36months")?,
            )?,
            order_limits_max_concurrent: number("ORDER_LIMITS_MAX_CONCURRENT", 1)?,
            order_limits_model: text("ORDER_LIMITS_MODEL")
                .or_else(|| text("PROFILE_STATIC_MODEL"))
                .unwrap_or_else(|| "opus".to_owned()),
            order_limits_budget_usd: budget("ORDER_LIMITS_BUDGET_USD", "5")?,
            order_limits_max_turns: number("ORDER_LIMITS_MAX_TURNS", 60)?,
            order_limits_timeout: positive(
                "ORDER_LIMITS_TIMEOUT",
                duration("ORDER_LIMITS_TIMEOUT", "40m")?,
            )?,
            order_limits_upload_url: text("ORDER_LIMITS_UPLOAD_URL").or_else(|| {
                text("PREP_UPLOAD_URL").map(|url| match url.strip_suffix("/kernels") {
                    Some(base) => format!("{base}/order-limits"),
                    None => url,
                })
            }),
            order_limits_tick: positive(
                "ORDER_LIMITS_TICK",
                duration("ORDER_LIMITS_TICK", "10s")?,
            )?,
        })
    }
}

/// Parses `TICKER:MIC,TICKER:MIC`; empty entries are skipped.
pub fn parse_tickers(text: &str) -> Result<Vec<(String, String)>, ConfigError> {
    text.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| match entry.split_once(':') {
            Some((ticker, mic)) if !ticker.trim().is_empty() && !mic.trim().is_empty() => {
                Ok((ticker.trim().to_owned(), mic.trim().to_owned()))
            }
            _ => Err(ConfigError::Ticker(entry.to_owned())),
        })
        .collect()
}

#[cfg(test)]
mod order_settings_tests {
    use std::collections::HashMap;

    use super::*;

    fn with(pairs: &[(&'static str, &'static str)]) -> Result<Config, ConfigError> {
        let mut map: HashMap<&str, &str> = [
            ("DATABASE_URL", "postgres://a"),
            ("SIGNAL_DATABASE_URL", "postgres://b"),
            ("KAFKA_BROKERS", "kafka:9092"),
        ]
        .into_iter()
        .collect();
        map.extend(pairs.iter().copied());
        Config::from_lookup(move |name| map.get(name).map(|v| (*v).to_owned()))
    }

    #[test]
    fn every_order_threshold_is_a_setting() {
        let config = with(&[
            ("ORDER_MIN_PAST_ORDERS", "8"),
            ("ORDER_MIN_BOUGHT", "4"),
            ("ORDER_MIN_MEAN_MOVE_PCT", "0.5"),
            ("ORDER_MIN_MEDIAN_MOVE_PCT", "-1"),
            ("ORDER_HOLD_MIN_MINUTES", "10"),
            ("ORDER_HOLD_MAX_MINUTES", "300"),
            ("ORDER_MIN_BAR_ORDERS", "6"),
            ("ORDER_FX_MAX_AGE", "14d"),
            ("ORDER_MIN_POST_ENTRY_MOVES", "7"),
            ("ORDER_LIMITS_REFRESH", "2s"),
            ("ORDER_BARS_MAX_AGE", "24months"),
            ("HOLD", "90m"),
        ])
        .expect("valid");
        let c = &config.order_checks;
        assert_eq!((c.min_past_orders, c.min_bought), (8, 4));
        assert_eq!(c.min_mean_move_pct.to_string(), "0.5");
        assert_eq!(c.min_median_move_pct.to_string(), "-1");
        assert_eq!((c.hold_min_minutes, c.hold_max_minutes), (10, 300));
        assert_eq!((c.min_bar_orders, c.fx_max_age_days), (6, 14));
        assert_eq!((c.min_post_entry_moves, c.default_hold_minutes), (7, 90));
        assert_eq!(config.order_limits_refresh, Duration::from_secs(2));
        assert_eq!(
            config.order_bars_max_age,
            humantime::parse_duration("24months").expect("duration")
        );
    }

    #[test]
    fn bad_order_settings_are_refused() {
        assert!(with(&[("ORDER_MIN_MEAN_MOVE_PCT", "abc")]).is_err());
        assert!(with(&[
            ("ORDER_HOLD_MIN_MINUTES", "60"),
            ("ORDER_HOLD_MAX_MINUTES", "30")
        ])
        .is_err());
        assert!(with(&[("ORDER_LIMITS_REFRESH", "0s")]).is_err());
        assert!(with(&[("ORDER_BARS_MAX_AGE", "0s")]).is_err());
        assert!(with(&[("ORDER_BARS_MAX_AGE", "soon")]).is_err());
        assert!(with(&[("ORDER_MIN_BOUGHT", "0")]).is_err());
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn lookup(pairs: &[(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<&str, &str> = pairs.iter().copied().collect();
        move |name| map.get(name).map(|v| (*v).to_owned())
    }

    const REQUIRED: [(&str, &str); 3] = [
        ("DATABASE_URL", "postgres://a"),
        ("SIGNAL_DATABASE_URL", "postgres://b"),
        ("KAFKA_BROKERS", "kafka:9092"),
    ];

    #[test]
    fn defaults() {
        let config = Config::from_lookup(lookup(&REQUIRED)).expect("valid");
        assert_eq!(config.prep_lead, Duration::from_secs(12 * 3600));
        assert_eq!(config.prep_min_lead, Duration::from_secs(3600));
        assert_eq!(config.prep_max_concurrent, 2);
        assert_eq!(config.prep_max_attempts, 3);
        assert_eq!(config.scheduler_tick, Duration::from_secs(60));
        assert_eq!(config.kernel_deadline, Duration::from_millis(50));
        assert_eq!(config.notes_topic, "analyst.notes");
        assert_eq!(config.special_events_topic, "special.events");
        assert_eq!(config.decisions_topic, "analyst.decisions");
        assert_eq!(config.max_release_age, Duration::from_secs(15 * 60));
        assert_eq!(config.replay_max_age, Duration::from_secs(7 * 24 * 3600));
        assert!(config.analyst_tickers.is_empty());
        assert_eq!(config.hold, Duration::from_secs(2 * 3600));
        assert_eq!(config.close_buffer, Duration::from_secs(5 * 60));
        assert_eq!(config.entry_max_wait, Duration::from_secs(5 * 60));
        assert_eq!(config.quote_concurrency, 8);
        assert_eq!(config.trades_topic, "analyst.trades");
        assert_eq!(
            config.quote_stream_url,
            "ws://saxo-quotes.chronicle.svc.cluster.local:8080/quotes/stream"
        );
        assert_eq!(
            config.quote_stream_heartbeat_timeout,
            Duration::from_secs(3)
        );
        assert_eq!(config.quote_max_age, Duration::from_secs(3600));
        assert_eq!(config.watch_lead, Duration::from_secs(12 * 3600));
        assert_eq!(config.prep_image, None);
        assert_eq!(config.prep_namespace, "analyst");
        assert_eq!(config.prep_timeout, Duration::from_secs(1800));
        assert_eq!(config.prep_upload_url, None);
        assert_eq!(config.prep_cpu_request, "1");
        assert_eq!(config.prep_memory_request, "2Gi");
        assert_eq!(config.prep_memory_limit, "4Gi");
        assert_eq!(config.api_port, 8081);
        assert!(!config.profiles_enabled());
        assert!(retired_settings(lookup(&REQUIRED)).is_empty());
        assert_eq!(config.profile_max_concurrent, 1);
        assert_eq!(
            config.profile_static_max_age,
            Duration::from_secs(365 * 24 * 3600)
        );
        assert_eq!(config.profile_static_model, "opus");
        assert_eq!(config.profile_static_budget_usd, "10");
        assert_eq!(config.profile_static_max_turns, 80);
        assert_eq!(config.profile_static_timeout, Duration::from_secs(45 * 60));
        assert_eq!(config.profile_upload_url, None);
        assert_eq!(config.profile_tick, Duration::from_secs(10));
        assert_eq!(config.tickers_topic, "company.tickers");
        assert_eq!(config.admin_port, 8082);
        assert_eq!(config.test_max_concurrent, 1);
        assert_eq!(
            config.order_checks,
            crate::orders::checks::CheckSettings::default()
        );
        assert_eq!(config.order_limits_refresh, Duration::from_secs(1));
        assert_eq!(
            config.order_bars_max_age,
            Duration::from_secs(36 * 2_630_016),
            "36 months"
        );
        assert_eq!(config.order_limits_max_concurrent, 1);
        assert_eq!(config.order_limits_model, "opus");
        assert_eq!(config.order_limits_budget_usd, "5");
        assert_eq!(config.order_limits_max_turns, 60);
        assert_eq!(config.order_limits_timeout, Duration::from_secs(40 * 60));
        assert_eq!(config.order_limits_upload_url, None);
        assert_eq!(config.order_limits_tick, Duration::from_secs(10));
        assert_eq!(config.mfn_base_url, "https://mfn.se");
        assert_eq!(
            config.kernel_code_retention,
            Duration::from_secs(30 * 24 * 3600)
        );
        assert_eq!(
            config
                .obs_horizons
                .iter()
                .map(Horizon::label)
                .collect::<Vec<_>>(),
            ["1m", "5m", "15m", "30m", "60m", "close"]
        );
    }

    #[test]
    fn profile_settings() {
        let with = |extra: &'static [(&'static str, &'static str)]| {
            let mut pairs = REQUIRED.to_vec();
            pairs.extend_from_slice(extra);
            Config::from_lookup(lookup(&pairs))
        };
        let config = with(&[
            ("PROFILE_MAX_CONCURRENT", "4"),
            ("PROFILE_STATIC_MAX_AGE", "90d"),
            ("PROFILE_STATIC_MODEL", "sonnet"),
            ("PROFILE_STATIC_BUDGET_USD", "7.5"),
            ("PROFILE_STATIC_TIMEOUT", "1h"),
            ("ADMIN_PORT", "9000"),
        ])
        .expect("valid");
        assert_eq!(config.profile_max_concurrent, 4);
        assert_eq!(
            config.profile_static_max_age,
            Duration::from_secs(90 * 86_400)
        );
        assert_eq!(config.profile_static_model, "sonnet");
        assert_eq!(config.profile_static_budget_usd, "7.5");
        assert_eq!(config.profile_static_timeout, Duration::from_secs(3600));
        assert_eq!(config.admin_port, 9000);
        for bad in [
            ("PROFILE_STATIC_BUDGET_USD", "free"),
            ("PROFILE_STATIC_BUDGET_USD", "0"),
            ("PROFILE_MAX_CONCURRENT", "0"),
            ("ADMIN_PORT", "0"),
        ] {
            let mut pairs = REQUIRED.to_vec();
            pairs.push(bad);
            assert!(Config::from_lookup(lookup(&pairs)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn profiles_are_on_with_a_prep_image() {
        let mut pairs = REQUIRED.to_vec();
        pairs.extend([
            ("PREP_IMAGE", "nexus-analyst-prep:0.3.0"),
            ("PREP_UPLOAD_URL", "http://analyst:8081/kernels"),
        ]);
        let config = Config::from_lookup(lookup(&pairs)).expect("valid");
        assert!(config.profiles_enabled());
        assert!(retired_settings(lookup(&pairs)).is_empty());
    }

    #[test]
    fn a_leftover_profile_enabled_is_ignored_with_a_warning() {
        for value in ["false", "true", "maybe"] {
            let mut pairs = REQUIRED.to_vec();
            pairs.extend([
                ("PREP_IMAGE", "nexus-analyst-prep:0.3.0"),
                ("PREP_UPLOAD_URL", "http://analyst:8081/kernels"),
                ("PROFILE_ENABLED", value),
            ]);
            let config = Config::from_lookup(lookup(&pairs)).expect("starts normally");
            assert!(config.profiles_enabled(), "PROFILE_ENABLED={value}");
            let warnings = retired_settings(lookup(&pairs));
            assert_eq!(warnings.len(), 1, "PROFILE_ENABLED={value}");
            assert!(warnings[0].contains("PROFILE_ENABLED"));
        }
        let mut pairs = REQUIRED.to_vec();
        pairs.push(("PROFILE_ENABLED", "true"));
        let config = Config::from_lookup(lookup(&pairs)).expect("valid");
        assert!(!config.profiles_enabled(), "no PREP_IMAGE, no profiles");
        assert_eq!(retired_settings(lookup(&pairs)).len(), 1);
    }

    #[test]
    fn data_request_settings() {
        let config = Config::from_lookup(lookup(&REQUIRED)).expect("valid");
        assert_eq!(config.linear_api_key, None);
        assert_eq!(config.linear_api_url, "https://api.linear.app/graphql");
        assert_eq!(config.profile_request_team, "NexusBoard");
        assert_eq!(config.profile_request_assignee, "Lasse Alm");
        assert_eq!(config.profile_request_max_new_per_day, 3);

        let mut pairs = REQUIRED.to_vec();
        pairs.extend([
            ("LINEAR_API_KEY", "lin_api_secret-value"),
            (
                "PROFILE_REQUEST_ASSIGNEE",
                "6a0d0d0f-18b2-419e-a28a-7cb46cf94c64",
            ),
            ("PROFILE_REQUEST_TEAM", "Other"),
            ("PROFILE_REQUEST_MAX_NEW_PER_DAY", "5"),
        ]);
        let config = Config::from_lookup(lookup(&pairs)).expect("valid");
        assert_eq!(
            config.linear_api_key.as_ref().map(Secret::expose),
            Some("lin_api_secret-value")
        );
        assert_eq!(config.profile_request_max_new_per_day, 5);
        assert!(
            !format!("{config:?}").contains("secret-value"),
            "the key never shows in a debug print of the settings"
        );
        let mut bad = REQUIRED.to_vec();
        bad.push(("PROFILE_REQUEST_MAX_NEW_PER_DAY", "0"));
        assert!(Config::from_lookup(lookup(&bad)).is_err());
    }

    #[test]
    fn dynamic_profile_settings() {
        let config = Config::from_lookup(lookup(&REQUIRED)).expect("valid");
        assert!(!config.profile_dynamic_enabled);
        assert_eq!(
            config.profile_dynamic_interval,
            Duration::from_secs(21 * 86_400)
        );
        assert_eq!(config.profile_daily_window, DailyWindow::ALL_DAY);
        assert!(config.profile_event_refresh);
        assert_eq!(config.profile_dynamic_model, "sonnet");
        assert_eq!(config.profile_dynamic_budget_usd, "3");
        assert_eq!(config.profile_dynamic_max_turns, 60);
        assert_eq!(config.profile_dynamic_timeout, Duration::from_secs(30 * 60));
        assert_eq!(config.profile_catchup_spread, Duration::from_secs(4 * 3600));

        let mut pairs = REQUIRED.to_vec();
        pairs.extend([
            ("PROFILE_DYNAMIC_ENABLED", "true"),
            ("PROFILE_DYNAMIC_INTERVAL", "14d"),
            ("PROFILE_DAILY_WINDOW", "08:00-18:30"),
            ("PROFILE_EVENT_REFRESH", "false"),
            ("PROFILE_DYNAMIC_MODEL", "opus"),
            ("PROFILE_DYNAMIC_BUDGET_USD", "1.5"),
            ("PROFILE_CATCHUP_SPREAD", "2h"),
        ]);
        let config = Config::from_lookup(lookup(&pairs)).expect("valid");
        assert!(config.profile_dynamic_enabled && !config.profile_event_refresh);
        assert_eq!(
            config.profile_dynamic_interval,
            Duration::from_secs(14 * 86_400)
        );
        assert_eq!(config.profile_daily_window.to_string(), "08:00-18:30");
        assert_eq!(config.profile_dynamic_model, "opus");
        assert_eq!(config.profile_dynamic_budget_usd, "1.5");
        assert_eq!(config.profile_catchup_spread, Duration::from_secs(7200));

        for bad in [
            ("PROFILE_DYNAMIC_INTERVAL", "36h"),
            ("PROFILE_DYNAMIC_INTERVAL", "12h"),
            ("PROFILE_DAILY_WINDOW", "18:00-08:00"),
            ("PROFILE_DAILY_WINDOW", "all day"),
            ("PROFILE_DYNAMIC_BUDGET_USD", "0"),
            ("PROFILE_EVENT_REFRESH", "sometimes"),
            ("PROFILE_CATCHUP_SPREAD", "0s"),
        ] {
            let mut pairs = REQUIRED.to_vec();
            pairs.push(bad);
            assert!(Config::from_lookup(lookup(&pairs)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn order_limit_settings_follow_the_static_profile_and_the_kernel_upload_url() {
        let config = |extra: &[(&'static str, &'static str)]| {
            let mut pairs = REQUIRED.to_vec();
            pairs.extend_from_slice(extra);
            Config::from_lookup(lookup(&pairs))
        };
        let c = config(&[
            ("PROFILE_STATIC_MODEL", "sonnet"),
            ("PREP_UPLOAD_URL", "http://analyst:8081/kernels"),
        ])
        .expect("valid");
        assert_eq!(c.order_limits_model, "sonnet");
        assert_eq!(
            c.order_limits_upload_url.as_deref(),
            Some("http://analyst:8081/order-limits")
        );
        let c = config(&[
            ("PROFILE_STATIC_MODEL", "sonnet"),
            ("ORDER_LIMITS_MODEL", "opus"),
            ("ORDER_LIMITS_UPLOAD_URL", "http://other/o"),
            ("ORDER_LIMITS_MAX_CONCURRENT", "2"),
            ("ORDER_LIMITS_TIMEOUT", "1h"),
        ])
        .expect("valid");
        assert_eq!(c.order_limits_model, "opus");
        assert_eq!(c.order_limits_upload_url.as_deref(), Some("http://other/o"));
        assert_eq!(c.order_limits_max_concurrent, 2);
        assert_eq!(c.order_limits_timeout, Duration::from_secs(3600));
        for bad in [
            ("ORDER_LIMITS_BUDGET_USD", "-1"),
            ("ORDER_LIMITS_TIMEOUT", "0s"),
        ] {
            assert!(config(&[bad]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_profile_upload_url_follows_the_kernel_upload_url() {
        let url = |extra: &[(&'static str, &'static str)]| {
            let mut pairs = REQUIRED.to_vec();
            pairs.extend_from_slice(extra);
            Config::from_lookup(lookup(&pairs))
                .expect("valid")
                .profile_upload_url
        };
        assert_eq!(
            url(&[("PREP_UPLOAD_URL", "http://analyst:8081/kernels")]).as_deref(),
            Some("http://analyst:8081/profiles")
        );
        assert_eq!(
            url(&[
                ("PREP_UPLOAD_URL", "http://analyst:8081/kernels"),
                ("PROFILE_UPLOAD_URL", "http://other/p")
            ])
            .as_deref(),
            Some("http://other/p")
        );
    }

    #[test]
    fn hold_and_horizons_are_validated() {
        let with = |extra: &'static [(&'static str, &'static str)]| {
            let mut pairs = REQUIRED.to_vec();
            pairs.extend_from_slice(extra);
            Config::from_lookup(lookup(&pairs))
        };
        assert_eq!(
            with(&[("REPLAY_MAX_AGE", "10m")]),
            Err(ConfigError::ReplayAge)
        );
        assert_eq!(
            with(&[("REPLAY_MAX_AGE", "2d")]).map(|c| c.replay_max_age),
            Ok(Duration::from_secs(2 * 24 * 3600))
        );
        assert_eq!(with(&[("HOLD", "0s")]), Err(ConfigError::Hold));
        assert_eq!(with(&[("HOLD", "25h")]), Err(ConfigError::Hold));
        assert!(with(&[("HOLD", "90s")]).is_ok());
        for bad in ["5m,1m", "close,5m", "5m,5m", "soon", "0s"] {
            assert!(parse_horizons(bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse_horizons("30s, 2m ,close").expect("valid"),
            [
                Horizon::After(Duration::from_secs(30)),
                Horizon::After(Duration::from_secs(120)),
                Horizon::Close
            ]
        );
    }

    #[test]
    fn overrides() {
        let mut pairs = REQUIRED.to_vec();
        pairs.extend([
            ("PREP_LEAD", "1h30m"),
            ("PREP_MIN_LEAD", "45 min"),
            ("SCHEDULER_TICK", "1 minute 30 seconds"),
            ("PREP_MAX_CONCURRENT", "5"),
            ("ANALYST_TICKERS", "AAA:XSTO, BBB:XHEL,"),
            ("NOTES_TOPIC", "notes.test"),
            ("DECISIONS_TOPIC", "decisions.test"),
            ("SPECIAL_EVENTS_TOPIC", "events.test"),
            ("MAX_RELEASE_AGE", "5m"),
            ("KERNEL_DEADLINE", "20ms"),
        ]);
        let config = Config::from_lookup(lookup(&pairs)).expect("valid");
        assert_eq!(config.prep_lead, Duration::from_secs(5400));
        assert_eq!(config.prep_min_lead, Duration::from_secs(45 * 60));
        assert_eq!(config.scheduler_tick, Duration::from_secs(90));
        assert_eq!(config.prep_max_concurrent, 5);
        assert_eq!(config.kernel_deadline, Duration::from_millis(20));
        assert_eq!(config.notes_topic, "notes.test");
        assert_eq!(config.decisions_topic, "decisions.test");
        assert_eq!(config.special_events_topic, "events.test");
        assert_eq!(config.max_release_age, Duration::from_secs(300));
        assert_eq!(
            config.analyst_tickers,
            vec![("AAA".into(), "XSTO".into()), ("BBB".into(), "XHEL".into())]
        );
    }

    #[test]
    fn missing_and_bad_values_are_errors() {
        assert_eq!(
            Config::from_lookup(lookup(&[])),
            Err(ConfigError::Missing("DATABASE_URL"))
        );
        let mut pairs = REQUIRED.to_vec();
        pairs.push(("PREP_LEAD", "soon"));
        assert!(matches!(
            Config::from_lookup(lookup(&pairs)),
            Err(ConfigError::Duration {
                name: "PREP_LEAD",
                ..
            })
        ));
        let mut pairs = REQUIRED.to_vec();
        pairs.push(("PREP_MAX_ATTEMPTS", "0"));
        assert!(matches!(
            Config::from_lookup(lookup(&pairs)),
            Err(ConfigError::Number {
                name: "PREP_MAX_ATTEMPTS",
                ..
            })
        ));
        let mut pairs = REQUIRED.to_vec();
        pairs.push(("API_PORT", "70000"));
        assert!(matches!(
            Config::from_lookup(lookup(&pairs)),
            Err(ConfigError::Number {
                name: "API_PORT",
                ..
            })
        ));
        let mut pairs = REQUIRED.to_vec();
        pairs.push(("ANALYST_TICKERS", "AAA"));
        assert_eq!(
            Config::from_lookup(lookup(&pairs)),
            Err(ConfigError::Ticker("AAA".into()))
        );
        let mut pairs = REQUIRED.to_vec();
        pairs.push(("ADMIN_PORT", "8081"));
        assert!(
            matches!(
                Config::from_lookup(lookup(&pairs)),
                Err(ConfigError::Number {
                    name: "ADMIN_PORT",
                    ..
                })
            ),
            "the admin port must not be the API port"
        );
        let mut pairs = REQUIRED.to_vec();
        pairs.extend([("ADMIN_PORT", "9001"), ("TEST_MAX_CONCURRENT", "2")]);
        let config = Config::from_lookup(lookup(&pairs)).expect("valid");
        assert_eq!((config.admin_port, config.test_max_concurrent), (9001, 2));
    }

    #[test]
    fn the_code_retention_is_a_positive_duration() {
        let with = |value: &'static str| {
            let mut pairs = REQUIRED.to_vec();
            pairs.push(("KERNEL_CODE_RETENTION", value));
            Config::from_lookup(lookup(&pairs))
        };
        assert_eq!(
            with("0s"),
            Err(ConfigError::Positive("KERNEL_CODE_RETENTION"))
        );
        assert_eq!(
            with("7d").expect("valid").kernel_code_retention,
            Duration::from_secs(7 * 24 * 3600)
        );
        assert!(matches!(
            with("soon"),
            Err(ConfigError::Duration {
                name: "KERNEL_CODE_RETENTION",
                ..
            })
        ));
    }

    #[test]
    fn the_prep_job_settings() {
        let with = |extra: &'static [(&'static str, &'static str)]| {
            let mut pairs = REQUIRED.to_vec();
            pairs.extend_from_slice(extra);
            Config::from_lookup(lookup(&pairs))
        };
        assert_eq!(
            with(&[("PREP_IMAGE", "img:1")]),
            Err(ConfigError::Missing("PREP_UPLOAD_URL"))
        );
        assert_eq!(
            with(&[("PREP_TIMEOUT", "0")]),
            Err(ConfigError::Positive("PREP_TIMEOUT"))
        );
        let config = with(&[
            ("PREP_IMAGE", "img:1"),
            ("PREP_UPLOAD_URL", "http://analyst:8081/kernels"),
            ("PREP_NAMESPACE", "prep"),
            ("PREP_TIMEOUT", "1200"),
        ])
        .expect("valid");
        assert_eq!(config.prep_image.as_deref(), Some("img:1"));
        assert_eq!(
            config.prep_upload_url.as_deref(),
            Some("http://analyst:8081/kernels")
        );
        assert_eq!(config.prep_namespace, "prep");
        assert_eq!(config.prep_timeout, Duration::from_secs(1200));
        assert_eq!(
            with(&[("PREP_TIMEOUT", "45m")])
                .expect("valid")
                .prep_timeout,
            Duration::from_secs(2700)
        );
    }

    #[test]
    fn the_quote_stream_settings_are_validated() {
        let with = |extra: &'static [(&'static str, &'static str)]| {
            let mut pairs = REQUIRED.to_vec();
            pairs.extend_from_slice(extra);
            Config::from_lookup(lookup(&pairs))
        };
        assert_eq!(
            with(&[("QUOTE_MAX_AGE", "0s")]),
            Err(ConfigError::Positive("QUOTE_MAX_AGE"))
        );
        assert_eq!(
            with(&[("QUOTE_STREAM_HEARTBEAT_TIMEOUT", "0s")]),
            Err(ConfigError::Positive("QUOTE_STREAM_HEARTBEAT_TIMEOUT"))
        );
        assert_eq!(
            with(&[("WATCH_LEAD", "0s")]),
            Err(ConfigError::Positive("WATCH_LEAD"))
        );
        assert_eq!(
            with(&[("QUOTE_STREAM_URL", "http://x/quotes/stream")]),
            Err(ConfigError::QuoteStreamUrl("http://x/quotes/stream".into()))
        );
        let config = with(&[
            ("QUOTE_STREAM_URL", "ws://127.0.0.1:9/quotes/stream"),
            ("QUOTE_STREAM_HEARTBEAT_TIMEOUT", "500ms"),
            ("QUOTE_MAX_AGE", "10m"),
            ("WATCH_LEAD", "6h"),
        ])
        .expect("valid");
        assert_eq!(config.quote_stream_url, "ws://127.0.0.1:9/quotes/stream");
        assert_eq!(
            config.quote_stream_heartbeat_timeout,
            Duration::from_millis(500)
        );
        assert_eq!(config.quote_max_age, Duration::from_secs(600));
        assert_eq!(config.watch_lead, Duration::from_secs(6 * 3600));
    }
}
