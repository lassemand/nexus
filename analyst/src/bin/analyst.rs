//! The analyst service: applies its migrations, runs the scheduler that starts
//! the preparation of a kernel before each upcoming report, consumes report
//! notes, accepts or rejects the kernels preparation Jobs upload (`API_PORT`,
//! with `/healthz` and `/readyz`), and decides on each report release with the
//! prepared kernel. With
//! `PREP_IMAGE` set, each preparation is a Kubernetes Job and a watcher reports
//! how it ended; without it the launcher starts nothing. With `PREP_IMAGE` set
//! it also builds each registered company's static profile in a Job of the same
//! image (`analyst/README.md`, "Company profiles").

use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use analyst::api::ApiState;
use analyst::credential;
use analyst::launcher::{JOB_TTL, PREP_SECRET};
use analyst::metrics::{
    ACCEPT_BUCKETS, ENTRY_DELAY_BUCKETS, ENTRY_DELAY_SECONDS, KERNEL_ACCEPT_SECONDS,
    LATENESS_BUCKETS, LOAD_BUCKETS, LOAD_SECONDS, ORDER_LIMIT_RUN_BUCKETS, ORDER_LIMIT_RUN_SECONDS,
    PREP_CPU_SECONDS, PREP_MEMORY_BUCKETS, PREP_MEMORY_PEAK_BYTES, PREP_SECONDS_BUCKETS,
    PREP_WALL_SECONDS, PROFILE_RUN_SECONDS, PROFILE_SECONDS_BUCKETS, PUBLISH_BUCKETS,
    PUBLISH_TO_DECISION_SECONDS, QUOTE_AGE_BUCKETS, QUOTE_AGE_SECONDS, QUOTE_LATENESS_SECONDS,
    RELEASE_BUCKETS, RELEASE_TO_DECISION_SECONDS, RUN_BUCKETS, RUN_SECONDS, TEST_RUN_BUCKETS,
    TEST_RUN_SECONDS,
};
use analyst::notes::run_consumer;
use analyst::orders::consumer::run_order_consumer;
use analyst::orders::job::{KubeOrderJobLauncher, OrderJobLauncher, OrderJobSettings};
use analyst::orders::limits::{OrderLimits, OrderSettings, RunHooks};
use analyst::orders::live::{OrderProcessor, PgOrderStore};
use analyst::orders::runs::OrderRuns;
use analyst::orders::setup::OrderLimitScheduler;
use analyst::orders::triggers::run_report_consumer;
use analyst::orders::upload::UploadState;
use analyst::orders::watch::OrderLimitWatcher;
use analyst::pause::{ClaudePause, PauseSettings};
use analyst::profile::admin as profile_admin;
use analyst::profile::dynamic::DynamicPlanner;
use analyst::profile::events::{run_event_consumer, EventRefresh};
use analyst::profile::job::{
    KubeProfileLauncher, NoopProfileLauncher, ProfileJobSettings, ProfileKindSettings,
    ProfileLauncher,
};
use analyst::profile::phase::Schedule;
use analyst::profile::requests::{FilingSettings, FilingWorker, LinearApi, LinearClient};
use analyst::profile::scheduler::ProfileScheduler;
use analyst::profile::triggers::{run_registration_consumer, ProfileTriggers};
use analyst::profile::watch::ProfileWatcher;
use analyst::{
    preload, run_quote_stream, run_release_consumer, Config, HttpBarSource, HttpQuoteSource,
    HttpReportSource, JobSettings, KafkaDecisionSink, KafkaTradeSink, KernelRegistry,
    KernelRuntime, KubeLauncher, NoopLauncher, NoteHandler, PrepLauncher, PrepWatcher, Profiles,
    QuoteBook, ReleaseProcessor, RunnerSettings, RuntimeConfig, Scheduler, SchedulerConfig,
    SessionsCache, SignalSchedule, Store, StreamTimings, SystemClock, TestConfig, TestRuns,
    TradeRunner, WatchUpdater,
};
use anyhow::{Context, Result};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::sync::{watch, Notify};
use tracing::{error, info, warn};

const DEFAULT_METRICS_PORT: u16 = 9464;

async fn stopped(mut stop: watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

async fn wait_for_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut terminate =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(terminate) => terminate,
                Err(error) => {
                    error!(%error, "cannot listen for SIGTERM");
                    let _ = ctrl_c.await;
                    return;
                }
            };
        tokio::select! {
            _ = ctrl_c => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = ctrl_c.await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _tracing = telemetry::trace::init("analyst").context("cannot start tracing")?;
    let config = Config::from_env().context("invalid configuration")?;
    for warning in analyst::config::retired_settings(|name| std::env::var(name).ok()) {
        warn!("{warning}");
    }
    let profiles_enabled = config.profiles_enabled();
    if !profiles_enabled {
        info!("PREP_IMAGE is not set: company profile runs are off");
    }
    let port = std::env::var("METRICS_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_METRICS_PORT);
    telemetry::serve_with_buckets(
        "analyst",
        port,
        &[
            (RUN_SECONDS, RUN_BUCKETS),
            (LOAD_SECONDS, LOAD_BUCKETS),
            (RELEASE_TO_DECISION_SECONDS, RELEASE_BUCKETS),
            (PUBLISH_TO_DECISION_SECONDS, PUBLISH_BUCKETS),
            (
                analyst::metrics::ORDER_PUBLISH_TO_DECISION_SECONDS,
                PUBLISH_BUCKETS,
            ),
            (
                analyst::metrics::ORDER_RECEIPT_TO_ENTRY_SECONDS,
                analyst::metrics::ORDER_ENTRY_BUCKETS,
            ),
            (ENTRY_DELAY_SECONDS, ENTRY_DELAY_BUCKETS),
            (QUOTE_LATENESS_SECONDS, LATENESS_BUCKETS),
            (QUOTE_AGE_SECONDS, QUOTE_AGE_BUCKETS),
            (KERNEL_ACCEPT_SECONDS, ACCEPT_BUCKETS),
            (PREP_CPU_SECONDS, PREP_SECONDS_BUCKETS),
            (PREP_WALL_SECONDS, PREP_SECONDS_BUCKETS),
            (PREP_MEMORY_PEAK_BYTES, PREP_MEMORY_BUCKETS),
            (TEST_RUN_SECONDS, TEST_RUN_BUCKETS),
            (PROFILE_RUN_SECONDS, PROFILE_SECONDS_BUCKETS),
            (ORDER_LIMIT_RUN_SECONDS, ORDER_LIMIT_RUN_BUCKETS),
        ],
    )
    .await?;
    analyst::metrics::describe();
    analyst::metrics::describe_releases();
    analyst::metrics::describe_orders();
    analyst::metrics::describe_trades();
    analyst::metrics::quote_stream_connected(false);
    analyst::metrics::watched_instruments(0);

    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.database_url)
        .await
        .context("cannot connect to the analyst database")?;
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .context("cannot apply the analyst migrations")?;
    let signal_options = PgConnectOptions::from_str(&config.signal_database_url)?
        .options([("default_transaction_read_only", "on")]);
    let signal_pool = PgPoolOptions::new()
        .max_connections(3)
        .acquire_timeout(Duration::from_secs(5))
        .connect_lazy_with(signal_options);

    let runtime = Arc::new(KernelRuntime::new(RuntimeConfig {
        deadline: config.kernel_deadline,
        ..RuntimeConfig::default()
    })?);

    let clock = Arc::new(SystemClock);
    let wake = Arc::new(Notify::new());
    let order_pool = pool.clone();
    let order_runs = OrderRuns::new(pool.clone());
    let store = Store::new(pool);
    let retention_store = store.clone();
    let retention_clock = clock.clone();
    let calendar_pool = signal_pool.clone();
    let signal = SignalSchedule::new(signal_pool, config.analyst_tickers.clone());
    let targets_changed = Arc::new(Notify::new());
    let kube = match (&config.prep_image, &config.prep_upload_url) {
        (Some(image), Some(upload_url)) => {
            let client = kube::Client::try_default()
                .await
                .context("cannot reach the Kubernetes API")?;
            let settings = JobSettings {
                image: image.clone(),
                namespace: config.prep_namespace.clone(),
                timeout: config.prep_timeout,
                upload_url: upload_url.clone(),
                secret_name: PREP_SECRET.to_owned(),
                ttl: JOB_TTL,
                cpu_request: config.prep_cpu_request.clone(),
                memory_request: config.prep_memory_request.clone(),
                memory_limit: config.prep_memory_limit.clone(),
            };
            Some((client, settings))
        }
        _ => None,
    };
    let credential_source = kube.as_ref().map(|(client, _)| {
        credential::KubeMetaSource::new(client.clone(), client.default_namespace())
    });
    let profile_launcher: Arc<dyn ProfileLauncher> = match (&kube, &config.profile_upload_url) {
        (Some((client, settings)), Some(upload_url)) if profiles_enabled => {
            Arc::new(KubeProfileLauncher::new(
                client.clone(),
                settings.clone(),
                ProfileJobSettings {
                    upload_url: upload_url.clone(),
                    static_run: ProfileKindSettings {
                        timeout: config.profile_static_timeout,
                        model: config.profile_static_model.clone(),
                        budget_usd: config.profile_static_budget_usd.clone(),
                        max_turns: config.profile_static_max_turns,
                    },
                    dynamic_run: ProfileKindSettings {
                        timeout: config.profile_dynamic_timeout,
                        model: config.profile_dynamic_model.clone(),
                        budget_usd: config.profile_dynamic_budget_usd.clone(),
                        max_turns: config.profile_dynamic_max_turns,
                    },
                },
            ))
        }
        _ => Arc::new(NoopProfileLauncher),
    };
    let order_launcher: Option<Arc<dyn OrderJobLauncher>> =
        match (&kube, &config.order_limits_upload_url) {
            (Some((client, settings)), Some(upload_url)) => {
                Some(Arc::new(KubeOrderJobLauncher::new(
                    client.clone(),
                    settings.clone(),
                    OrderJobSettings {
                        upload_url: upload_url.clone(),
                        model: config.order_limits_model.clone(),
                        budget_usd: config.order_limits_budget_usd.clone(),
                        max_turns: config.order_limits_max_turns,
                        timeout: config.order_limits_timeout,
                    },
                )))
            }
            _ => {
                info!("PREP_IMAGE or the upload URL is not set: order-limit runs are off");
                None
            }
        };
    let profile_client = kube
        .as_ref()
        .map(|(client, settings)| (client.clone(), settings.namespace.clone()));
    let launcher: Arc<dyn PrepLauncher> = match &kube {
        Some((client, settings)) => Arc::new(
            KubeLauncher::new(client.clone(), signal.clone(), settings.clone()).with_profiles(
                Profiles::new(store.clone(), signal.pool().clone(), clock.clone()),
            ),
        ),
        None => Arc::new(NoopLauncher),
    };
    let sessions = SessionsCache::default();
    let reports = HttpReportSource::new(&config.mfn_base_url)
        .map_err(|error| anyhow::anyhow!("cannot create the MFN client: {error}"))?;
    let bars = HttpBarSource::new(&config.saxo_quotes_url)
        .map_err(|error| anyhow::anyhow!("cannot create the bars client: {error}"))?;
    let order_bars = HttpBarSource::new(&config.saxo_quotes_url)
        .map_err(|error| anyhow::anyhow!("cannot create the bars client: {error}"))?;
    let book = QuoteBook::new(clock.clone(), config.quote_stream_heartbeat_timeout);
    let order_store_pool = order_pool.clone();
    let order_limits = OrderLimits::new(
        order_pool,
        signal.clone(),
        sessions.clone(),
        Some(Arc::new(order_bars)),
        clock.clone(),
        OrderSettings {
            checks: config.order_checks.clone(),
            refresh: config.order_limits_refresh,
            close_buffer: config.close_buffer,
        },
    )
    .with_quote_book(book.clone());
    let order_wake = Arc::new(Notify::new());
    let order_limits = match &order_launcher {
        Some(launcher) => order_limits.with_runs(RunHooks {
            runs: order_runs.clone(),
            wake: order_wake.clone(),
            launcher: Arc::clone(launcher),
        }),
        None => order_limits,
    };
    let pause = Arc::new(ClaudePause::new(
        store.clone(),
        clock.clone(),
        PauseSettings::from_config(&config),
    ));
    let order_limits = order_limits.with_pause(Arc::clone(&pause));
    let test_runs = Arc::new(
        TestRuns::new(
            store.clone(),
            signal.clone(),
            launcher.clone(),
            Arc::clone(&runtime),
            Arc::new(reports),
            Arc::new(bars),
            sessions.clone(),
            clock.clone(),
            TestConfig::from_config(&config),
        )
        .with_pause(Arc::clone(&pause)),
    );
    let scheduler = Arc::new(
        Scheduler::new(
            store.clone(),
            signal.clone(),
            SchedulerConfig::from(&config),
            clock.clone(),
            launcher,
        )
        .with_pass_notify(targets_changed.clone())
        .with_test_runs(Arc::clone(&test_runs))
        .with_pause(Arc::clone(&pause)),
    );
    let prep_watcher = match kube {
        Some((client, settings)) => {
            let watcher = PrepWatcher::new(
                client,
                &settings.namespace,
                store.clone(),
                scheduler.clone(),
                clock.clone(),
            );
            if let Err(error) = watcher.reconcile().await {
                error!(%error, "cannot reconcile the running preparations at startup; the re-list will");
            }
            Some(watcher)
        }
        None => None,
    };
    let profile_wake = Arc::new(Notify::new());
    let profile_triggers = profiles_enabled.then(|| {
        ProfileTriggers::new(
            store.clone(),
            signal.clone(),
            clock.clone(),
            profile_wake.clone(),
            config.profile_static_max_age,
        )
        .with_dynamic_enabled(config.profile_dynamic_enabled)
        .with_replay_max_age(config.replay_max_age)
        .with_pause(Arc::clone(&pause))
        .with_launcher(Arc::clone(&profile_launcher))
        .with_order_limits(order_limits.clone())
    });
    let dynamic_profiles = profile_triggers.is_some() && config.profile_dynamic_enabled;
    let profile_planner = if dynamic_profiles {
        let schedule = Schedule::new(config.profile_dynamic_interval, config.profile_daily_window)
            .context("invalid dynamic profile schedule")?;
        Some(DynamicPlanner::new(
            store.clone(),
            signal.clone(),
            clock.clone(),
            profile_wake.clone(),
            schedule,
            config.profile_catchup_spread,
        ))
    } else {
        None
    };
    let profile_events = (dynamic_profiles && config.profile_event_refresh).then(|| {
        EventRefresh::new(
            store.clone(),
            signal.clone(),
            clock.clone(),
            profile_wake.clone(),
        )
        .with_replay_max_age(config.replay_max_age)
    });
    let profile_scheduler = profile_triggers.is_some().then(|| {
        ProfileScheduler::new(
            store.clone(),
            signal.clone(),
            profile_launcher,
            clock.clone(),
            config.profile_max_concurrent,
            config.profile_tick,
        )
        .with_pause(Arc::clone(&pause))
    });
    let profile_watcher = match (&profile_client, profile_triggers.is_some()) {
        (Some((client, namespace)), true) => {
            let watcher =
                ProfileWatcher::new(client.clone(), namespace, store.clone(), clock.clone())
                    .with_pause(Arc::clone(&pause));
            if let Err(error) = watcher.reconcile().await {
                error!(%error, "cannot reconcile the running profile runs at startup; the re-list will");
            }
            Some(watcher)
        }
        _ => None,
    };
    let order_scheduler = order_launcher.as_ref().map(|launcher| {
        OrderLimitScheduler::new(
            order_runs.clone(),
            order_limits.clone(),
            signal.clone(),
            Some(Profiles::new(
                store.clone(),
                signal.pool().clone(),
                clock.clone(),
            )),
            Arc::clone(launcher),
            clock.clone(),
            config.order_limits_max_concurrent,
            config.order_limits_tick,
        )
        .with_pause(Arc::clone(&pause))
    });
    let order_watcher = match (&profile_client, order_launcher.is_some()) {
        (Some((client, namespace)), true) => {
            let watcher = OrderLimitWatcher::new(
                client.clone(),
                namespace,
                order_runs.clone(),
                clock.clone(),
            )
            .with_pause(Arc::clone(&pause));
            if let Err(error) = watcher.reconcile().await {
                error!(%error, "cannot reconcile the running order-limit runs at startup; the re-list will");
            }
            Some(watcher)
        }
        _ => None,
    };
    let order_upload = match &order_launcher {
        Some(_) => analyst::orders::upload::router(UploadState {
            runs: order_runs.clone(),
            limits: order_limits.clone(),
            pause: Some(Arc::clone(&pause)),
            clock: clock.clone(),
        }),
        None => axum::Router::new(),
    };
    let filing_worker = match &config.linear_api_key {
        Some(key) => {
            let client = LinearClient::new(&config.linear_api_url, key)
                .map_err(|error| anyhow::anyhow!("cannot create the Linear client: {error}"))?;
            Some(FilingWorker::new(
                store.clone(),
                Arc::new(client) as Arc<dyn LinearApi>,
                clock.clone(),
                FilingSettings {
                    team: config.profile_request_team.clone(),
                    assignee: config.profile_request_assignee.clone(),
                    max_new_per_day: config.profile_request_max_new_per_day,
                },
            ))
        }
        None => {
            info!("LINEAR_API_KEY is not set: data requests from profile Jobs are stored and not filed");
            None
        }
    };
    let notes = NoteHandler::new(store.clone(), signal.clone(), clock.clone(), wake.clone());

    let (stop_tx, stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        wait_for_signal().await;
        let _ = stop_tx.send(true);
    });

    if let Some(source) = credential_source {
        metrics::describe_gauge!(
            credential::EXPIRY_GAUGE,
            "Unix seconds at which the Claude subscription token of the Jobs expires"
        );
        metrics::describe_gauge!(
            credential::KNOWN_GAUGE,
            "1 when the Claude token's expiry date was read on the last refresh, 0 when not"
        );
        tokio::spawn(credential::run(Box::new(source), stop_rx.clone()));
    }

    let registry = Arc::new(KernelRegistry::new());
    let ready = Arc::new(AtomicBool::new(false));
    let api_state = ApiState {
        store: store.clone(),
        scheduler: scheduler.clone(),
        runtime: Arc::clone(&runtime),
        registry: Arc::clone(&registry),
        clock: clock.clone(),
        ready: Arc::clone(&ready),
    };
    let api_listener = tokio::net::TcpListener::bind(("0.0.0.0", config.api_port))
        .await
        .with_context(|| format!("cannot listen on API_PORT {}", config.api_port))?;
    let api_shutdown = stopped(stop_rx.clone());
    let api = tokio::spawn(async move {
        if let Err(error) =
            analyst::api::serve_with(api_listener, api_state, order_upload, api_shutdown).await
        {
            error!(%error, "the API stopped");
        }
    });
    let admin_listener = tokio::net::TcpListener::bind(("127.0.0.1", config.admin_port))
        .await
        .with_context(|| format!("cannot listen on ADMIN_PORT {}", config.admin_port))?;
    let mut admin_router = analyst::testrun::admin::router(Arc::clone(&test_runs));
    if let Some(triggers) = &profile_triggers {
        admin_router = admin_router
            .merge(profile_admin::router(triggers.clone()))
            .merge(profile_admin::read_router(
                Profiles::new(store.clone(), signal.pool().clone(), clock.clone()),
                store.clone(),
            ));
    }
    let admin_router = admin_router.merge(analyst::orders::admin::router(order_limits.clone()));
    let admin_shutdown = stopped(stop_rx.clone());
    let admin = tokio::spawn(async move {
        if let Err(error) =
            analyst::testrun::admin::serve_router(admin_listener, admin_router, admin_shutdown)
                .await
        {
            error!(%error, "the admin API stopped");
        }
    });
    preload(&store, &runtime, &registry)
        .await
        .context("cannot load the accepted kernels")?;
    ready.store(true, Ordering::Release);
    let sink = KafkaDecisionSink::new(&config.kafka_brokers, &config.decisions_topic)
        .context("cannot create the decisions producer")?;
    sessions.reload(&calendar_pool).await;
    if let Err(error) = order_limits.sweep().await {
        error!(%error, "cannot read the order-trading companies at startup; the refresh loop retries");
    }
    match order_limits.reload().await {
        Ok(active) => info!(active, "active order limits loaded"),
        Err(error) => {
            error!(%error, "cannot load the active order limits; the refresh loop retries")
        }
    }
    let trade_sink = KafkaTradeSink::new(&config.kafka_brokers, &config.trades_topic)
        .context("cannot create the trades producer")?;
    let quotes = HttpQuoteSource::new(&config.saxo_quotes_url)
        .map_err(|error| anyhow::anyhow!("cannot create the quote client: {error}"))?;
    let runner = TradeRunner::new(
        Arc::new(store.clone()),
        sessions.clone(),
        Arc::new(quotes),
        Arc::new(trade_sink),
        clock.clone(),
        RunnerSettings::from_config(&config),
    )
    .with_quote_book(book.clone());
    let watch_updater = WatchUpdater {
        targets: Arc::new(store.clone()),
        sessions: sessions.clone(),
        book: book.clone(),
        clock: clock.clone(),
        lead: config.watch_lead,
    };
    let resumed = runner
        .resume()
        .await
        .context("cannot reschedule the open simulated trades")?;
    info!(resumed, "open simulated trades rescheduled");
    let orders = Arc::new(
        OrderProcessor::new(
            order_limits.book(),
            Arc::new(PgOrderStore::new(order_store_pool)),
            Arc::new(runner.clone()),
            clock.clone(),
            config.max_release_age,
            config.hold,
        )
        .with_replay_max_age(config.replay_max_age),
    );
    let recent = orders
        .load_recent()
        .await
        .context("cannot read the recent order decisions")?;
    info!(recent, "recent order decisions loaded");
    let releases = Arc::new(
        ReleaseProcessor::new(
            store,
            Arc::clone(&registry),
            clock,
            Arc::new(sink),
            Arc::new(runner),
            config.max_release_age,
        )
        .with_decisions_topic(config.decisions_topic.clone())
        .with_replay_max_age(config.replay_max_age),
    );
    info!(
        prep_image = config.prep_image.as_deref().unwrap_or("none"),
        prep_namespace = %config.prep_namespace,
        prep_timeout = ?config.prep_timeout,
        prep_lead = ?config.prep_lead,
        tick = ?config.scheduler_tick,
        allowlist = config.analyst_tickers.len(),
        topic = %config.notes_topic,
        releases_topic = %config.special_events_topic,
        decisions_topic = %config.decisions_topic,
        trades_topic = %config.trades_topic,
        quote_stream_url = %config.quote_stream_url,
        api_port = config.api_port,
        admin_port = config.admin_port,
        test_max_concurrent = config.test_max_concurrent,
        profiles_enabled,
        data_requests_filed = filing_worker.is_some(),
        profile_dynamic = dynamic_profiles,
        profile_dynamic_interval = ?config.profile_dynamic_interval,
        profile_daily_window = %config.profile_daily_window,
        profile_event_refresh = profile_events.is_some(),
        profile_max_concurrent = config.profile_max_concurrent,
        quote_max_age = ?config.quote_max_age,
        watch_lead = ?config.watch_lead,
        hold = ?config.hold,
        max_release_age = ?config.max_release_age,
        replay_max_age = ?config.replay_max_age,
        "analyst starting"
    );

    let consumer = async {
        if let Err(error) = run_consumer(
            &config.kafka_brokers,
            &config.notes_topic,
            &notes,
            stopped(stop_rx.clone()),
        )
        .await
        {
            error!(%error, "notes consumer stopped");
        }
    };
    let release_consumer = async {
        if let Err(error) = run_release_consumer(
            &config.kafka_brokers,
            &config.special_events_topic,
            releases,
            profile_triggers.clone(),
            stopped(stop_rx.clone()),
        )
        .await
        {
            error!(%error, "release consumer stopped");
        }
    };
    let order_consumer = async {
        if let Err(error) = run_order_consumer(
            &config.kafka_brokers,
            &config.special_events_topic,
            Arc::clone(&orders),
            stopped(stop_rx.clone()),
        )
        .await
        {
            error!(%error, "order consumer stopped");
        }
    };
    let calendars = sessions.run_reload(calendar_pool, stopped(stop_rx.clone()));
    let quote_stream = run_quote_stream(
        config.quote_stream_url.clone(),
        book.clone(),
        StreamTimings::new(config.quote_stream_heartbeat_timeout),
        stopped(stop_rx.clone()),
    );
    let watch_list = watch_updater.run(
        config.scheduler_tick,
        targets_changed,
        stopped(stop_rx.clone()),
    );
    let retention = analyst::retention::run(
        retention_store,
        retention_clock,
        config.kernel_code_retention,
        analyst::retention::SWEEP_EVERY,
        stopped(stop_rx.clone()),
    );
    let jobs = async {
        if let Some(watcher) = &prep_watcher {
            watcher.run(stopped(stop_rx.clone())).await;
        }
    };
    let profile_jobs = async {
        if let Some(watcher) = &profile_watcher {
            watcher.run(stopped(stop_rx.clone())).await;
        }
    };
    let profile_runs = async {
        if let Some(scheduler) = &profile_scheduler {
            scheduler
                .run(profile_wake.clone(), stopped(stop_rx.clone()))
                .await;
        }
    };
    let profile_consumer = async {
        if let Some(triggers) = &profile_triggers {
            if let Err(error) = run_registration_consumer(
                &config.kafka_brokers,
                &config.tickers_topic,
                triggers,
                stopped(stop_rx.clone()),
            )
            .await
            {
                error!(%error, "profile registration consumer stopped");
            }
        }
    };
    let data_requests = async {
        if let Some(worker) = &filing_worker {
            worker.run(stopped(stop_rx.clone())).await;
        }
    };
    let profile_plan = async {
        if let Some(planner) = &profile_planner {
            planner.run(stopped(stop_rx.clone())).await;
        }
    };
    let profile_event_consumer = async {
        if let Some(refresh) = &profile_events {
            if let Err(error) = run_event_consumer(
                &config.kafka_brokers,
                &config.special_events_topic,
                refresh,
                stopped(stop_rx.clone()),
            )
            .await
            {
                error!(%error, "profile event consumer stopped");
            }
        }
    };
    let profile_backfill = async {
        if let Some(triggers) = &profile_triggers {
            if let Err(error) = triggers.backfill().await {
                error!(%error, "cannot queue the static profile backfill");
            }
        }
    };
    let order_jobs = async {
        if let Some(watcher) = &order_watcher {
            watcher.run(stopped(stop_rx.clone())).await;
        }
    };
    let order_runs_loop = async {
        if let Some(scheduler) = &order_scheduler {
            scheduler
                .run(order_wake.clone(), stopped(stop_rx.clone()))
                .await;
        }
    };
    let order_report_consumer = async {
        if order_scheduler.is_some() {
            if let Err(error) = run_report_consumer(
                &config.kafka_brokers,
                &config.special_events_topic,
                order_limits.clone(),
                stopped(stop_rx.clone()),
            )
            .await
            {
                error!(%error, "order-limit report consumer stopped");
            }
        }
    };
    tokio::join!(
        scheduler.run(wake, stopped(stop_rx.clone())),
        order_jobs,
        order_runs_loop,
        order_report_consumer,
        test_runs.run(stopped(stop_rx.clone())),
        retention,
        jobs,
        profile_jobs,
        profile_runs,
        profile_consumer,
        data_requests,
        profile_plan,
        profile_event_consumer,
        profile_backfill,
        consumer,
        release_consumer,
        calendars,
        order_limits.run_refresh(stopped(stop_rx.clone())),
        order_consumer,
        quote_stream,
        watch_list
    );
    let _ = api.await;
    let _ = admin.await;
    info!("analyst stopped");
    Ok(())
}
