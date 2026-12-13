/// Saxo Bank service: keeps the OAuth token alive and syncs official daily
/// bars for the registered Nordic instruments (NEX-162).
///
/// A Deployment, not a CronJob: the refresh token rotates on every use and
/// lives about an hour, so a long-running process keeps it valid; the daily-bar
/// sweep runs at startup and then every day at 18:30 Stockholm time.
///
/// `GET /health` on `HEALTH_PORT` is served for the entire process lifetime and
/// reflects Postgres reachability and whether the persisted refresh token has
/// actually expired (a token never rotated yet — first boot, or waiting for
/// re-registration after a rejected one, NEX-107 — reads as healthy).
/// `POST /tokens` (used by `nexus saxo auth`) is a route on the same server.
///
/// `GET /quote?ticker=&mic=` on `QUOTE_PORT` is the internal live-quote
/// endpoint (NEX-249, [`chronicle_lib::saxo_quotes`]). It is a separate port so
/// the chart can expose it to the `analyst` namespace only.
///
/// `GET /quotes/stream` on the same port is a WebSocket that streams Saxo info
/// prices for the instruments its clients watch (NEX-270,
/// [`chronicle_lib::saxo_quote_stream`]). The earlier 1-minute bar stream was
/// removed (NEX-193).
///
/// Companies come from `companies`, kept in line with `company.tickers` by
/// saxo-stream itself (NEX-337): at startup, on every registration (a listener
/// on the topic wakes a company reload within seconds) and every
/// `COMPANY_RELOAD_INTERVAL`. Each reload resolves the companies without a Uic
/// again, publishes `saxo_unresolved_instruments`, and hands a newly resolved
/// company to the daily-bar task, which backfills it at once.
mod db;
mod kafka;

use alpha::saxo::InfoPriceStreamClient;
use alpha::saxo::{
    error_chain, AuthError, ChartClient, ChartError, InstrumentQuery, QuoteClient, ResolvedUic,
    RotatedToken, SaxoAuth, SaxoToken, SharedToken, TokenStore, UicResolver, UicResolverError,
};
use anyhow::Context;
use backon::{BackoffBuilder, ExponentialBuilder, Retryable};
use chronicle_lib::daily_bars::{self, BarSink, Instrument};
use chronicle_lib::registry;
use chronicle_lib::saxo_quote_stream::{self, StreamDeps, StreamSettings};
use chronicle_lib::saxo_quotes::{self, QuoteInstrument, QuoteState, TokenSlot, UicMap};
use chrono::Utc;
use clap::Parser;
use kafka::ChronicleProducer;
use metrics::{counter, describe_counter, describe_gauge, describe_histogram, gauge, histogram};
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use rdkafka::consumer::{Consumer, StreamConsumer};
use rdkafka::{ClientConfig, Message as _, Offset, TopicPartitionList};
use sqlx::postgres::PgPoolOptions;
use sqlx::Row;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpListener;
use tokio::signal;
use tokio::sync::{mpsc, watch};
use tokio::time::{interval, Duration};
use tracing::{error, info, warn};

#[derive(Parser)]
#[command(about = "Saxo token keeper and daily-bar sync — Deployment, not CronJob")]
struct Args {
    #[arg(long, env = "DATABASE_URL")]
    database_url: String,

    #[arg(long, env = "KAFKA_BROKERS")]
    kafka_brokers: String,

    #[arg(
        long,
        env = "SAXO_API_BASE",
        default_value = "https://gateway.saxobank.com/openapi"
    )]
    saxo_api_base: String,

    #[arg(
        long,
        env = "SAXO_AUTH_BASE",
        default_value = "https://live.logonvalidation.net"
    )]
    saxo_auth_base: String,

    #[arg(long, env = "SAXO_CLIENT_ID")]
    saxo_client_id: String,

    #[arg(long, env = "SAXO_CLIENT_SECRET")]
    saxo_client_secret: String,

    /// Port of `/health`, `/metrics` and `POST /tokens`.
    #[arg(long, env = "HEALTH_PORT", default_value = "8081")]
    health_port: u16,

    /// Port of the internal quote endpoint (`GET /quote`), separate from
    /// `HEALTH_PORT` so the chart can expose it to the `analyst` namespace only.
    #[arg(long, env = "QUOTE_PORT", default_value = "8080")]
    quote_port: u16,

    /// Topic for official daily bars (stored by signal in `daily_bars`).
    #[arg(long, env = "DAILY_BARS_TOPIC", default_value = "market.daily_bars")]
    daily_bars_topic: String,

    /// MICs of the registered companies to sync daily bars for (comma separated).
    #[arg(
        long,
        env = "SAXO_MICS",
        value_delimiter = ',',
        default_value = "FNSE,XSTO,XCSE,FNDK,XHEL,FNFI"
    )]
    saxo_mics: Vec<String>,

    /// Overrides of the built-in Saxo ExchangeIds, `MIC=ExchangeId` comma
    /// separated (e.g. `<MIC>=<ExchangeId>,...`), for when the built-in table
    /// (`alpha::saxo::exchange_ids`) does not match `GET /ref/v1/exchanges`.
    #[arg(long, env = "SAXO_EXCHANGE_IDS", value_delimiter = ',')]
    saxo_exchange_ids: Vec<String>,

    /// Saxo chart API version used for daily and 1-minute bars (`v1` answers
    /// 404 on the live gateway).
    #[arg(long, env = "SAXO_CHART_VERSION", default_value = alpha::saxo::chart::DEFAULT_CHART_VERSION)]
    saxo_chart_version: String,

    /// Streaming WebSocket connect URL (`wss://`). SIM:
    /// `wss://sim-streaming.saxobank.com/sim/oapi/streaming/ws/connect`.
    #[arg(long, env = "SAXO_STREAMING_WS_URL", default_value = alpha::saxo::stream::LIVE_WS_URL)]
    saxo_streaming_ws_url: String,

    /// Streaming re-authorization URL (`https://`). SIM:
    /// `https://sim-streaming.saxobank.com/sim/oapi/streaming/ws/authorize`.
    #[arg(
        long,
        env = "SAXO_STREAMING_AUTHORIZE_URL",
        default_value = alpha::saxo::stream::LIVE_AUTHORIZE_URL
    )]
    saxo_streaming_authorize_url: String,

    /// Seconds without any Saxo streaming message (heartbeats included) after
    /// which the connection is taken as dead and reopened.
    #[arg(long, env = "SAXO_STREAM_HEARTBEAT_TIMEOUT", default_value = "15")]
    saxo_stream_heartbeat_timeout: u64,

    /// Most Uics put in one Saxo info-price subscription.
    #[arg(
        long,
        env = "SAXO_STREAM_MAX_UICS_PER_SUBSCRIPTION",
        default_value = "100"
    )]
    saxo_stream_max_uics_per_subscription: usize,

    /// Capacity of each `/quotes/stream` client's queue, in messages.
    #[arg(long, env = "QUOTE_STREAM_CLIENT_QUEUE", default_value = "1024")]
    quote_stream_client_queue: usize,

    /// Topic `nexus register` publishes to; each message wakes a company reload.
    #[arg(long, env = "KAFKA_TICKERS_TOPIC", default_value = registry::TICKERS_TOPIC)]
    tickers_topic: String,

    /// Seconds between company reloads without a registration: the fallback
    /// when a registration message is missed, and the retry of companies
    /// Saxo could not resolve.
    #[arg(long, env = "COMPANY_RELOAD_INTERVAL", default_value = "300")]
    company_reload_interval: u64,
}

const SAXO_TOKEN_SOURCE: &str = "saxo";

/// Buckets (seconds) of `saxo_daily_bars_sweep_duration_seconds`: a recent-days
/// sweep takes minutes (one chart request per second per instrument), a first
/// backfill much longer.
const SWEEP_DURATION_BUCKETS: &[f64] = &[10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0, 3600.0];

/// Refresh the access token once it expires within this many seconds.
const TOKEN_REFRESH_THRESHOLD_SECS: i64 = 120;

/// Waits between attempts of the startup token refresh when it gets no answer
/// or a transient status (about 3 minutes in all). Only a rejection, or every
/// attempt failing, sends saxo-stream to wait for a new registration.
const INITIAL_REFRESH_BACKOFF: ExponentialBuilder = ExponentialBuilder::new()
    .with_min_delay(Duration::from_secs(1))
    .with_factor(2.0)
    .with_max_delay(Duration::from_secs(60))
    .with_max_times(7);

/// The startup refresh, retried on `backoff` while the error is transient (a
/// dropped connection must not be taken for a revoked token).
async fn initial_refresh(
    auth: &mut SaxoAuth,
    backoff: ExponentialBuilder,
) -> Result<RotatedToken, AuthError> {
    let auth = tokio::sync::Mutex::new(auth);
    let auth = &auth;
    let retries = std::sync::atomic::AtomicU32::new(0);
    (move || async move { auth.lock().await.refresh().await })
        .retry(backoff)
        .when(|e: &AuthError| e.is_transient())
        .notify(|e, wait| {
            warn!(
                error = error_chain(e),
                attempt = retries.fetch_add(1, Ordering::Relaxed) + 1,
                ?wait,
                "initial Saxo token refresh failed, retrying"
            );
        })
        .await
}

struct PgTokenStore {
    pool: sqlx::PgPool,
}

impl PgTokenStore {
    async fn load_refresh_token(&self) -> anyhow::Result<Option<String>> {
        let row = sqlx::query("SELECT refresh_token FROM oauth_tokens WHERE source = $1")
            .bind(SAXO_TOKEN_SOURCE)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.get("refresh_token")))
    }
}

#[async_trait::async_trait]
impl TokenStore for PgTokenStore {
    async fn save(&self, rotated: &RotatedToken) {
        let result = sqlx::query(
            r#"
            INSERT INTO oauth_tokens (source, refresh_token, refresh_token_expires_at, updated_at)
            VALUES ($1, $2, $3, NOW())
            ON CONFLICT (source) DO UPDATE SET
                refresh_token             = EXCLUDED.refresh_token,
                refresh_token_expires_at  = EXCLUDED.refresh_token_expires_at,
                updated_at                = NOW()
            "#,
        )
        .bind(SAXO_TOKEN_SOURCE)
        .bind(&rotated.refresh_token)
        .bind(rotated.refresh_token_expires_at)
        .execute(&self.pool)
        .await;

        if let Err(e) = result {
            error!(error = %e, "failed to persist rotated refresh token to oauth_tokens");
        }
    }
}

/// Publishes daily bars to Kafka; `publish` returns once the broker acked.
struct KafkaBarSink {
    producer: Arc<ChronicleProducer>,
    topic: String,
}

#[async_trait::async_trait]
impl BarSink for KafkaBarSink {
    async fn publish(&self, bar: &model::generated::DailyBar) -> Result<(), String> {
        self.producer
            .publish_daily_bar(&self.topic, bar)
            .await
            .map_err(|e| e.to_string())
    }
}

/// Local time (Stockholm, see `model::nordic`) of the daily refresh, after the 17:30 close.
const DAILY_BARS_HOUR: u32 = 18;
const DAILY_BARS_MINUTE: u32 = 30;
/// Minimum gap between chart requests (they count against Saxo's per-session
/// request limits).
const CHART_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// A pair asked for but unknown is looked up again at most this often.
const QUOTE_UNKNOWN_COOLDOWN: Duration = Duration::from_secs(60);
/// Capacity of the queue of unknown pairs from the quote handler.
const QUOTE_UNKNOWN_QUEUE: usize = 64;
/// Upper bound on one Saxo quote request, connection included.
const QUOTE_HTTP_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound on one streaming subscription, delete or authorize call.
const STREAM_HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// First and longest wait before re-running a daily-bar sweep that failed,
/// instead of waiting for the next day's 18:30 run.
const SWEEP_RETRY_START: Duration = Duration::from_secs(15 * 60);
const SWEEP_RETRY_MAX: Duration = Duration::from_secs(2 * 60 * 60);

/// Backoff between early re-runs of a failed sweep: 15 minutes doubling to 2 hours.
const fn sweep_backoff() -> ExponentialBuilder {
    ExponentialBuilder::new()
        .with_min_delay(SWEEP_RETRY_START)
        .with_factor(2.0)
        .with_max_delay(SWEEP_RETRY_MAX)
        .without_max_times()
}

/// After a failure: how long to wait now (the next backoff step, or Saxo's
/// hint when that is longer). A hint never shortens the wait.
fn backoff_step(backoff: &mut impl Iterator<Item = Duration>, hint: Option<Duration>) -> Duration {
    let step = backoff.next().unwrap_or(SWEEP_RETRY_MAX);
    hint.map_or(step, |h| h.max(step))
}

/// Failed tickers of one sweep, and how many of those failures can go away on
/// a later try.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct SweepResult {
    failures: usize,
    transient: usize,
}

/// Whether a daily-bar sync failure can go away on its own. A chart error
/// says so itself; anything else (database, Kafka) is treated as transient.
fn is_transient_failure(e: &anyhow::Error) -> bool {
    e.chain()
        .find_map(|c| c.downcast_ref::<ChartError>())
        .is_none_or(ChartError::is_transient)
}

/// One pass over every registered Nordic instrument. Failures are logged and
/// counted and never propagate. It starts with a company reload, which also
/// refreshes the quote path's Uic map and the unresolved-instrument metrics.
async fn daily_bars_sweep(
    companies: &Companies,
    client: &mut ChartClient,
    sink: &dyn BarSink,
) -> SweepResult {
    let started = std::time::Instant::now();
    let out = daily_bars_sweep_inner(companies, client, sink).await;
    histogram!("saxo_daily_bars_sweep_duration_seconds").record(started.elapsed().as_secs_f64());
    out
}

async fn daily_bars_sweep_inner(
    companies: &Companies,
    client: &mut ChartClient,
    sink: &dyn BarSink,
) -> SweepResult {
    let reload = match companies.reload("sweep").await {
        Ok(r) => r,
        Err(e) => {
            error!(error = %e, "daily bars: failed to load Nordic instruments");
            counter!("saxo_daily_bars_failures_total").increment(1);
            return SweepResult {
                failures: 1,
                transient: 1,
            };
        }
    };
    gauge!("saxo_daily_bars_sweep_instruments").set(reload.registered.len() as f64);
    daily_bars::zero_deregistered(&reload.registered);
    let mut out = SweepResult::default();
    for (_, e) in &reload.unresolved {
        out.failures += 1;
        out.transient += usize::from(e.is_transient());
        counter!("saxo_daily_bars_failures_total").increment(1);
    }
    for (inst, resolved) in &reload.resolved {
        if let Some(transient) =
            sync_daily_bars(&companies.pool, client, sink, &instrument(inst, resolved)).await
        {
            out.failures += 1;
            out.transient += usize::from(transient);
        }
    }
    if out.failures == 0 && !reload.registered.is_empty() {
        gauge!("saxo_daily_bars_last_success_timestamp").set(Utc::now().timestamp() as f64);
    }
    out
}

/// The daily-bar instrument of a resolved company.
fn instrument(inst: &SaxoInstrument, resolved: &ResolvedUic) -> Instrument {
    Instrument {
        ticker: inst.ticker.clone(),
        exchange_mic: inst.exchange_mic.clone(),
        uic: resolved.uic,
        // Saxo's currency, which is what the prices are quoted in.
        currency: resolved.currency.clone(),
    }
}

/// Syncs one instrument's daily bars (the full backfill on first sight).
/// Returns `None` on success, else whether the failure may go away.
async fn sync_daily_bars(
    pool: &sqlx::PgPool,
    client: &mut ChartClient,
    sink: &dyn BarSink,
    instrument: &Instrument,
) -> Option<bool> {
    let e = daily_bars::sync_instrument(pool, client, sink, instrument, Utc::now())
        .await
        .err()?;
    let transient = is_transient_failure(&e);
    counter!("saxo_daily_bars_failures_total").increment(1);
    // `{:#}`: the whole anyhow chain, not only the outermost context.
    error!(
        ticker = %instrument.ticker,
        exchange_mic = %instrument.exchange_mic,
        error = format!("{e:#}"),
        transient,
        "daily bars: sync failed"
    );
    Some(transient)
}

/// Capacity of the queue of newly resolved companies from the company reloads
/// to the daily-bar task. A batch that does not fit waits for the next sweep.
const NEW_INSTRUMENTS_QUEUE: usize = 16;

/// Runs the daily-bar sync on startup and then every day at 18:30 Stockholm
/// time, and between sweeps syncs each company a company reload newly resolved
/// (its 2015 backfill starts within seconds instead of at the next sweep).
/// Independent of the WebSocket loop: each sweep is its own task, so even a
/// panic can only end that sweep.
async fn run_daily_bars(
    companies: Companies,
    http: reqwest::Client,
    api_base: String,
    chart_version: String,
    sink: Arc<KafkaBarSink>,
    mut new_instruments: mpsc::Receiver<Vec<Instrument>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let chart_client = {
        let (http, api_base, chart_version, shared_token) = (
            http.clone(),
            api_base.clone(),
            chart_version.clone(),
            companies.shared_token.clone(),
        );
        move || {
            ChartClient::new(
                http.clone(),
                &api_base,
                shared_token.clone(),
                CHART_MIN_INTERVAL,
            )
            .with_version(chart_version.clone())
        }
    };
    let mut retry = sweep_backoff().build();
    loop {
        let sweep = {
            let (companies, sink, chart_client) =
                (companies.clone(), sink.clone(), chart_client.clone());
            tokio::spawn(async move {
                let mut client = chart_client();
                daily_bars_sweep(&companies, &mut client, sink.as_ref()).await
            })
        };
        // Retry early only if a failure may go away; permanent failures (a 4xx,
        // an unknown instrument) wait for the next scheduled run.
        let retry_early = match sweep.await {
            Ok(r) if r.failures == 0 => {
                info!("daily bars sweep finished");
                false
            }
            Ok(r) if r.transient > 0 => {
                warn!(
                    failed = r.failures,
                    transient = r.transient,
                    "daily bars sweep finished with failures"
                );
                true
            }
            Ok(r) => {
                error!(
                    failed = r.failures,
                    "daily bars sweep failed permanently, next try at the scheduled run"
                );
                false
            }
            Err(e) => {
                counter!("saxo_daily_bars_failures_total").increment(1);
                error!(error = %e, "daily bars sweep task died");
                true
            }
        };

        let wait = if !retry_early {
            retry = sweep_backoff().build();
            let next = model::stockholm::next_stockholm_time(
                Utc::now(),
                DAILY_BARS_HOUR,
                DAILY_BARS_MINUTE,
            );
            info!(next = %next, "next daily bars sweep scheduled");
            (next - Utc::now())
                .to_std()
                .unwrap_or(Duration::from_secs(60))
        } else {
            let wait = backoff_step(&mut retry, None);
            info!(retry_in = ?wait, "daily bars sweep had failures, retrying");
            wait
        };
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => break,
                Some(batch) = new_instruments.recv() => {
                    let (pool, sink, chart_client) =
                        (companies.pool.clone(), sink.clone(), chart_client.clone());
                    let synced = tokio::spawn(async move {
                        let mut client = chart_client();
                        for inst in &batch {
                            info!(ticker = %inst.ticker, exchange_mic = %inst.exchange_mic,
                                  uic = inst.uic, "daily bars: syncing a newly resolved instrument");
                            sync_daily_bars(&pool, &mut client, sink.as_ref(), inst).await;
                        }
                    })
                    .await;
                    if let Err(e) = synced {
                        counter!("saxo_daily_bars_failures_total").increment(1);
                        error!(error = %e, "daily bars: sync of newly resolved instruments died");
                    }
                }
                _ = shutdown.changed() => return,
            }
        }
    }
}

/// What one company reload found.
#[derive(Debug, Default)]
struct Reload {
    /// `(ticker, exchange_mic)` of every registered company on the MICs.
    registered: Vec<(String, String)>,
    /// The companies with a Uic.
    resolved: Vec<(SaxoInstrument, ResolvedUic)>,
    /// The companies that got a Uic, or a different one, in this reload.
    newly_resolved: Vec<(SaxoInstrument, ResolvedUic)>,
    /// The companies Saxo could not resolve, with why.
    unresolved: Vec<(SaxoInstrument, Unresolved)>,
}

/// Upper bound on resolving one company (every reference call and retry of
/// it). Reloads hold [`Companies::lock`], which the daily-bar sweep also
/// takes, so a stalled Saxo call must never hold it for longer.
const RESOLVE_DEADLINE: Duration = Duration::from_secs(30);

/// Upper bound on one Saxo reference-data request of the resolver's client.
const RESOLVER_HTTP_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a company has no Uic after a reload.
#[derive(Debug)]
enum Unresolved {
    /// Saxo answered, or the lookup failed, with this error.
    Saxo(UicResolverError),
    /// The lookup did not finish within the deadline.
    Timeout(Duration),
}

impl Unresolved {
    /// Whether a later attempt may succeed.
    fn is_transient(&self) -> bool {
        match self {
            Unresolved::Saxo(e) => e.is_transient(),
            Unresolved::Timeout(_) => true,
        }
    }

    fn describe(&self) -> String {
        match self {
            Unresolved::Saxo(e) => error_chain(e),
            Unresolved::Timeout(d) => format!("no answer from Saxo within {d:?}"),
        }
    }
}

/// Loads the registered companies and resolves each on Saxo: the one place a
/// company gets its Uic, shared by the startup warm-up, every daily-bar sweep,
/// the registration listener and the reload interval.
#[derive(Clone)]
struct Companies {
    pool: sqlx::PgPool,
    resolver: Arc<UicResolver>,
    shared_token: SharedToken,
    quote_uics: UicMap,
    mics: Vec<String>,
    /// Companies with a `saxo_instrument_unresolved` series of 1, to set it
    /// back to 0 once they resolve or are unregistered.
    unresolved_series: Arc<Mutex<std::collections::HashSet<(String, String)>>>,
    /// The Uic each company had at the last reload. Only reloads write it (the
    /// quote path writes the quote map too), so "newly resolved" means new to
    /// the reloads, whatever a quote request stored in between.
    reloaded_uics: Arc<Mutex<std::collections::HashMap<(String, String), u64>>>,
    /// Deadline of resolving one company ([`RESOLVE_DEADLINE`]).
    resolve_deadline: Duration,
    /// One reload at a time.
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl Companies {
    /// Resolves every registered company (cached ones cost nothing; failures
    /// are never cached, so an unresolved company is asked again, and one
    /// whose ISIN changed is looked up with the new ISIN), keeps the quote
    /// path's map current, and sets the unresolved-instrument metrics.
    /// `trigger` names the caller in the logs.
    async fn reload(&self, trigger: &'static str) -> anyhow::Result<Reload> {
        let _one = self.lock.lock().await;
        let instruments = load_saxo_instruments(&self.pool, &self.mics).await?;
        prune_quote_uics(&self.quote_uics, &instruments);
        let mut out = Reload {
            registered: instruments
                .iter()
                .map(|i| (i.ticker.clone(), i.exchange_mic.clone()))
                .collect(),
            ..Reload::default()
        };
        self.reloaded_uics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|k, _| out.registered.contains(k));
        for inst in instruments {
            let access_token = self.shared_token.lock().unwrap().access_token.clone();
            let resolved = tokio::time::timeout(
                self.resolve_deadline,
                self.resolver
                    .resolve_with_cfd_check(&inst.query(), &access_token),
            )
            .await
            .map_err(|_| Unresolved::Timeout(self.resolve_deadline))
            .and_then(|r| r.map_err(Unresolved::Saxo));
            match resolved {
                Ok(r) => {
                    store_quote_uic(&self.quote_uics, &inst, r.uic);
                    let previous = self
                        .reloaded_uics
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert((inst.ticker.clone(), inst.exchange_mic.clone()), r.uic);
                    if previous != Some(r.uic) {
                        out.newly_resolved.push((inst.clone(), r.clone()));
                    }
                    out.resolved.push((inst, r));
                }
                Err(e) => {
                    warn!(
                        key = inst.key(),
                        isin = ?inst.isin,
                        trigger,
                        error = e.describe(),
                        transient = e.is_transient(),
                        "Saxo instrument unresolved: no Uic, so no daily bars and no quotes \
                         (for a share class: nexus register <TICKER> --mic <MIC> --isin <ISIN>)"
                    );
                    out.unresolved.push((inst, e));
                }
            }
        }
        gauge!("saxo_quote_instruments").set(
            self.quote_uics
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .len() as f64,
        );
        self.publish_unresolved(&out.unresolved);
        Ok(out)
    }

    /// Sets `saxo_unresolved_instruments` and one `saxo_instrument_unresolved`
    /// series per company (1 while unresolved, 0 afterwards).
    fn publish_unresolved(&self, unresolved: &[(SaxoInstrument, Unresolved)]) {
        gauge!("saxo_unresolved_instruments").set(unresolved.len() as f64);
        let now: std::collections::HashSet<(String, String)> = unresolved
            .iter()
            .map(|(i, _)| (i.ticker.clone(), i.exchange_mic.clone()))
            .collect();
        let mut series = self
            .unresolved_series
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for (ticker, exchange_mic) in series.difference(&now) {
            gauge!("saxo_instrument_unresolved", "ticker" => ticker.clone(),
                   "exchange_mic" => exchange_mic.clone())
            .set(0.0);
        }
        for (ticker, exchange_mic) in &now {
            gauge!("saxo_instrument_unresolved", "ticker" => ticker.clone(),
                   "exchange_mic" => exchange_mic.clone())
            .set(1.0);
        }
        series.extend(now);
    }
}

/// A company reload outside the daily-bar sweep: brings `companies` in line
/// with `company.tickers` first (when `brokers` is set), then reloads, and
/// hands the newly resolved companies to the daily-bar task for their
/// backfill.
async fn reload_and_hand_over(
    companies: &Companies,
    brokers: Option<&str>,
    topic: &str,
    new_instruments: &mpsc::Sender<Vec<Instrument>>,
    trigger: &'static str,
) {
    registry::sync_or_warn(&companies.pool, brokers, topic).await;
    let reload = match companies.reload(trigger).await {
        Ok(r) => r,
        Err(e) => {
            warn!(trigger, error = %e, "company reload failed");
            return;
        }
    };
    if reload.newly_resolved.is_empty() {
        return;
    }
    info!(
        trigger,
        instruments = ?reload.newly_resolved.iter().map(|(i, _)| i.key()).collect::<Vec<_>>(),
        "company reload resolved new instruments; their daily bars sync now"
    );
    let batch = reload
        .newly_resolved
        .iter()
        .map(|(i, r)| instrument(i, r))
        .collect();
    if let Err(e) = new_instruments.try_send(batch) {
        warn!(error = %e, "daily-bar task busy; the newly resolved instruments sync at the next sweep");
    }
}

/// Reloads the companies on every registration (`registrations`, woken by
/// [`run_registration_listener`]) and every `every`.
async fn run_company_reloads(
    companies: Companies,
    brokers: String,
    topic: String,
    every: Duration,
    mut registrations: mpsc::Receiver<()>,
    new_instruments: mpsc::Sender<Vec<Instrument>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tick = interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick is immediate; the startup warm-up has just reloaded.
    tick.tick().await;
    loop {
        let trigger = tokio::select! {
            Some(()) = registrations.recv() => "registration",
            _ = tick.tick() => "interval",
            _ = shutdown.changed() => return,
        };
        reload_and_hand_over(
            &companies,
            Some(&brokers),
            &topic,
            &new_instruments,
            trigger,
        )
        .await;
    }
}

/// A consumer of `topic`'s only partition from its end, without a group
/// offset: it only wakes reloads, which read the whole topic themselves.
fn registration_consumer(brokers: &str, topic: &str) -> anyhow::Result<StreamConsumer> {
    let consumer: StreamConsumer = ClientConfig::new()
        .set("bootstrap.servers", brokers)
        .set(
            "group.id",
            format!("saxo-stream-registrations-{}", std::process::id()),
        )
        .set("enable.auto.commit", "false")
        .create()
        .context("creating the registration consumer")?;
    let mut tpl = TopicPartitionList::new();
    tpl.add_partition_offset(topic, 0, Offset::End)?;
    consumer.assign(&tpl)?;
    Ok(consumer)
}

/// Wakes a company reload for every message on `company.tickers`. Never does
/// the reload itself: `wake` holds one pending reload, so a burst of
/// registrations coalesces into one and the consumer never waits.
async fn run_registration_listener(
    consumer: StreamConsumer,
    wake: mpsc::Sender<()>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            msg = consumer.recv() => match msg {
                Ok(msg) => {
                    log_registration(msg.payload(), &registry::Origin::from_kafka(msg.headers()));
                    let _ = wake.try_send(());
                }
                Err(e) => {
                    warn!(error = %e, "registration listener: Kafka error");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            },
            _ = shutdown.changed() => return,
        }
    }
}

/// Logs a live `company.tickers` message with its sender headers, before the
/// reload it wakes applies it. Returns what it logged, for the tests.
fn log_registration(payload: Option<&[u8]>, origin: &registry::Origin) -> Option<String> {
    use prost::Message as _;
    let r = model::generated::TickerRegistration::decode(payload?).ok()?;
    let (ticker, exchange_mic) = model::registry::listing_key(&r)?;
    let action = if r.unregister {
        "unregister"
    } else {
        "registration"
    };
    info!(
        %ticker,
        %exchange_mic,
        action,
        sender = origin.sender(),
        cli_version = origin.cli_version(),
        command = origin.command(),
        "registry message received; reloading companies"
    );
    Some(format!(
        "{action} {ticker}:{exchange_mic} sender={}",
        origin.sender()
    ))
}

/// A registered company to stream and sync.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SaxoInstrument {
    ticker: String,
    exchange_mic: String,
    isin: Option<String>,
    currency: String,
}

impl SaxoInstrument {
    /// Key of the blocked-instrument map and of logs: `ticker` alone is not
    /// unique across exchanges.
    fn key(&self) -> String {
        format!("{}:{}", self.ticker, self.exchange_mic)
    }

    fn query(&self) -> InstrumentQuery<'_> {
        InstrumentQuery {
            ticker: &self.ticker,
            exchange_mic: &self.exchange_mic,
            isin: self.isin.as_deref(),
            registry_currency: Some(&self.currency),
        }
    }
}

/// Every registered company on one of `mics`, ordered by MIC then ticker.
async fn load_saxo_instruments(
    pool: &sqlx::PgPool,
    mics: &[String],
) -> anyhow::Result<Vec<SaxoInstrument>> {
    let rows = sqlx::query(
        "SELECT ticker, exchange_mic, isin, currency FROM companies \
         WHERE exchange_mic = ANY($1) ORDER BY exchange_mic, ticker",
    )
    .bind(mics)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| SaxoInstrument {
            ticker: r.get("ticker"),
            exchange_mic: r.get("exchange_mic"),
            isin: r.get("isin"),
            currency: r.get("currency"),
        })
        .collect())
}

/// Instrument count per MIC, in `mics` order, for the start-up log.
fn count_per_mic<'a>(mics: &'a [String], list: &[SaxoInstrument]) -> Vec<(&'a str, usize)> {
    mics.iter()
        .map(|m| {
            (
                m.as_str(),
                list.iter().filter(|i| &i.exchange_mic == m).count(),
            )
        })
        .collect()
}

/// Parses `MIC=ExchangeId` pairs.
fn parse_exchange_overrides(
    pairs: &[String],
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    pairs
        .iter()
        .filter(|p| !p.trim().is_empty())
        .map(|p| {
            let (mic, id) = p
                .split_once('=')
                .with_context(|| format!("SAXO_EXCHANGE_IDS entry '{p}' is not MIC=ExchangeId"))?;
            Ok((mic.trim().to_string(), id.trim().to_string()))
        })
        .collect()
}

// `expires_at_unix == 0` means no confirmed-valid token exists yet (first
// boot, or waiting for re-registration after a rejected one, NEX-107) —
// treated as healthy since restarting can't fix either case and the fix is
// already in progress.
fn refresh_token_healthy(token_expires_at_unix: &AtomicI64, now_unix: i64) -> bool {
    let expires_at = token_expires_at_unix.load(Ordering::Relaxed);
    expires_at == 0 || expires_at > now_unix
}

async fn db_reachable(pool: &sqlx::PgPool) -> bool {
    tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query("SELECT 1").execute(pool),
    )
    .await
    .map(|result| result.is_ok())
    .unwrap_or(false)
}

fn combine_health(db_ok: bool, token_ok: bool) -> (&'static str, String) {
    let mut problems = Vec::new();
    if !db_ok {
        problems.push("database unavailable");
    }
    if !token_ok {
        problems.push("refresh token expired");
    }
    if problems.is_empty() {
        ("200 OK", "ok".to_string())
    } else {
        ("503 Service Unavailable", problems.join(", "))
    }
}

/// Flat JSON body accepted by `POST /tokens`, sent by `nexus saxo auth`.
#[derive(serde::Deserialize)]
struct TokenRegistrationBody {
    access_token: String,
    refresh_token: String,
    access_token_expires_at: chrono::DateTime<chrono::Utc>,
    refresh_token_expires_at: chrono::DateTime<chrono::Utc>,
}

impl From<TokenRegistrationBody> for RotatedToken {
    fn from(b: TokenRegistrationBody) -> Self {
        RotatedToken {
            access_token: SaxoToken {
                access_token: b.access_token,
                expires_at: b.access_token_expires_at,
            },
            refresh_token: b.refresh_token,
            refresh_token_expires_at: b.refresh_token_expires_at,
        }
    }
}

enum RegistrationOutcome {
    Registered(RotatedToken),
    Rejected,
}

// Called after `handle_connection` has already consumed the request line.
async fn read_registration_body(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    write_half: &mut OwnedWriteHalf,
) -> RegistrationOutcome {
    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await.is_err() {
            let _ = write_half
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .await;
            return RegistrationOutcome::Rejected;
        }
        if line.trim().is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }

    if content_length == 0 {
        let _ = write_half
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await;
        return RegistrationOutcome::Rejected;
    }

    let mut body = vec![0u8; content_length];
    if reader.read_exact(&mut body).await.is_err() {
        let _ = write_half
            .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
            .await;
        return RegistrationOutcome::Rejected;
    }

    match serde_json::from_slice::<TokenRegistrationBody>(&body) {
        Ok(reg) if !reg.access_token.is_empty() && !reg.refresh_token.is_empty() => {
            let _ = write_half
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
            RegistrationOutcome::Registered(reg.into())
        }
        _ => {
            let _ = write_half
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .await;
            RegistrationOutcome::Rejected
        }
    }
}

async fn handle_connection(
    stream: tokio::net::TcpStream,
    pool: sqlx::PgPool,
    token_expires_at_unix: Arc<AtomicI64>,
    prometheus_handle: PrometheusHandle,
    registration_tx: mpsc::Sender<RotatedToken>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await.is_err() {
        return;
    }
    let request_line = request_line.trim_end().to_string();

    if request_line.starts_with("GET /metrics") {
        let now_unix = Utc::now().timestamp();
        let expires_at = token_expires_at_unix.load(Ordering::Relaxed);
        let seconds_remaining: f64 = if expires_at > 0 {
            (expires_at - now_unix).max(0) as f64
        } else {
            -1.0
        };
        gauge!("saxo_refresh_token_seconds_remaining").set(seconds_remaining);
        let body = prometheus_handle.render();
        let response = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Length: {}\r\n\
             Content-Type: text/plain; version=0.0.4\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = write_half.write_all(response.as_bytes()).await;
        return;
    }

    if request_line.starts_with("POST /tokens") {
        if let RegistrationOutcome::Registered(rotated) =
            read_registration_body(&mut reader, &mut write_half).await
        {
            info!("Saxo tokens received via POST /tokens");
            // No-op if nobody's currently waiting (channel full or closed).
            let _ = registration_tx.try_send(rotated);
        }
        return;
    }

    if request_line.contains(" /tokens ") {
        let _ = write_half
            .write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nAllow: POST\r\n\r\n",
            )
            .await;
        return;
    }

    let db_ok = db_reachable(&pool).await;
    let token_ok = refresh_token_healthy(&token_expires_at_unix, Utc::now().timestamp());
    let (status, body) = combine_health(db_ok, token_ok);
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: text/plain\r\n\r\n{body}",
        body.len()
    );
    let _ = write_half.write_all(response.as_bytes()).await;
}

async fn run_http_server(
    listener: TcpListener,
    pool: sqlx::PgPool,
    token_expires_at_unix: Arc<AtomicI64>,
    prometheus_handle: PrometheusHandle,
    registration_tx: mpsc::Sender<RotatedToken>,
) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(handle_connection(
                    stream,
                    pool.clone(),
                    token_expires_at_unix.clone(),
                    prometheus_handle.clone(),
                    registration_tx.clone(),
                ));
            }
            Err(e) => {
                warn!(error = %e, "health endpoint accept error");
            }
        }
    }
}

async fn wait_for_registration(
    registration_rx: &mut mpsc::Receiver<RotatedToken>,
) -> anyhow::Result<RotatedToken> {
    let mut heartbeat = interval(Duration::from_secs(60));
    heartbeat.tick().await;

    loop {
        tokio::select! {
            token = registration_rx.recv() => {
                return token.context("registration channel closed unexpectedly");
            }
            _ = heartbeat.tick() => {
                info!("waiting for Saxo token registration via POST /tokens");
                continue;
            }
        }
    }
}

// Shared by both the fresh-bootstrap and NEX-107 recovery paths. Does NOT
// call `SaxoAuth::refresh()` on the token it receives — it's already valid,
// and Saxo invalidates the old refresh token the instant it's used.
#[allow(clippy::too_many_arguments)]
async fn bootstrap_from_registration(
    registration_rx: &mut mpsc::Receiver<RotatedToken>,
    http: reqwest::Client,
    saxo_auth_base: &str,
    saxo_client_id: &str,
    saxo_client_secret: &str,
    pg_store: &PgTokenStore,
    pool: sqlx::PgPool,
    token_expires_at_unix: &Arc<AtomicI64>,
) -> anyhow::Result<(SaxoToken, SaxoAuth)> {
    let rotated = wait_for_registration(registration_rx).await?;

    pg_store.save(&rotated).await;
    token_expires_at_unix.store(
        rotated.refresh_token_expires_at.timestamp(),
        Ordering::Relaxed,
    );

    let initial = rotated.access_token.clone();
    let token_store: Arc<dyn TokenStore> = Arc::new(PgTokenStore { pool });
    let auth = SaxoAuth::new(
        http,
        format!("{saxo_auth_base}/token"),
        saxo_client_id,
        saxo_client_secret,
        rotated.refresh_token,
        token_store,
    );

    Ok((initial, auth))
}

/// Puts `inst`'s Uic into the quote path's map.
fn store_quote_uic(uics: &UicMap, inst: &SaxoInstrument, uic: u64) {
    uics.write().unwrap_or_else(|e| e.into_inner()).insert(
        saxo_quotes::key(&inst.ticker, &inst.exchange_mic),
        QuoteInstrument { uic },
    );
}

/// Drops every company from the quote path's map that is not in `registered`,
/// and returns how many remain. A registered company keeps its Uic even when a
/// later lookup fails (a Uic never changes).
fn prune_quote_uics(uics: &UicMap, registered: &[SaxoInstrument]) -> usize {
    let keys: std::collections::HashSet<(String, String)> = registered
        .iter()
        .map(|i| saxo_quotes::key(&i.ticker, &i.exchange_mic))
        .collect();
    let mut map = uics.write().unwrap_or_else(|e| e.into_inner());
    map.retain(|k, _| keys.contains(k));
    gauge!("saxo_quote_instruments").set(map.len() as f64);
    map.len()
}

/// Resolves a pair the quote handler did not know, if it is a registered
/// company on `mics`.
async fn resolve_unknown_quote_pair(
    pool: &sqlx::PgPool,
    resolver: &UicResolver,
    shared_token: &SharedToken,
    uics: &UicMap,
    mics: &[String],
    (ticker, mic): (String, String),
) {
    if !mics.contains(&mic) {
        return;
    }
    let row = sqlx::query(
        "SELECT ticker, exchange_mic, isin, currency FROM companies \
         WHERE upper(ticker) = $1 AND exchange_mic = $2 LIMIT 1",
    )
    .bind(&ticker)
    .bind(&mic)
    .fetch_optional(pool)
    .await;
    let inst = match row {
        Ok(Some(r)) => SaxoInstrument {
            ticker: r.get("ticker"),
            exchange_mic: r.get("exchange_mic"),
            isin: r.get("isin"),
            currency: r.get("currency"),
        },
        Ok(None) => return,
        Err(e) => {
            warn!(ticker, mic, error = %e, "quotes: company lookup failed");
            return;
        }
    };
    let access_token = shared_token.lock().unwrap().access_token.clone();
    match resolver
        .resolve_with_cfd_check(&inst.query(), &access_token)
        .await
    {
        Ok(r) => {
            info!(
                key = inst.key(),
                uic = r.uic,
                "quotes: resolved a newly asked-for company"
            );
            store_quote_uic(uics, &inst, r.uic);
            gauge!("saxo_quote_instruments")
                .set(uics.read().unwrap_or_else(|e| e.into_inner()).len() as f64);
        }
        Err(e) => warn!(
            key = inst.key(),
            error = error_chain(&e),
            "quotes: Uic resolution failed"
        ),
    }
}

/// Looks up each unknown pair the quote handler queues, at most once per
/// `QUOTE_UNKNOWN_COOLDOWN` per pair.
async fn run_quote_unknowns(
    pool: sqlx::PgPool,
    resolver: Arc<UicResolver>,
    shared_token: SharedToken,
    uics: UicMap,
    mics: Vec<String>,
    mut unknown: mpsc::Receiver<(String, String)>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tried: std::collections::HashMap<(String, String), std::time::Instant> =
        std::collections::HashMap::new();
    loop {
        tokio::select! {
            Some(pair) = unknown.recv() => {
                let now = std::time::Instant::now();
                tried.retain(|_, at| now.duration_since(*at) < QUOTE_UNKNOWN_COOLDOWN);
                if tried.contains_key(&pair) {
                    continue;
                }
                tried.insert(pair.clone(), now);
                resolve_unknown_quote_pair(&pool, &resolver, &shared_token, &uics, &mics, pair)
                    .await;
            }
            _ = shutdown.changed() => return,
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::from_path(concat!(env!("CARGO_MANIFEST_DIR"), "/.env")).ok();
    tracing_subscriber::fmt::init();

    let args = Args::parse();

    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect(&args.database_url)
        .await
        .context("failed to connect to postgres")?;

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .context("migrations failed")?;

    let producer = Arc::new(
        ChronicleProducer::new(&args.kafka_brokers).context("failed to create Kafka producer")?,
    );

    let prometheus_handle = PrometheusBuilder::new()
        .set_buckets_for_metric(
            Matcher::Full("saxo_daily_bars_sweep_duration_seconds".to_string()),
            SWEEP_DURATION_BUCKETS,
        )
        .context("invalid sweep duration buckets")?
        .set_buckets_for_metric(
            Matcher::Full("saxo_api_request_duration_seconds".to_string()),
            alpha::saxo::api_metrics::DURATION_BUCKETS,
        )
        .context("invalid API duration buckets")?
        .set_buckets_for_metric(
            Matcher::Full("saxo_quote_seconds".to_string()),
            saxo_quotes::QUOTE_BUCKETS,
        )
        .context("invalid quote duration buckets")?
        .set_buckets_for_metric(
            Matcher::Full("saxo_quote_upstream_seconds".to_string()),
            saxo_quotes::QUOTE_BUCKETS,
        )
        .context("invalid quote upstream buckets")?
        .set_buckets_for_metric(
            Matcher::Full("saxo_bars_request_seconds".to_string()),
            saxo_quotes::BARS_BUCKETS,
        )
        .context("invalid bars duration buckets")?
        .set_buckets_for_metric(
            Matcher::Full("saxo_quote_stream_fanout_seconds".to_string()),
            saxo_quote_stream::FANOUT_BUCKETS,
        )
        .context("invalid fan-out buckets")?
        .set_buckets_for_metric(
            Matcher::Full("saxo_quote_stream_saxo_lag_seconds".to_string()),
            saxo_quote_stream::SAXO_LAG_BUCKETS,
        )
        .context("invalid Saxo lag buckets")?
        .install_recorder()
        .context("failed to install Prometheus recorder")?;
    // Same series `telemetry::serve` sets: this service has its own /metrics route
    // because the health server is shared with /tokens.
    gauge!("nexus_build_info", "service" => "saxo-stream", "version" => env!("CARGO_PKG_VERSION"))
        .set(1.0);
    alpha::saxo::api_metrics::describe();
    saxo_quotes::describe();
    saxo_quotes::describe_bars();
    saxo_quote_stream::describe();
    describe_gauge!(
        "saxo_quote_instruments",
        "Registered companies with a resolved Uic in the quote path's map."
    );
    for outcome in ["ok", "error"] {
        counter!("saxo_token_refreshes_total", "outcome" => outcome).absolute(0);
        counter!("saxo_daily_bars_backfills_total", "outcome" => outcome).absolute(0);
    }

    describe_gauge!(
        "saxo_refresh_token_seconds_remaining",
        "Seconds until the Saxo refresh token expires. \
         -1 means no successful rotation has occurred yet."
    );
    describe_counter!(
        "saxo_refresh_token_failures_total",
        "Total number of Saxo token refresh failures since startup."
    );
    describe_gauge!(
        "saxo_daily_bars_last_success_timestamp",
        "Unix time of the last daily-bar sweep in which every Nordic instrument \
         was fetched and published. Alert on staleness."
    );
    describe_counter!(
        "saxo_daily_bars_failures_total",
        "Daily-bar sync failures (Uic resolution, chart fetch, publish) since startup."
    );
    describe_counter!(
        "saxo_token_refreshes_total",
        "Saxo token refresh attempts since startup, by outcome (ok, error)."
    );
    describe_histogram!(
        "saxo_daily_bars_sweep_duration_seconds",
        "Duration of a daily-bar sweep over every registered instrument."
    );
    describe_gauge!(
        "saxo_daily_bars_sweep_instruments",
        "Instruments in the last daily-bar sweep."
    );
    describe_counter!(
        "saxo_daily_bars_published_total",
        "Bars published to market.daily_bars, by exchange (recent days are re-published every sweep)."
    );
    describe_gauge!(
        "saxo_daily_bars_latest_date_timestamp_seconds",
        "Date of the newest bar per instrument as midnight UTC; 0 once the instrument is deregistered."
    );
    describe_counter!(
        "saxo_daily_bars_backfills_total",
        "Full history backfills (first sight of a ticker), by outcome."
    );

    let token_expires_at_unix = Arc::new(AtomicI64::new(0));

    // Bound before anything else that could fail or block — /health is
    // servable from here on for the rest of the process lifetime.
    let health_listener = TcpListener::bind(format!("0.0.0.0:{}", args.health_port))
        .await
        .with_context(|| {
            format!(
                "failed to bind health/metrics/tokens endpoint on port {}",
                args.health_port
            )
        })?;
    info!(
        port = args.health_port,
        "health/metrics/tokens endpoint listening"
    );

    let (registration_tx, mut registration_rx) = mpsc::channel::<RotatedToken>(1);
    tokio::spawn(run_http_server(
        health_listener,
        pool.clone(),
        token_expires_at_unix.clone(),
        prometheus_handle.clone(),
        registration_tx,
    ));

    let saxo_mics: Vec<String> = args
        .saxo_mics
        .iter()
        .map(|m| m.trim().to_uppercase())
        .filter(|m| !m.is_empty())
        .collect();

    let quote_token: TokenSlot = Arc::new(std::sync::OnceLock::new());
    let quote_uics: UicMap = Arc::default();
    let (quote_unknown_tx, quote_unknown_rx) = mpsc::channel(QUOTE_UNKNOWN_QUEUE);
    let quote_http = reqwest::Client::builder()
        .user_agent("nexus lasse.alm@gsfleet.io")
        .timeout(QUOTE_HTTP_TIMEOUT)
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .context("failed to build quote HTTP client")?;
    let quote_listener = TcpListener::bind(format!("0.0.0.0:{}", args.quote_port))
        .await
        .with_context(|| format!("failed to bind quote endpoint on port {}", args.quote_port))?;
    info!(port = args.quote_port, "quote endpoint listening");
    let stream_http = reqwest::Client::builder()
        .user_agent("nexus lasse.alm@gsfleet.io")
        .timeout(STREAM_HTTP_TIMEOUT)
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .context("failed to build streaming HTTP client")?;
    let quote_stream = saxo_quote_stream::spawn(
        StreamDeps {
            client: InfoPriceStreamClient::new(
                stream_http,
                &args.saxo_api_base,
                &args.saxo_streaming_ws_url,
                &args.saxo_streaming_authorize_url,
            ),
            token: quote_token.clone(),
            uics: quote_uics.clone(),
            unknown: quote_unknown_tx.clone(),
        },
        StreamSettings {
            heartbeat_timeout: Duration::from_secs(args.saxo_stream_heartbeat_timeout),
            client_queue: args.quote_stream_client_queue,
            max_uics_per_subscription: args.saxo_stream_max_uics_per_subscription,
            ..StreamSettings::default()
        },
    );
    let quote_router = saxo_quotes::router(Arc::new(QuoteState {
        bars: alpha::saxo::BarsClient::new(
            reqwest::Client::builder()
                .user_agent("nexus lasse.alm@gsfleet.io")
                .timeout(saxo_quotes::BARS_DEADLINE)
                .tcp_keepalive(Duration::from_secs(30))
                .build()
                .context("failed to build bars HTTP client")?,
            &args.saxo_api_base,
        )
        .with_version(args.saxo_chart_version.clone()),
        client: QuoteClient::new(quote_http, &args.saxo_api_base),
        token: quote_token.clone(),
        uics: quote_uics.clone(),
        unknown: quote_unknown_tx,
    }))
    .merge(saxo_quote_stream::router(quote_stream));
    tokio::spawn(async move {
        if let Err(e) = axum::serve(quote_listener, quote_router).await {
            error!(error = %e, "quote endpoint stopped");
        }
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let shutdown_tx = Arc::new(shutdown_tx);
    {
        let tx = shutdown_tx.clone();
        tokio::spawn(async move {
            signal::ctrl_c().await.ok();
            info!("SIGTERM/SIGINT received — shutting down");
            let _ = tx.send(true);
        });
    }

    registry::sync_or_warn(&pool, Some(&args.kafka_brokers), &args.tickers_topic).await;
    let tickers = load_saxo_instruments(&pool, &saxo_mics)
        .await
        .unwrap_or_default();
    if tickers.is_empty() {
        warn!(
            mics = ?saxo_mics,
            "no Nordic instruments registered yet — register via: nexus register GOMX.ST; \
             a registration reloads the list within seconds"
        );
    } else {
        info!(count = tickers.len(), per_mic = ?count_per_mic(&saxo_mics, &tickers),
              tickers = ?tickers.iter().map(SaxoInstrument::key).collect::<Vec<_>>(),
              "loaded Nordic instruments");
    }

    let http = reqwest::Client::builder()
        .user_agent("nexus lasse.alm@gsfleet.io")
        .build()
        .context("failed to build HTTP client")?;

    // The one resolver of every company reload and the quote path; it caches
    // Uics for the process lifetime. Its own client, so every reference call
    // has a timeout (reloads also bound each company by RESOLVE_DEADLINE).
    let resolver_http = reqwest::Client::builder()
        .user_agent("nexus lasse.alm@gsfleet.io")
        .connect_timeout(Duration::from_secs(5))
        .timeout(RESOLVER_HTTP_TIMEOUT)
        .build()
        .context("failed to build resolver HTTP client")?;
    let uic_resolver = Arc::new(
        UicResolver::new(resolver_http, &args.saxo_api_base)
            .with_exchange_ids(parse_exchange_overrides(&args.saxo_exchange_ids)?),
    );
    let pg_store = PgTokenStore { pool: pool.clone() };

    let stored = match pg_store.load_refresh_token().await {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, "failed to read oauth_tokens — treating as empty (bootstrap mode)");
            None
        }
    };

    let (initial_token, mut saxo_auth): (SaxoToken, SaxoAuth) = if let Some(refresh_token) = stored
    {
        info!(
            "loaded refresh token from oauth_tokens — calling refresh() for initial access token"
        );
        let token_store: Arc<dyn TokenStore> = Arc::new(PgTokenStore { pool: pool.clone() });
        let mut auth = SaxoAuth::new(
            http.clone(),
            format!("{}/token", args.saxo_auth_base),
            args.saxo_client_id.clone(),
            args.saxo_client_secret.clone(),
            refresh_token,
            token_store,
        );
        match initial_refresh(&mut auth, INITIAL_REFRESH_BACKOFF).await {
            Ok(rotated) => {
                token_expires_at_unix.store(
                    rotated.refresh_token_expires_at.timestamp(),
                    Ordering::Relaxed,
                );
                (rotated.access_token, auth)
            }
            Err(e) => {
                // Restarting can't fix an invalid external credential, so
                // exiting here would only crash-loop forever (NEX-107).
                error!(
                    error = error_chain(&e),
                    "initial refresh of stored Saxo token failed — waiting for \
                     re-registration via `nexus saxo auth` instead of exiting"
                );
                token_expires_at_unix.store(0, Ordering::Relaxed);
                bootstrap_from_registration(
                    &mut registration_rx,
                    http.clone(),
                    &args.saxo_auth_base,
                    &args.saxo_client_id,
                    &args.saxo_client_secret,
                    &pg_store,
                    pool.clone(),
                    &token_expires_at_unix,
                )
                .await?
            }
        }
    } else {
        bootstrap_from_registration(
            &mut registration_rx,
            http.clone(),
            &args.saxo_auth_base,
            &args.saxo_client_id,
            &args.saxo_client_secret,
            &pg_store,
            pool.clone(),
            &token_expires_at_unix,
        )
        .await?
    };

    drop(registration_rx);

    let shared_token: SharedToken = Arc::new(Mutex::new(initial_token));
    if quote_token.set(shared_token.clone()).is_err() {
        warn!("quote token slot was already set");
    }
    tokio::spawn(run_quote_unknowns(
        pool.clone(),
        uic_resolver.clone(),
        shared_token.clone(),
        quote_uics.clone(),
        saxo_mics.clone(),
        quote_unknown_rx,
        shutdown_rx.clone(),
    ));

    {
        let shared_token = shared_token.clone();
        let token_expires_at_unix = token_expires_at_unix.clone();
        tokio::spawn(async move {
            let mut ticker = interval(Duration::from_secs(30));
            // After a permanent refresh failure, try again only this often.
            let mut retry_at: Option<std::time::Instant> = None;
            loop {
                ticker.tick().await;
                if retry_at.is_some_and(|t| std::time::Instant::now() < t) {
                    continue;
                }

                let needs_refresh = shared_token
                    .lock()
                    .unwrap()
                    .expires_within_secs(TOKEN_REFRESH_THRESHOLD_SECS);
                if !needs_refresh {
                    continue;
                }

                match saxo_auth.refresh().await {
                    Ok(rotated) => {
                        retry_at = None;
                        // Drives both /health and the seconds-remaining metric.
                        token_expires_at_unix.store(
                            rotated.refresh_token_expires_at.timestamp(),
                            Ordering::Relaxed,
                        );
                        *shared_token.lock().unwrap() = rotated.access_token;
                        info!("Saxo access token rotated");
                    }
                    Err(e) if e.is_transient() => {
                        counter!("saxo_refresh_token_failures_total").increment(1);
                        error!(
                            error = error_chain(&e),
                            "Saxo token refresh failed — will retry next tick"
                        );
                    }
                    Err(e) => {
                        counter!("saxo_refresh_token_failures_total").increment(1);
                        retry_at = Some(std::time::Instant::now() + Duration::from_secs(10 * 60));
                        error!(error = error_chain(&e),
                               "Saxo rejected the token refresh — register a new token (nexus saxo auth); retrying every 10 min");
                    }
                }
            }
        });
    }

    let companies = Companies {
        pool: pool.clone(),
        resolver: uic_resolver.clone(),
        shared_token: shared_token.clone(),
        quote_uics: quote_uics.clone(),
        mics: saxo_mics.clone(),
        unresolved_series: Arc::default(),
        reloaded_uics: Arc::default(),
        resolve_deadline: RESOLVE_DEADLINE,
        lock: Arc::default(),
    };
    let (new_instruments_tx, new_instruments_rx) = mpsc::channel(NEW_INSTRUMENTS_QUEUE);
    let daily_bars = run_daily_bars(
        companies.clone(),
        http.clone(),
        args.saxo_api_base.clone(),
        args.saxo_chart_version.clone(),
        Arc::new(KafkaBarSink {
            producer: producer.clone(),
            topic: args.daily_bars_topic.clone(),
        }),
        new_instruments_rx,
        shutdown_rx.clone(),
    );
    let (wake_tx, wake_rx) = mpsc::channel::<()>(1);
    match registration_consumer(&args.kafka_brokers, &args.tickers_topic) {
        Ok(consumer) => {
            tokio::spawn(run_registration_listener(
                consumer,
                wake_tx,
                shutdown_rx.clone(),
            ));
        }
        Err(e) => error!(
            error = format!("{e:#}"),
            "registration listener not started; companies reload every COMPANY_RELOAD_INTERVAL"
        ),
    }
    let reloads = run_company_reloads(
        companies.clone(),
        args.kafka_brokers.clone(),
        args.tickers_topic.clone(),
        Duration::from_secs(args.company_reload_interval.max(30)),
        wake_rx,
        new_instruments_tx,
        shutdown_rx.clone(),
    );
    tokio::spawn(async move {
        // The startup warm-up of the quote path's Uic map, before the first
        // sweep; the reloads start after it, so it alone counts as the first.
        match companies.reload("startup").await {
            Ok(r) => info!(
                resolved = r.resolved.len(),
                registered = r.registered.len(),
                unresolved = r.unresolved.len(),
                "quotes: Uic map warm"
            ),
            Err(e) => {
                error!(error = %e, "quotes: failed to load registered companies for the warm-up")
            }
        }
        tokio::spawn(reloads);
        daily_bars.await;
    });

    info!("token refresh and daily-bar sync running");
    let mut shutdown = shutdown_rx.clone();
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            break;
        }
    }

    info!("saxo_stream shut down cleanly");
    Ok(())
}

#[cfg(test)]
mod backoff_tests {
    use super::*;

    #[test]
    fn instruments_are_keyed_by_ticker_and_mic_and_counted_per_mic() {
        let inst = |t: &str, m: &str| SaxoInstrument {
            ticker: t.into(),
            exchange_mic: m.into(),
            isin: None,
            currency: "SEK".into(),
        };
        let list = vec![
            inst("ABC", "XSTO"),
            inst("ABC", "XCSE"),
            inst("NOVO-B", "XCSE"),
        ];
        assert_ne!(list[0].key(), list[1].key());
        let mics: Vec<String> = ["FNSE", "XSTO", "XCSE", "FNDK"].map(String::from).to_vec();
        assert_eq!(
            count_per_mic(&mics, &list),
            vec![("FNSE", 0), ("XSTO", 1), ("XCSE", 2), ("FNDK", 0)]
        );
        assert_eq!(list[2].query().isin, None);
    }

    /// Every MIC the stream covers by default must have a built-in ExchangeId,
    /// or its companies could never be resolved.
    #[test]
    fn every_default_mic_has_a_saxo_exchange_id_and_a_time_zone() {
        use clap::Parser;
        let args = Args::parse_from([
            "saxo_stream",
            "--database-url=x",
            "--kafka-brokers=x",
            "--saxo-client-id=x",
            "--saxo-client-secret=x",
        ]);
        let mics: Vec<&str> = args.saxo_mics.iter().map(String::as_str).collect();
        assert_eq!(mics, ["FNSE", "XSTO", "XCSE", "FNDK", "XHEL", "FNFI"]);
        assert_eq!(mics, model::asset::mic::NORDIC);
        for m in mics {
            assert!(alpha::saxo::exchange_ids::default_for(m).is_some(), "{m}");
            assert!(model::exchange::timezone(m).is_some(), "{m}");
            assert!(model::asset::mic::currency(m).is_some(), "{m}");
        }
    }

    #[test]
    fn exchange_id_overrides_are_parsed() {
        let got =
            parse_exchange_overrides(&["XCSE=CSE".into(), " FNDK = CSE_FN-DK ".into()]).unwrap();
        assert_eq!(got["XCSE"], "CSE");
        assert_eq!(got["FNDK"], "CSE_FN-DK");
        assert!(parse_exchange_overrides(&["XCSE".into()]).is_err());
        assert!(parse_exchange_overrides(&[]).unwrap().is_empty());
    }

    #[test]
    fn chart_failures_are_classified_through_the_anyhow_chain() {
        let bad_request = anyhow::Error::new(ChartError::Status(reqwest::StatusCode::BAD_REQUEST))
            .context("chart request for GOMX");
        assert!(!is_transient_failure(&bad_request));
        let unavailable =
            anyhow::Error::new(ChartError::Status(reqwest::StatusCode::SERVICE_UNAVAILABLE))
                .context("chart request for GOMX");
        assert!(is_transient_failure(&unavailable));
        assert!(is_transient_failure(&anyhow::anyhow!("kafka down")));
    }

    #[test]
    fn backoff_doubles_to_the_cap() {
        let mut backoff = sweep_backoff().build();
        let waits: Vec<u64> = (0..6)
            .map(|_| backoff_step(&mut backoff, None).as_secs() / 60)
            .collect();
        assert_eq!(waits, [15, 30, 60, 120, 120, 120]);
    }

    #[test]
    fn a_longer_saxo_hint_wins_but_never_shortens_the_wait() {
        let mut backoff = sweep_backoff().build();
        let wait = backoff_step(&mut backoff, Some(Duration::from_secs(3600 * 3)));
        assert_eq!(wait.as_secs(), 3600 * 3);
        let mut backoff = sweep_backoff().build();
        let wait = backoff_step(&mut backoff, Some(Duration::from_secs(5)));
        assert_eq!(wait, SWEEP_RETRY_START);
    }

    #[test]
    fn a_failed_sweep_is_retried_the_same_day() {
        let mut backoff = sweep_backoff().build();
        assert_eq!(backoff_step(&mut backoff, None).as_secs(), 15 * 60);
        assert_eq!(backoff_step(&mut backoff, None).as_secs(), 30 * 60);
    }
}

#[cfg(test)]
mod tests {

    mod initial_refresh {
        use super::super::*;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        struct NoStore;
        #[async_trait::async_trait]
        impl TokenStore for NoStore {
            async fn save(&self, _: &RotatedToken) {}
        }

        const FAST_RETRIES: usize = 3;
        const FAST: ExponentialBuilder = ExponentialBuilder::new()
            .with_min_delay(Duration::from_millis(1))
            .with_factor(1.0)
            .with_max_times(FAST_RETRIES);
        const OK: &str = r#"{"access_token":"new_acc","refresh_token":"new_ref","expires_in":1200,"refresh_token_expires_in":3600}"#;

        fn auth(server: &MockServer) -> SaxoAuth {
            SaxoAuth::new(
                reqwest::Client::new(),
                format!("{}/token", server.uri()),
                "id",
                "secret",
                "stored".to_string(),
                Arc::new(NoStore),
            )
        }

        #[tokio::test]
        async fn a_transient_failure_is_retried_instead_of_waiting_for_registration() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/token"))
                .respond_with(ResponseTemplate::new(503))
                .up_to_n_times(2)
                .with_priority(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/token"))
                .respond_with(ResponseTemplate::new(200).set_body_string(OK))
                .with_priority(2)
                .mount(&server)
                .await;
            let rotated = initial_refresh(&mut auth(&server), FAST).await.unwrap();
            assert_eq!(rotated.access_token.access_token, "new_acc");
            assert_eq!(server.received_requests().await.unwrap().len(), 3);
        }

        #[tokio::test]
        async fn a_rejected_token_is_not_retried() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(400))
                .mount(&server)
                .await;
            let err = initial_refresh(&mut auth(&server), FAST).await.unwrap_err();
            assert!(!err.is_transient());
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }

        #[tokio::test]
        async fn transient_failures_give_up_after_the_last_wait() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(503))
                .mount(&server)
                .await;
            let err = initial_refresh(&mut auth(&server), FAST).await.unwrap_err();
            assert!(err.is_transient());
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                FAST_RETRIES + 1
            );
        }
    }
    use super::*;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;

    fn token_expiry(expires_at_unix: i64) -> AtomicI64 {
        AtomicI64::new(expires_at_unix)
    }

    #[test]
    fn health_is_ok_with_valid_unexpired_token() {
        let expiry = token_expiry(2_000_000_000);
        assert!(refresh_token_healthy(&expiry, 1_000_000_000));
    }

    #[test]
    fn health_is_ok_in_brief_zero_sentinel_startup_window() {
        let expiry = token_expiry(0);
        assert!(refresh_token_healthy(&expiry, 1_000_000_000));
    }

    #[test]
    fn health_is_unhealthy_once_refresh_token_has_actually_expired() {
        let expiry = token_expiry(1_000_000_000);
        assert!(!refresh_token_healthy(&expiry, 1_000_000_001));
    }

    #[test]
    fn health_is_ok_exactly_at_expiry_boundary_minus_one() {
        let expiry = token_expiry(1_000_000_000);
        assert!(refresh_token_healthy(&expiry, 999_999_999));
    }

    #[test]
    fn combine_health_is_200_ok_when_all_criteria_pass() {
        let (status, body) = combine_health(true, true);
        assert_eq!(status, "200 OK");
        assert_eq!(body, "ok");
    }

    #[test]
    fn combine_health_is_503_when_db_unreachable() {
        let (status, body) = combine_health(false, true);
        assert_eq!(status, "503 Service Unavailable");
        assert!(body.contains("database unavailable"));
        assert!(!body.contains("refresh token expired"));
    }

    #[test]
    fn combine_health_is_503_when_token_expired() {
        let (status, body) = combine_health(true, false);
        assert_eq!(status, "503 Service Unavailable");
        assert!(body.contains("refresh token expired"));
        assert!(!body.contains("database unavailable"));
    }

    #[test]
    fn combine_health_reports_both_problems_when_both_fail() {
        let (status, body) = combine_health(false, false);
        assert_eq!(status, "503 Service Unavailable");
        assert!(body.contains("database unavailable"));
        assert!(body.contains("refresh token expired"));
    }

    #[tokio::test]
    async fn db_reachable_is_false_for_unreachable_database() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/nonexistent")
            .expect("connect_lazy should not eagerly connect");
        assert!(!db_reachable(&pool).await);
    }

    #[tokio::test]
    #[ignore = "requires DATABASE_URL"]
    async fn db_reachable_is_true_for_a_live_database() {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for this test");
        let pool = sqlx::PgPool::connect(&database_url)
            .await
            .expect("failed to connect to test Postgres");
        assert!(db_reachable(&pool).await);
    }

    fn dummy_pool() -> sqlx::PgPool {
        PgPoolOptions::new()
            .connect_lazy("postgres://user:pass@127.0.0.1:1/nonexistent")
            .expect("connect_lazy should not eagerly connect")
    }

    fn dummy_prometheus_handle() -> PrometheusHandle {
        PrometheusBuilder::new().build_recorder().handle()
    }

    const VALID_ACCESS_TOKEN: &str = "acc_test_123";
    const VALID_REFRESH_TOKEN: &str = "ref_test_456";

    fn valid_body() -> String {
        format!(
            r#"{{"access_token":"{VALID_ACCESS_TOKEN}","refresh_token":"{VALID_REFRESH_TOKEN}","access_token_expires_at":"2099-01-01T00:00:00Z","refresh_token_expires_at":"2099-01-01T01:00:00Z"}}"#
        )
    }

    fn post_request(body: &str) -> Vec<u8> {
        format!(
            "POST /tokens HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {len}\r\n\
             \r\n\
             {body}",
            len = body.len()
        )
        .into_bytes()
    }

    fn headers_and_body(body: &str) -> Vec<u8> {
        format!(
            "Host: localhost\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {len}\r\n\
             \r\n\
             {body}",
            len = body.len()
        )
        .into_bytes()
    }

    async fn registration_body_roundtrip(headers_and_body: &[u8]) -> (RegistrationOutcome, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let req = headers_and_body.to_vec();

        tokio::join!(
            async {
                let (stream, _) = listener.accept().await.unwrap();
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                read_registration_body(&mut reader, &mut write_half).await
            },
            async {
                let mut client = TcpStream::connect(addr).await.unwrap();
                client.write_all(&req).await.unwrap();
                let mut buf = Vec::new();
                client.read_to_end(&mut buf).await.unwrap();
                String::from_utf8_lossy(&buf).to_string()
            }
        )
    }

    #[tokio::test]
    async fn read_registration_body_valid_post_returns_registered() {
        let body = valid_body();
        let (outcome, response) = registration_body_roundtrip(&headers_and_body(&body)).await;

        match outcome {
            RegistrationOutcome::Registered(token) => {
                assert_eq!(token.access_token.access_token, VALID_ACCESS_TOKEN);
                assert_eq!(token.refresh_token, VALID_REFRESH_TOKEN);
            }
            RegistrationOutcome::Rejected => panic!("expected Registered, got Rejected"),
        }
        assert!(response.starts_with("HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn read_registration_body_malformed_json_returns_rejected() {
        let (outcome, response) =
            registration_body_roundtrip(&headers_and_body("this is not json")).await;
        assert!(matches!(outcome, RegistrationOutcome::Rejected));
        assert!(response.contains("400"));
    }

    #[tokio::test]
    async fn read_registration_body_missing_access_token_returns_rejected() {
        let body = format!(
            r#"{{"refresh_token":"{VALID_REFRESH_TOKEN}","access_token_expires_at":"2099-01-01T00:00:00Z","refresh_token_expires_at":"2099-01-01T01:00:00Z"}}"#
        );
        let (outcome, response) = registration_body_roundtrip(&headers_and_body(&body)).await;
        assert!(matches!(outcome, RegistrationOutcome::Rejected));
        assert!(response.contains("400"));
    }

    #[tokio::test]
    async fn read_registration_body_empty_access_token_returns_rejected() {
        let body = format!(
            r#"{{"access_token":"","refresh_token":"{VALID_REFRESH_TOKEN}","access_token_expires_at":"2099-01-01T00:00:00Z","refresh_token_expires_at":"2099-01-01T01:00:00Z"}}"#
        );
        let (outcome, response) = registration_body_roundtrip(&headers_and_body(&body)).await;
        assert!(matches!(outcome, RegistrationOutcome::Rejected));
        assert!(response.contains("400"));
    }

    #[tokio::test]
    async fn read_registration_body_missing_refresh_token_returns_rejected() {
        let body = format!(
            r#"{{"access_token":"{VALID_ACCESS_TOKEN}","access_token_expires_at":"2099-01-01T00:00:00Z","refresh_token_expires_at":"2099-01-01T01:00:00Z"}}"#
        );
        let (outcome, response) = registration_body_roundtrip(&headers_and_body(&body)).await;
        assert!(matches!(outcome, RegistrationOutcome::Rejected));
        assert!(response.contains("400"));
    }

    async fn connection_roundtrip(request: &[u8]) -> (String, mpsc::Receiver<RotatedToken>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let req = request.to_vec();
        let (tx, rx) = mpsc::channel::<RotatedToken>(1);
        let pool = dummy_pool();
        let prometheus_handle = dummy_prometheus_handle();
        let token_expires_at_unix = Arc::new(AtomicI64::new(0));

        let (_, response) = tokio::join!(
            async {
                let (stream, _) = listener.accept().await.unwrap();
                handle_connection(stream, pool, token_expires_at_unix, prometheus_handle, tx).await;
            },
            async {
                let mut client = TcpStream::connect(addr).await.unwrap();
                client.write_all(&req).await.unwrap();
                let mut buf = Vec::new();
                client.read_to_end(&mut buf).await.unwrap();
                String::from_utf8_lossy(&buf).to_string()
            }
        );

        (response, rx)
    }

    #[tokio::test]
    async fn handle_connection_get_health_reports_db_unavailable() {
        let request = b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let (response, _rx) = connection_roundtrip(request).await;
        assert!(response.starts_with("HTTP/1.1 503"));
        assert!(response.contains("database unavailable"));
    }

    #[tokio::test]
    async fn handle_connection_get_metrics_returns_200() {
        let request = b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let (response, _rx) = connection_roundtrip(request).await;
        assert!(response.starts_with("HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn handle_connection_get_tokens_returns_405() {
        let request = b"GET /tokens HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let (response, _rx) = connection_roundtrip(request).await;
        assert!(response.contains("405"));
    }

    #[tokio::test]
    async fn handle_connection_post_tokens_delivers_to_channel() {
        let body = valid_body();
        let (response, mut rx) = connection_roundtrip(&post_request(&body)).await;
        assert!(response.starts_with("HTTP/1.1 200"));
        let received = rx
            .try_recv()
            .expect("registration should reach the channel");
        assert_eq!(received.access_token.access_token, VALID_ACCESS_TOKEN);
        assert_eq!(received.refresh_token, VALID_REFRESH_TOKEN);
    }

    #[tokio::test]
    async fn wait_for_registration_blocks_then_returns_delivered_token() {
        let (tx, mut rx) = mpsc::channel::<RotatedToken>(1);
        let task = tokio::spawn(async move { wait_for_registration(&mut rx).await });

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!task.is_finished());

        tx.send(RotatedToken {
            access_token: SaxoToken {
                access_token: VALID_ACCESS_TOKEN.to_string(),
                expires_at: chrono::Utc::now() + chrono::Duration::seconds(1200),
            },
            refresh_token: VALID_REFRESH_TOKEN.to_string(),
            refresh_token_expires_at: chrono::Utc::now() + chrono::Duration::seconds(3600),
        })
        .await
        .unwrap();

        let result = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("timed out")
            .unwrap()
            .expect("wait_for_registration should succeed");
        assert_eq!(result.access_token.access_token, VALID_ACCESS_TOKEN);
        assert_eq!(result.refresh_token, VALID_REFRESH_TOKEN);
    }

    #[tokio::test]
    async fn wait_for_registration_errors_if_channel_closed() {
        let (tx, mut rx) = mpsc::channel::<RotatedToken>(1);
        drop(tx);
        assert!(wait_for_registration(&mut rx).await.is_err());
    }

    // Requires a real Postgres with a pre-seeded `oauth_tokens` row:
    //   DATABASE_URL=postgres://... cargo test -p chronicle --bin saxo_stream \
    //     -- --ignored restart_path_calls_refresh_exactly_once
    #[tokio::test]
    #[ignore = "requires DATABASE_URL with a pre-seeded oauth_tokens row"]
    async fn restart_path_calls_refresh_exactly_once() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for this test");
        let pool = sqlx::PgPool::connect(&database_url)
            .await
            .expect("failed to connect to test Postgres");

        sqlx::query(
            "INSERT INTO oauth_tokens (source, refresh_token, refresh_token_expires_at, updated_at)
             VALUES ($1, $2, NOW() + INTERVAL '1 hour', NOW())
             ON CONFLICT (source) DO UPDATE SET
                 refresh_token = EXCLUDED.refresh_token,
                 refresh_token_expires_at = EXCLUDED.refresh_token_expires_at,
                 updated_at = NOW()",
        )
        .bind(SAXO_TOKEN_SOURCE)
        .bind("test_refresh_token_for_restart_path")
        .execute(&pool)
        .await
        .expect("failed to seed oauth_tokens");

        let saxo_mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"access_token":"new_acc","refresh_token":"new_ref","expires_in":1200,"refresh_token_expires_in":3600}"#,
            ))
            .expect(1)
            .mount(&saxo_mock)
            .await;

        let store = PgTokenStore { pool: pool.clone() };
        let stored = store
            .load_refresh_token()
            .await
            .expect("load_refresh_token failed");
        assert!(stored.is_some());

        let token_store: Arc<dyn TokenStore> = Arc::new(PgTokenStore { pool });
        let http = reqwest::Client::new();
        let token_url = format!("{}/token", saxo_mock.uri());
        let mut auth = SaxoAuth::new(
            http,
            token_url,
            "client_id",
            "client_secret",
            stored.unwrap(),
            token_store,
        );

        let rotated = auth.refresh().await.expect("refresh() should succeed");
        assert_eq!(rotated.access_token.access_token, "new_acc");
    }

    // Requires a real Postgres for the persistence assertion:
    //   DATABASE_URL=postgres://... cargo test -p chronicle --bin saxo_stream \
    //     -- --ignored bootstrap_from_registration_recovers_and_persists_new_token
    #[tokio::test]
    #[ignore = "requires DATABASE_URL"]
    async fn bootstrap_from_registration_recovers_and_persists_new_token() {
        let database_url =
            std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for this test");
        let pool = sqlx::PgPool::connect(&database_url)
            .await
            .expect("failed to connect to test Postgres");

        let pg_store = PgTokenStore { pool: pool.clone() };
        let token_expires_at_unix = Arc::new(AtomicI64::new(0));
        let (tx, mut rx) = mpsc::channel::<RotatedToken>(1);

        tx.send(RotatedToken {
            access_token: SaxoToken {
                access_token: VALID_ACCESS_TOKEN.to_string(),
                expires_at: chrono::Utc::now() + chrono::Duration::seconds(1200),
            },
            refresh_token: VALID_REFRESH_TOKEN.to_string(),
            refresh_token_expires_at: chrono::Utc::now() + chrono::Duration::seconds(3600),
        })
        .await
        .unwrap();

        let (initial, _auth) = tokio::time::timeout(
            Duration::from_secs(2),
            bootstrap_from_registration(
                &mut rx,
                reqwest::Client::new(),
                "http://unused.invalid",
                "client_id",
                "client_secret",
                &pg_store,
                pool.clone(),
                &token_expires_at_unix,
            ),
        )
        .await
        .expect("timed out")
        .expect("bootstrap_from_registration should succeed, not exit the process");

        assert_eq!(initial.access_token, VALID_ACCESS_TOKEN);
        assert_ne!(token_expires_at_unix.load(Ordering::Relaxed), 0);

        let persisted = pg_store
            .load_refresh_token()
            .await
            .expect("load_refresh_token failed");
        assert_eq!(persisted.as_deref(), Some(VALID_REFRESH_TOKEN));
    }
}

#[cfg(test)]
mod company_reload_tests {
    use super::*;
    use model::generated::{DailyBar, TickerRegistration};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ISIN: &str = "SE0000115446";

    /// Saxo's reference data: nothing for the ticker text (`ABC-B`, `ABC B`)
    /// or as a CFD, one stock on the Stockholm exchange for the ISIN.
    async fn saxo() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ref/v1/instruments"))
            .and(query_param("Keywords", ISIN))
            .and(query_param("AssetTypes", "Stock"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"Data":[{"Identifier":4711,"AssetType":"Stock","ExchangeId":"SSE","CurrencyCode":"SEK","Symbol":"ABCb:xsto"}]}"#,
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/ref/v1/instruments"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"Data":[]}"#))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/chart/v3/charts"))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"Data":[]}"#))
            .mount(&server)
            .await;
        server
    }

    fn token() -> SharedToken {
        Arc::new(Mutex::new(SaxoToken {
            access_token: "t".into(),
            expires_at: Utc::now() + chrono::Duration::hours(1),
        }))
    }

    fn companies(pool: &sqlx::PgPool, server: &MockServer) -> Companies {
        Companies {
            pool: pool.clone(),
            resolver: Arc::new(
                UicResolver::new(reqwest::Client::new(), server.uri())
                    .with_retry(alpha::saxo::RetryPolicy::NONE),
            ),
            shared_token: token(),
            quote_uics: Arc::default(),
            mics: vec!["XSTO".into()],
            unresolved_series: Arc::default(),
            reloaded_uics: Arc::default(),
            resolve_deadline: RESOLVE_DEADLINE,
            lock: Arc::default(),
        }
    }

    #[test]
    fn a_live_registry_message_is_logged_with_its_sender() {
        use prost::Message as _;
        let unregister = TickerRegistration {
            ticker: "abc-b".into(),
            exchange_mic: "FNSE".into(),
            unregister: true,
            ..Default::default()
        };
        let origin = registry::Origin {
            sender: Some("ops@mini".into()),
            ..Default::default()
        };
        assert_eq!(
            log_registration(Some(&unregister.encode_to_vec()), &origin).as_deref(),
            Some("unregister ABC-B:FNSE sender=ops@mini")
        );
        let register = TickerRegistration {
            unregister: false,
            ..unregister
        };
        assert_eq!(
            log_registration(
                Some(&register.encode_to_vec()),
                &registry::Origin::default()
            )
            .as_deref(),
            Some("registration ABC-B:FNSE sender=unknown")
        );
        assert_eq!(log_registration(None, &origin), None);
    }

    fn registration(isin: &str) -> Vec<registry::Listing> {
        registry::replay([TickerRegistration {
            ticker: "ABC-B".into(),
            exchange_mic: "XSTO".into(),
            currency: "SEK".into(),
            isin: isin.into(),
            ..Default::default()
        }])
        .active
    }

    struct NoSink;

    #[async_trait::async_trait]
    impl BarSink for NoSink {
        async fn publish(&self, _: &DailyBar) -> Result<(), String> {
            Ok(())
        }
    }

    /// NEX-337: a share class registered without an ISIN stays unresolved and
    /// is counted; registering it again with its ISIN resolves it at the next
    /// reload (no restart, no cached failure), puts it in the quote map and
    /// hands it to the daily-bar task, whose sync backfills it.
    #[sqlx::test(migrations = "./migrations")]
    async fn a_new_isin_resolves_at_the_next_reload_and_starts_the_backfill(
        pool: sqlx::PgPool,
    ) -> anyhow::Result<()> {
        let server = saxo().await;
        let companies = companies(&pool, &server);
        registry::upsert_listings(&pool, &registration("")).await?;

        let first = companies.reload("startup").await?;
        assert_eq!(first.registered.len(), 1);
        assert!(first.resolved.is_empty() && first.newly_resolved.is_empty());
        assert!(matches!(
            first.unresolved[0].1,
            Unresolved::Saxo(UicResolverError::NotFound(_))
        ));
        assert!(companies
            .unresolved_series
            .lock()
            .unwrap()
            .contains(&("ABC-B".to_string(), "XSTO".to_string())));

        registry::upsert_listings(&pool, &registration(ISIN)).await?;
        let (tx, mut rx) = mpsc::channel(NEW_INSTRUMENTS_QUEUE);
        reload_and_hand_over(&companies, None, "company.tickers", &tx, "registration").await;
        let batch = rx
            .try_recv()
            .expect("the newly resolved company is handed over");
        assert_eq!(batch.len(), 1);
        assert_eq!((batch[0].ticker.as_str(), batch[0].uic), ("ABC-B", 4711));
        let key = saxo_quotes::key("ABC-B", "XSTO");
        assert_eq!(
            companies
                .quote_uics
                .read()
                .unwrap()
                .get(&key)
                .map(|q| q.uic),
            Some(4711)
        );

        let again = companies.reload("interval").await?;
        assert!(again.unresolved.is_empty() && again.newly_resolved.is_empty());
        assert_eq!(again.resolved.len(), 1, "resolved, not handed over twice");

        let mut client = ChartClient::new(
            reqwest::Client::new(),
            server.uri(),
            companies.shared_token.clone(),
            Duration::ZERO,
        );
        assert_eq!(
            sync_daily_bars(&pool, &mut client, &NoSink, &batch[0]).await,
            None
        );
        let state = daily_bars::load_state(&pool, "ABC-B", "XSTO")
            .await?
            .expect("the backfill recorded its progress");
        assert_eq!(state.backfilled_from, Some(daily_bars::backfill_floor()));
        Ok(())
    }

    /// A Saxo reference call that never answers ends at the deadline as a
    /// transient unresolved company: the reload returns and releases its lock,
    /// so the next reload (and the daily-bar sweep) is not blocked.
    #[sqlx::test(migrations = "./migrations")]
    async fn a_stalled_saxo_call_ends_at_the_deadline_and_frees_the_lock(
        pool: sqlx::PgPool,
    ) -> anyhow::Result<()> {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ref/v1/instruments"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(r#"{"Data":[]}"#)
                    .set_delay(Duration::from_secs(30)),
            )
            .mount(&server)
            .await;
        let companies = Companies {
            resolve_deadline: Duration::from_millis(200),
            ..companies(&pool, &server)
        };
        registry::upsert_listings(&pool, &registration(ISIN)).await?;

        let started = std::time::Instant::now();
        let reload = companies.reload("interval").await?;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert!(matches!(reload.unresolved[0].1, Unresolved::Timeout(_)));
        assert!(reload.unresolved[0].1.is_transient());
        assert!(companies.lock.try_lock().is_ok(), "the lock is released");
        let again = tokio::time::timeout(Duration::from_secs(5), companies.reload("sweep")).await;
        assert!(again.is_ok(), "the next reload is not blocked");
        Ok(())
    }

    /// A quote request that resolves the company first (it writes the quote
    /// map too) does not stop the reload from handing it to the backfill.
    #[sqlx::test(migrations = "./migrations")]
    async fn a_uic_stored_by_the_quote_path_is_still_handed_over(
        pool: sqlx::PgPool,
    ) -> anyhow::Result<()> {
        let server = saxo().await;
        let companies = companies(&pool, &server);
        registry::upsert_listings(&pool, &registration("")).await?;
        assert_eq!(companies.reload("startup").await?.unresolved.len(), 1);

        registry::upsert_listings(&pool, &registration(ISIN)).await?;
        companies.quote_uics.write().unwrap().insert(
            saxo_quotes::key("ABC-B", "XSTO"),
            QuoteInstrument { uic: 4711 },
        );
        let (tx, mut rx) = mpsc::channel(NEW_INSTRUMENTS_QUEUE);
        reload_and_hand_over(&companies, None, "company.tickers", &tx, "registration").await;
        let batch = rx
            .try_recv()
            .expect("handed over although the quote map had it");
        assert_eq!(batch[0].uic, 4711);
        Ok(())
    }

    /// An unregistered company is no longer counted as unresolved.
    #[sqlx::test(migrations = "./migrations")]
    async fn an_unregistered_company_leaves_the_unresolved_set(
        pool: sqlx::PgPool,
    ) -> anyhow::Result<()> {
        let server = saxo().await;
        let companies = companies(&pool, &server);
        registry::upsert_listings(&pool, &registration("")).await?;
        assert_eq!(companies.reload("startup").await?.unresolved.len(), 1);

        registry::delete_listings(&pool, &[("ABC-B".into(), "XSTO".into())]).await?;
        let after = companies.reload("registration").await?;
        assert!(after.registered.is_empty() && after.unresolved.is_empty());
        Ok(())
    }
}
