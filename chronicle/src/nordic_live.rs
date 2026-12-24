use chronicle_lib::nordic::calendar::MfnClient;
/// Live MFN listener (NEX-170): logs Nordic releases the moment they are published
/// and, with `KAFKA_BROKERS`, emits each company announcement to `special.events`
/// within seconds (NEX-241; queue and producer in `chronicle_lib::nordic::live_emit`),
/// and each Finnish managers' transaction to `insider.transactions` (NEX-279,
/// `chronicle_lib::nordic::live_insiders`).
///
/// Connects to MFN's unofficial WebSocket (`wss://mfn.se/all/s/nordic.json`),
/// picks out items from companies registered with an `mfn_slug`, classifies them
/// with the same rules as the hourly `nordic-reports` poll and logs one
/// structured event per new item (`event = "report_released"` for results
/// releases, `"company_news"` otherwise). With `SLACK_BOT_TOKEN`, results releases are also posted
/// to Slack channel `SLACK_CHANNEL` (NEX-222) and company announcements to
/// `SLACK_ANNOUNCEMENTS_CHANNEL` (NEX-239), each independently; the only
/// thing it writes is the `slack_report_posts` claim. The poll stays the
/// fallback for anything missed while disconnected. See `chronicle_lib::nordic::live`
/// and `chronicle_lib::nordic::live_slack`.
///
/// Exits non-zero only on a startup error (bad config, database unreachable at
/// start). Network trouble never ends the process.
use chronicle_lib::nordic::events::{KafkaSink, SPECIAL_EVENTS_TOPIC};
use chronicle_lib::nordic::inderes::{HttpInderes, DEFAULT_BASE_URL, DEFAULT_LOADER_URL};
use chronicle_lib::nordic::insiders::{InsiderSink, KafkaInsiderSink, INSIDER_TRANSACTIONS_TOPIC};
use chronicle_lib::nordic::live::{
    check_rotate_after, describe_metrics, describe_publish_metrics, handle_catchup_items,
    handle_inderes_items, handle_message_full, parse_ping_interval, parse_rotate_after,
    parse_rotate_overlap, publications, publish_live, Companies, Counters, Handling, IngestedCheck,
    Listener, Registered, SeenSet, SignalDb, SlackChannels, DEFAULT_SLACK_MAX_AGE, DEFAULT_WS_URL,
    LATENCY_BUCKETS, PONG_BUCKETS, SEEN_CAPACITY,
};
use chronicle_lib::nordic::live_catchup::{
    self, describe_catchup_metrics, page_backoff, run_coordinator, run_once, Fetched,
    SharedWatermark, Watermark, DEFAULT_FEED_URL, FLUSH_EVERY, PAGE_GAP, PAGE_TIMEOUT, USER_AGENT,
};
use chronicle_lib::nordic::live_emit::{
    describe_emit_metrics, producer_backoff, run_producer, Emitter, EMIT_LATENCY_BUCKETS,
    QUEUE_CAPACITY as EMIT_QUEUE_CAPACITY,
};
use chronicle_lib::nordic::live_inderes::{
    self, describe_inderes_metrics, run_poller, InderesBatch, PollIntervals, PollerConfig,
    BACKFILL_GAP, BATCH_CAPACITY, PUBLISH_TO_EMIT_BUCKETS,
};
use chronicle_lib::nordic::live_insiders::{
    describe_insider_metrics, run_insider_producer, InsiderQueue, INSIDER_LATENCY_BUCKETS,
    QUEUE_CAPACITY as INSIDER_QUEUE_CAPACITY,
};
use chronicle_lib::nordic::live_slack::{
    describe_metrics as describe_slack_metrics, enqueue, jobs_for_fresh, run_worker, Sessions,
    SlackApi, SlackJob, QUEUE_CAPACITY,
};
use chronicle_lib::nordic::slack::{SlackClient, DEFAULT_API_URL};
use chrono::Utc;
use clap::Parser;
use metrics::{counter, gauge};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgPool, Row};
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use telemetry::trace::LogFormat;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

const RELOAD_EVERY: Duration = Duration::from_secs(10 * 60);
const STATS_EVERY: Duration = Duration::from_secs(10 * 60);

#[derive(Parser)]
#[command(about = "Log Nordic releases live from MFN's WebSocket")]
struct Args {
    /// MFN WebSocket (JSON, not the HTML-fragment variant without `.json`).
    #[arg(long, env = "MFN_WS_URL", default_value = DEFAULT_WS_URL)]
    ws_url: String,

    /// How often a ping is sent on the MFN WebSocket, as `30` or `30s`; above 0
    /// and below 120 s, MFN's idle timeout.
    #[arg(long, env = "MFN_PING_INTERVAL", default_value = "30s", value_parser = parse_ping_interval)]
    mfn_ping_interval: Duration,

    /// Age at which the next MFN connection is opened, before the load balancer
    /// ends the current one at 300 s; `270` or `270s`, 60 s to 280 s and above
    /// `MFN_PING_INTERVAL`.
    #[arg(long, env = "MFN_ROTATE_AFTER", default_value = "270s", value_parser = parse_rotate_after)]
    mfn_rotate_after: Duration,

    /// How long the old MFN connection stays open after the next one is up; `20`
    /// or `20s`, 1 s to 60 s.
    #[arg(long, env = "MFN_ROTATE_OVERLAP", default_value = "20s", value_parser = parse_rotate_overlap)]
    mfn_rotate_overlap: Duration,

    /// Chronicle's database: the registered companies (`companies.mfn_slug`).
    #[arg(long, env = "DATABASE_URL")]
    database_url: String,

    /// Signal's database, read-only, for the poll's "already ingested" check.
    /// Without it every relevant item is logged as new.
    #[arg(long, env = "SIGNAL_DATABASE_URL")]
    signal_database_url: Option<String>,

    /// Kafka brokers. When set, released reports are published to
    /// `special.events` the moment they are seen, so they leave "upcoming"
    /// without waiting for the nightly poll. Unset: log only.
    #[arg(long, env = "KAFKA_BROKERS")]
    kafka_brokers: Option<String>,

    #[arg(long, env = "SPECIAL_EVENTS_TOPIC", default_value = SPECIAL_EVENTS_TOPIC)]
    special_events_topic: String,

    /// Topic Finnish managers' transactions are published to (with
    /// `KAFKA_BROKERS`), the topic `nordic-reports` uses.
    #[arg(long, env = "INSIDER_TRANSACTIONS_TOPIC", default_value = INSIDER_TRANSACTIONS_TOPIC)]
    insider_transactions_topic: String,

    /// Slack bot token (`chat:write`). Without it, or without any channel,
    /// Slack posting is off.
    #[arg(long, env = "SLACK_BOT_TOKEN", hide_env_values = true)]
    slack_bot_token: Option<String>,

    /// Slack channel ID (for example `C0123456789`; IDs survive renames) that
    /// results releases are posted to. Unset: reports are not posted.
    #[arg(long, env = "SLACK_CHANNEL")]
    slack_channel: Option<String>,

    /// Slack channel ID that company announcements are posted to. Unset:
    /// announcements are not posted. Independent of `SLACK_CHANNEL`.
    #[arg(long, env = "SLACK_ANNOUNCEMENTS_CHANNEL")]
    slack_announcements_channel: Option<String>,

    /// Slack Web API base URL.
    #[arg(long, env = "SLACK_API_URL", default_value = DEFAULT_API_URL)]
    slack_api_url: String,

    /// MFN's HTTP feed of the Nordic stream, read after every connect that
    /// follows a gap (startup included) to catch up on items the socket missed.
    #[arg(long, env = "MFN_FEED_URL", default_value = DEFAULT_FEED_URL)]
    feed_url: String,

    /// Releases and announcements published longer ago than this are never
    /// posted to Slack (they are still emitted and logged).
    #[arg(long, env = "SLACK_MAX_AGE_MINUTES", default_value_t = DEFAULT_SLACK_MAX_AGE.as_secs() / 60)]
    slack_max_age_minutes: u64,

    /// Port of the Prometheus `/metrics` endpoint.
    #[arg(long, env = "METRICS_PORT", default_value_t = 9464)]
    metrics_port: u16,

    /// `json` (default, one JSON object per line) or `text`.
    #[arg(long, env = "LOG_FORMAT", default_value = "json")]
    log_format: String,

    /// Seconds between two polls of a company's Inderes newsroom from 06:00 to
    /// 23:00 in its exchange's time zone on trading days.
    #[arg(long, env = "INDERES_POLL_INTERVAL_SECONDS", default_value_t = 5)]
    inderes_poll_interval_seconds: u64,

    /// Seconds between two polls of a company's Inderes newsroom outside those hours.
    #[arg(long, env = "INDERES_IDLE_POLL_INTERVAL_SECONDS", default_value_t = 60)]
    inderes_idle_poll_interval_seconds: u64,

    /// The `lang` parameter of the Inderes list request.
    #[arg(long, env = "INDERES_LANG", default_value = "en")]
    inderes_lang: String,

    /// The Inderes widget loader that sets the widget token.
    #[arg(long, env = "INDERES_LOADER_URL", default_value = DEFAULT_LOADER_URL)]
    inderes_loader_url: String,

    /// Base URL of the Inderes list and publication endpoints.
    #[arg(long, env = "INDERES_BASE_URL", default_value = DEFAULT_BASE_URL)]
    inderes_base_url: String,

    /// Kafka topic of the ticker registrations, synced into `companies` at
    /// startup and every 10 minutes (with `KAFKA_BROKERS`).
    #[arg(long, env = "KAFKA_TICKERS_TOPIC", default_value = chronicle_lib::registry::TICKERS_TOPIC)]
    tickers_topic: String,

    /// Publish the whole Inderes history of one company (`TICKER:MIC`) to
    /// `special.events`, at most 2 requests per second, then exit. Needs
    /// `KAFKA_BROKERS`; the WebSocket is not opened.
    #[arg(long, value_name = "TICKER:MIC")]
    inderes_backfill: Option<String>,
}

async fn load_companies(pool: &PgPool) -> sqlx::Result<Companies> {
    let rows = sqlx::query(
        "SELECT ticker, exchange_mic, mfn_slug, name FROM companies WHERE mfn_slug IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    Ok(Companies::new(
        rows.iter()
            .map(|r| Registered {
                ticker: r.get("ticker"),
                exchange_mic: r.get("exchange_mic"),
                mfn_slug: r.get("mfn_slug"),
                name: r.get("name"),
            })
            .collect(),
    ))
}

/// Loads the exchange calendars from signal's database. Keeps `previous` when
/// the load fails, and starts empty (no session labels) without a database.
async fn load_sessions(signal: Option<&SignalDb>, previous: &Sessions) -> Sessions {
    let Some(db) = signal else {
        return Sessions::default();
    };
    match Sessions::load(&db.0).await {
        Ok(s) => {
            if s.len() != previous.len() {
                info!(exchanges = s.len(), "exchange calendars loaded");
            }
            s
        }
        Err(e) => {
            warn!(error = %e, "loading exchange calendars failed, session labels use the last load");
            previous.clone()
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    dotenvy::from_path(concat!(env!("CARGO_MANIFEST_DIR"), "/.env")).ok();
    let args = Args::parse();
    let format = if args.log_format == "text" {
        LogFormat::Text
    } else {
        LogFormat::Json
    };
    let _tracing = match telemetry::trace::init_with("nordic-live", format) {
        Ok(guard) => guard,
        Err(e) => {
            eprintln!("nordic-live: initialising logging failed: {e:#}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(target) = args.inderes_backfill.clone() {
        return match run_inderes_backfill(&args, &target).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                error!(error = %e, "Inderes backfill failed");
                ExitCode::FAILURE
            }
        };
    }

    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!(error = %e, "nordic-live failed to start");
            ExitCode::FAILURE
        }
    }
}

/// `--inderes-backfill TICKER:MIC`: the company's whole Inderes history to
/// `special.events`, then exit.
async fn run_inderes_backfill(args: &Args, target: &str) -> anyhow::Result<()> {
    let (ticker, mic) = target
        .split_once(':')
        .filter(|(t, m)| !t.is_empty() && !m.is_empty())
        .ok_or_else(|| anyhow::anyhow!("--inderes-backfill takes TICKER:MIC, got {target:?}"))?;
    let brokers = args
        .kafka_brokers
        .as_deref()
        .filter(|b| !b.is_empty())
        .ok_or_else(|| anyhow::anyhow!("--inderes-backfill needs KAFKA_BROKERS"))?;
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&args.database_url)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    let company = live_inderes::load_companies(&pool)
        .await?
        .into_iter()
        .find(|c| c.ticker == ticker && c.exchange_mic == mic)
        .ok_or_else(|| {
            anyhow::anyhow!("{ticker}:{mic} is not registered with an Inderes widget")
        })?;
    let api = HttpInderes::new(&args.inderes_loader_url, &args.inderes_base_url, USER_AGENT)?;
    let sink = KafkaSink::low_latency(brokers, args.special_events_topic.clone())?;
    info!(ticker, exchange_mic = mic, "Inderes backfill starting");
    let summary =
        live_inderes::backfill(&api, &company, &args.inderes_lang, &sink, BACKFILL_GAP).await?;
    info!(
        ticker,
        exchange_mic = mic,
        listed = summary.listed,
        published = summary.published,
        regulatory = summary.regulatory,
        cision = summary.cision,
        failed = summary.failed,
        "Inderes backfill finished"
    );
    if summary.failed > 0 {
        anyhow::bail!("{} releases could not be read or published", summary.failed);
    }
    Ok(())
}

async fn run(args: Args) -> anyhow::Result<()> {
    check_rotate_after(args.mfn_rotate_after, args.mfn_ping_interval)
        .map_err(anyhow::Error::msg)?;
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect(&args.database_url)
        .await?;
    // The Slack claim table lives in chronicle's migrations; like the other
    // binaries, apply them so a fresh database works without waiting for the poll.
    sqlx::migrate!("./migrations").run(&pool).await?;
    let mut companies = load_companies(&pool).await?;
    info!(companies = companies.len(), url = %args.ws_url, "nordic-live starting");

    // Read-only and lazy: the live path must not depend on this database being up.
    let signal: Option<SignalDb> = match &args.signal_database_url {
        Some(url) => {
            let options =
                PgConnectOptions::from_str(url)?.options([("default_transaction_read_only", "on")]);
            let pool = PgPoolOptions::new()
                .max_connections(2)
                .acquire_timeout(Duration::from_secs(3))
                .connect_lazy_with(options);
            Some(SignalDb(pool))
        }
        None => {
            warn!("SIGNAL_DATABASE_URL not set: the poll's already-ingested check is off");
            None
        }
    };

    telemetry::serve_with_buckets(
        "nordic-live",
        args.metrics_port,
        &[
            ("nordic_live_release_latency_seconds", LATENCY_BUCKETS),
            ("nordic_live_pong_seconds", PONG_BUCKETS),
            ("nordic_live_emit_latency_seconds", EMIT_LATENCY_BUCKETS),
            (
                "nordic_live_insider_latency_seconds",
                INSIDER_LATENCY_BUCKETS,
            ),
            (
                "nordic_live_inderes_publish_to_emit_seconds",
                PUBLISH_TO_EMIT_BUCKETS,
            ),
        ],
    )
    .await?;
    describe_metrics();
    describe_slack_metrics();
    describe_publish_metrics();
    describe_emit_metrics();
    describe_insider_metrics();
    describe_catchup_metrics();
    describe_inderes_metrics();
    gauge!("nordic_live_registered_companies").set(companies.len() as f64);

    let events: Option<Arc<KafkaSink>> = match args.kafka_brokers.as_deref() {
        Some(brokers) if !brokers.is_empty() => {
            let sink = KafkaSink::low_latency(brokers, args.special_events_topic.clone())?;
            info!(topic = %args.special_events_topic,
                  "publishing released reports and company announcements to special.events");
            Some(Arc::new(sink))
        }
        _ => {
            warn!("KAFKA_BROKERS not set: emission is off, reports and announcements wait for the poll");
            None
        }
    };

    let emitter: Option<Emitter> = events.as_ref().map(|sink| {
        let (emitter, jobs) = Emitter::channel(EMIT_QUEUE_CAPACITY);
        tokio::spawn(run_producer(sink.clone(), jobs, producer_backoff()));
        emitter
    });

    let insiders: Option<InsiderQueue> = match args.kafka_brokers.as_deref() {
        Some(brokers) if !brokers.is_empty() => {
            let sink: Arc<dyn InsiderSink> = Arc::new(KafkaInsiderSink::low_latency(
                brokers,
                args.insider_transactions_topic.clone(),
            )?);
            info!(topic = %args.insider_transactions_topic,
                  "publishing Finnish managers' transactions to insider.transactions");
            let (queue, jobs) = InsiderQueue::channel(INSIDER_QUEUE_CAPACITY);
            tokio::spawn(run_insider_producer(sink, jobs, producer_backoff()));
            Some(queue)
        }
        _ => None,
    };

    let token = args.slack_bot_token.as_deref().filter(|t| !t.is_empty());
    let channels = match token {
        Some(_) => SlackChannels::new(
            args.slack_channel.clone(),
            args.slack_announcements_channel.clone(),
        ),
        None => SlackChannels::default(),
    };
    match (&channels.reports, &channels.announcements) {
        (Some(r), _) => info!(channel = %r, "Slack report posting enabled"),
        (None, _) => {
            warn!("Slack report posting disabled: SLACK_BOT_TOKEN or SLACK_CHANNEL is not set")
        }
    }
    match &channels.announcements {
        Some(c) => info!(channel = %c, "Slack announcement posting enabled"),
        None => {
            info!("Slack announcement posting disabled: SLACK_ANNOUNCEMENTS_CHANNEL is not set")
        }
    }
    let slack_tx = match token {
        Some(token) => {
            let client = SlackClient::with_api_url(token, &args.slack_api_url)?;
            let (jobs_tx, jobs_rx) = mpsc::channel::<SlackJob>(QUEUE_CAPACITY);
            tokio::spawn(run_worker(
                pool.clone(),
                Box::new(client) as Box<dyn SlackApi>,
                jobs_rx,
            ));
            Some(jobs_tx)
        }
        _ => None,
    };
    let mut sessions = load_sessions(signal.as_ref(), &Sessions::default()).await;

    let watermark: SharedWatermark = Arc::new(std::sync::Mutex::new(
        match Watermark::load(&pool, Utc::now()).await {
            Ok(w) => w,
            Err(e) => {
                warn!(error = %e, "loading the watermark failed, starting 15 minutes back");
                Watermark::new(Utc::now() - live_catchup::DEFAULT_WATERMARK_AGE)
            }
        },
    ));

    let (tx, mut rx) = mpsc::channel(256);
    let (conn_tx, conn_rx) = mpsc::unbounded_channel();
    let (catchup_tx, mut catchup_rx) = mpsc::channel::<Fetched>(4);
    let feed_url = reqwest::Url::parse(&args.feed_url)?;
    let feed_origin = feed_url.origin().ascii_serialization();
    let catchup_client = Arc::new(tokio::sync::Mutex::new(MfnClient::with_options(
        feed_origin,
        PAGE_GAP,
        USER_AGENT,
        PAGE_TIMEOUT,
    )?));
    tokio::spawn({
        let watermark = watermark.clone();
        async move {
            run_coordinator(conn_rx, move || {
                let (client, url, wm, out) = (
                    catchup_client.clone(),
                    feed_url.clone(),
                    watermark.clone(),
                    catchup_tx.clone(),
                );
                async move { run_once(&client, &url, &wm, &out, page_backoff()).await }
            })
            .await
        }
    });
    let (inderes_tx, mut inderes_rx) = mpsc::channel::<InderesBatch>(BATCH_CAPACITY);
    {
        let api = HttpInderes::new(&args.inderes_loader_url, &args.inderes_base_url, USER_AGENT)?;
        let signal_pool = signal.as_ref().map(|s| s.0.clone());
        let load_sessions: live_inderes::SessionsLoader = Box::new(move || {
            let pool = signal_pool.clone();
            Box::pin(async move {
                let pool = pool?;
                match model::session::Sessions::load(&pool).await {
                    Ok(s) => Some(s),
                    Err(e) => {
                        warn!(error = %e, "loading exchange calendars for the Inderes poller failed");
                        None
                    }
                }
            })
        });
        let config = PollerConfig {
            intervals: PollIntervals {
                active: Duration::from_secs(args.inderes_poll_interval_seconds.max(1)),
                idle: Duration::from_secs(args.inderes_idle_poll_interval_seconds.max(1)),
            },
            lang: args.inderes_lang.clone(),
        };
        tokio::spawn(run_poller(
            Box::new(api),
            pool.clone(),
            load_sessions,
            config,
            inderes_tx,
        ));
    }
    if let Some(brokers) = args.kafka_brokers.clone().filter(|b| !b.is_empty()) {
        let (pool, topic) = (pool.clone(), args.tickers_topic.clone());
        tokio::spawn(async move {
            let mut every = tokio::time::interval(RELOAD_EVERY);
            loop {
                every.tick().await;
                chronicle_lib::registry::sync_or_warn(&pool, Some(&brokers), &topic).await;
            }
        });
    }
    let mut listener = Listener::new(args.ws_url.clone(), USER_AGENT);
    listener.events = Some(conn_tx);
    listener.ping_interval = args.mfn_ping_interval;
    listener.rotate_after = args.mfn_rotate_after;
    listener.rotate_overlap = args.mfn_rotate_overlap;
    tokio::spawn(async move { listener.run(tx).await });
    let slack_max_age = Duration::from_secs(args.slack_max_age_minutes * 60);

    let mut seen = SeenSet::new(SEEN_CAPACITY);
    let mut window = Counters::default();
    let mut reload = tokio::time::interval(RELOAD_EVERY);
    let mut stats = tokio::time::interval(STATS_EVERY);
    let mut flush = tokio::time::interval(FLUSH_EVERY);
    reload.tick().await;
    stats.tick().await;
    flush.tick().await;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    loop {
        tokio::select! {
            received = rx.recv() => {
                let Some(msg) = received else { return Ok(()) };
                let check = signal.as_ref().map(|s| s as &dyn IngestedCheck);
                let handling = Handling {
                    check,
                    channels: &channels,
                    emitter: emitter.as_ref(),
                    slack_max_age,
                    insiders: insiders.as_ref(),
                };
                let handled = handle_message_full(
                    &msg.text, msg.received_at, &companies, &mut seen, &handling,
                )
                .await;
                watermark.lock().expect("watermark lock is never poisoned")
                    .observe(handled.newest_published);
                let (counters, dispositions) = (handled.counters, handled.dispositions);
                window.seen += counters.seen;
                window.relevant += counters.relevant;
                // Independent of Slack, and off the socket loop: a slow broker
                // never delays the next message.
                if let Some(sink) = &events {
                    for p in publications(&dispositions) {
                        let sink = sink.clone();
                        tokio::spawn(async move {
                            publish_live(sink.as_ref(), &p.key, &p.event, p.span.span()).await
                        });
                    }
                }
                if let Some(jobs) = &slack_tx {
                    for job in jobs_for_fresh(dispositions, &sessions, &channels, slack_max_age) {
                        enqueue(jobs, job);
                    }
                }
            }
            Some(fetched) = catchup_rx.recv() => {
                let check = signal.as_ref().map(|s| s as &dyn IngestedCheck);
                let handling = Handling {
                    check,
                    channels: &channels,
                    emitter: emitter.as_ref(),
                    slack_max_age,
                    insiders: insiders.as_ref(),
                };
                let handled = handle_catchup_items(
                    fetched.items.clone(), Utc::now(), &companies, &mut seen, &handling,
                )
                .await;
                let after = {
                    let mut w = watermark.lock().expect("watermark lock is never poisoned");
                    w.observe(handled.newest_published);
                    w.value()
                };
                live_catchup::log_run(&fetched, handled.dispositions.len(), after);
                if let Some(sink) = &events {
                    for p in publications(&handled.dispositions) {
                        let sink = sink.clone();
                        tokio::spawn(async move {
                            publish_live(sink.as_ref(), &p.key, &p.event, p.span.span()).await
                        });
                    }
                }
                if let Some(jobs) = &slack_tx {
                    for job in jobs_for_fresh(handled.dispositions, &sessions, &channels, slack_max_age) {
                        enqueue(jobs, job);
                    }
                }
            }
            Some(batch) = inderes_rx.recv() => {
                let check = signal.as_ref().map(|s| s as &dyn IngestedCheck);
                let handling = Handling {
                    check,
                    channels: &channels,
                    emitter: emitter.as_ref(),
                    slack_max_age,
                    insiders: None,
                };
                let handled = handle_inderes_items(
                    batch.items, batch.received_at, &batch.company.registered(), &mut seen, &handling,
                )
                .await;
                if let Some(jobs) = &slack_tx {
                    for job in jobs_for_fresh(handled.dispositions, &sessions, &channels, slack_max_age) {
                        enqueue(jobs, job);
                    }
                }
            }
            _ = flush.tick() => {
                live_catchup::flush(&pool, &watermark, Utc::now()).await;
            }
            _ = reload.tick() => {
                match load_companies(&pool).await {
                    Ok(c) => {
                        if c.len() != companies.len() {
                            info!(old = companies.len(), new = c.len(), "registered companies changed");
                        }
                        companies = c;
                        gauge!("nordic_live_registered_companies").set(companies.len() as f64);
                    }
                    Err(e) => {
                        counter!("nordic_live_company_reload_failures_total").increment(1);
                        warn!(error = %e, "reloading companies failed, keeping the old list");
                    }
                }
                sessions = load_sessions(signal.as_ref(), &sessions).await;
            }
            _ = stats.tick() => {
                window.log();
                window = Counters::default();
            }
            _ = tokio::signal::ctrl_c() => {
                info!("interrupted, shutting down");
                live_catchup::flush(&pool, &watermark, Utc::now()).await;
                return Ok(());
            }
            _ = term.recv() => {
                info!("terminated, shutting down");
                live_catchup::flush(&pool, &watermark, Utc::now()).await;
                return Ok(());
            }
        }
    }
}
