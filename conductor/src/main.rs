//! Entry point for the conductor webhook receiver and dispatcher.

use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use conductor::{
    architect::{
        cli::ArchitectCommand, session::SwitchSession, Architect, ArchitectArgs, ArchitectConfig,
    },
    consumer::{ConsumerArgs, WebhookConsumer},
    dispatcher::{DispatchArgs, DispatchConfig, Dispatcher},
    github::watched_users_from_env,
    github_api::{GithubRest, GithubToken},
    hooks,
    http::{serve_with_shutdown, AppState, DEFAULT_BIND},
    intake::Intake,
    linear_api::{IssueSetSource, LinearGraphql, LinearIdentity, LinearReviewApi, LinearWriter},
    registry::{Registry, SystemClock},
    resolve::BranchResolver,
    review::{
        cli::ReviewsCommand,
        github_repo_from_remote,
        main_ci::{github::MainCiGithub, MainCi, MainCiArgs, MainCiConfig},
        ReviewConfig, ReviewDeps, ReviewGithub, ReviewerLabels,
    },
    sessions::{self, SessionsArgs},
    tmux::{SessionRuntime, TmuxRuntime},
    wait_for_termination, EventAcceptor,
};

#[derive(Parser)]
#[command(
    name = "conductor",
    about = "Receives Linear and GitHub webhooks and dispatches them to Claude Code sessions",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Run the HTTP server and dispatcher until stopped.
    Serve {
        /// Address to bind.
        #[arg(long, env = "CONDUCTOR_BIND", default_value = DEFAULT_BIND)]
        bind: String,

        #[command(flatten)]
        dispatch: DispatchArgs,

        #[command(flatten)]
        architect: ArchitectArgs,

        #[command(flatten)]
        main_ci: MainCiArgs,

        #[command(flatten)]
        consumer: ConsumerArgs,
    },

    /// Inspect and control the sessions `serve` is running.
    ///
    /// Operates on the same registry as a running server, through Postgres, so
    /// it is safe to use while `serve` is working.
    Sessions(SessionsArgs),

    /// Inspect automatic reviews and reset an issue's send-backs.
    Reviews {
        #[command(subcommand)]
        command: ReviewsCommand,
    },

    /// Show the queue of architect jobs, which file Linear tickets.
    Architect {
        #[command(subcommand)]
        command: ArchitectCommand,
    },

    /// Forward a Claude Code hook payload (read from stdin) to `conductor serve`.
    ///
    /// Registered as a Claude hook command. Always exits 0 and prints nothing to
    /// stdout, even when conductor is unreachable: a non-zero exit or any stdout
    /// output can change Claude's behaviour.
    Hook,
}

/// The level `serve` logs at without `RUST_LOG`; `telemetry::trace::init`
/// applies the same default.
const DEFAULT_LOG_FILTER: &str = "info";

/// How long the webhook consumer may take to finish once every turn is over.
const CONSUMER_STOP: std::time::Duration = std::time::Duration::from_secs(10);

/// The operator commands' filter: `RUST_LOG`, else `warn`, so their own output
/// on stdout stays readable.
fn cli_log_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    if matches!(cli.command, Command::Hook) {
        // stderr only: stdout is read by Claude.
        tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .init();
        run_hook().await;
        return Ok(());
    }

    if let Command::Architect {
        command: ArchitectCommand::Guard,
    } = cli.command
    {
        std::process::exit(conductor::architect::guard::run());
    }

    let _tracing = match &cli.command {
        Command::Serve { .. } => {
            let guard = telemetry::trace::init("conductor")?;
            tracing::info!(
                filter = %std::env::var("RUST_LOG")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_LOG_FILTER.into()),
                "logging configured"
            );
            Some(guard)
        }
        _ => {
            tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_env_filter(cli_log_filter())
                .init();
            None
        }
    };

    match cli.command {
        Command::Hook => unreachable!("handled above"),
        Command::Sessions(args) => {
            let registry = Registry::from_env(Arc::new(SystemClock)).await?;
            // No `migrate` here: the CLI inspects a database the server owns,
            // and a read-only operator command should not alter its schema.
            let env = args.env.resolve();

            // The unlocked handle: a held `StdoutLock` is not `Send`, and the
            // attach path awaits across writes. Each write locks internally.
            let mut out = std::io::stdout();
            let runtime = TmuxRuntime::from_env();
            let code = sessions::run(
                args.command,
                &env,
                &registry,
                &runtime,
                &sessions::StdTerminal,
                &mut out,
            )
            .await?;
            out.flush()?;
            std::process::exit(code);
        }

        Command::Reviews { command } => {
            let registry = Registry::from_env(Arc::new(SystemClock)).await?;
            let mut out = std::io::stdout();
            let code = conductor::review::cli::run(command, registry.pool(), &mut out).await?;
            out.flush()?;
            std::process::exit(code);
        }

        Command::Architect {
            command: ArchitectCommand::Guard,
        } => unreachable!("handled above"),
        Command::Architect {
            command: ArchitectCommand::List { json, limit },
        } => {
            let registry = Registry::from_env(Arc::new(SystemClock)).await?;
            let mut out = std::io::stdout();
            conductor::architect::cli::list(json, limit, registry.pool(), &mut out).await?;
            out.flush()?;
            Ok(())
        }

        Command::Serve {
            bind,
            dispatch,
            architect,
            main_ci,
            consumer,
        } => {
            // Own port: 8788 receives external webhooks, so /metrics must not live there.
            // Metrics must not take conductor down: a port that cannot bind is only logged.
            if let Err(e) = telemetry::serve("conductor", 9464).await {
                tracing::error!(error = %e, "metrics endpoint unavailable, continuing without it");
            }

            match std::env::var_os("HOME") {
                Some(home) => {
                    tokio::spawn(conductor::credential::run(std::path::PathBuf::from(home)));
                }
                None => {
                    tracing::warn!("HOME is not set; the Claude credential expiry is not exported")
                }
            }

            let github_webhook_secret = std::env::var("GITHUB_WEBHOOK_SECRET").ok();
            if github_webhook_secret.is_none() {
                tracing::warn!(
                    "GITHUB_WEBHOOK_SECRET not set — skipping signature verification; \
                     unsigned payloads will be accepted"
                );
            }

            let registry = Registry::from_env(Arc::new(SystemClock)).await?;
            registry.migrate().await?;

            // Read before `into_config` consumes the args; these configure the
            // resolver rather than the dispatcher.
            let github_api_url = dispatch.github_api_url.clone();
            let github_token = dispatch.github_token.clone();
            let issue_source: Option<Arc<dyn IssueSetSource>> =
                match std::env::var("LINEAR_API_KEY")
                    .ok()
                    .filter(|k| !k.is_empty())
                {
                    Some(key) => Some(Arc::new(LinearGraphql::new(
                        key,
                        std::env::var("CONDUCTOR_LINEAR_API_URL").ok(),
                    )?)),
                    None => None,
                };
            let mut config = dispatch.into_config();
            let registry = registry.with_resume(config.resume);
            tracing::info!(
                delay_secs = config.resume.delay.as_secs(),
                max = config.resume.max,
                "lost turns are resumed"
            );
            let recovery_linear = recovery_linear()?;
            let github: Option<Arc<GithubRest>> = GithubToken::from_env(github_token)
                .map(|token| GithubRest::new(&github_api_url, token))
                .transpose()?
                .map(Arc::new);
            if github.is_none() {
                tracing::warn!(
                    "GITHUB_TOKEN not set and no GitHub App credential helper — pull request \
                     branches cannot be looked up, so issue comments will route to a \
                     per-pull-request group"
                );
            }
            if config.review.repo.is_none() {
                config.review.repo = origin_repo(&config.repo_root).await;
            }
            if config.review.enabled && config.review_launch.is_none() {
                tracing::error!(
                    "CONDUCTOR_REVIEW_IDENTITY_DIR is not set, so there is no reviewer identity; \
                     reviews stay off"
                );
                config.review.enabled = false;
            }
            config.review.launch = config.review_launch.clone();
            if let Some(launch) = &config.review_launch {
                match launch.readiness() {
                    Ok(()) => {
                        if config.review.bot_login.is_none() {
                            config.review.bot_login = launch.bot_login();
                        }
                        tracing::info!(
                            bot_login = ?config.review.bot_login,
                            dir = %launch.identity_dir.display(),
                            "review sessions run as the reviewer app"
                        );
                    }
                    Err(reason) => tracing::error!(
                        %reason,
                        "the reviewer identity is not ready; a review will say so in Linear and start no session"
                    ),
                }
            }
            if config.review.enabled && config.review.author_bot_login.is_none() {
                tracing::warn!(
                    "the author app's login is unknown (the entrypoint could not read it); only \
                     GITHUB_WEBHOOK_USERS are reviewed. Set CONDUCTOR_AUTHOR_BOT_LOGIN to its \
                     `<slug>[bot]` login to review its pull requests"
                );
            }
            tracing::info!(allowed_authors = ?config.review.allowed_authors, "pull requests by these authors are reviewed");
            let reviewer_labels = reviewer_labels(&github_api_url, config.review_launch.as_ref());
            let threads = reviewer_threads(&github_api_url, config.review_launch.as_ref());
            if let Some(launch) = &config.review_launch {
                if let Some(app) = &launch.app {
                    let worst = config.review.timeout
                        + config.start_timeout
                        + conductor::review::STUCK_GRACE;
                    if let Err(why) = conductor::review::app::token_outlives(worst) {
                        return Err(why.into());
                    }
                    tokio::spawn(conductor::review::app::renew_forever(
                        app.clone(),
                        launch.identity_dir.clone(),
                    ));
                }
            }
            let shutting_down = Arc::new(AtomicBool::new(false));
            let architect = build_architect(
                architect,
                &config,
                github.clone(),
                registry.pool().clone(),
                Arc::clone(&shutting_down),
            )?;
            let reviews = review_deps(
                &config.review,
                github.clone(),
                reviewer_labels,
                threads,
                recovery_linear.clone(),
                architect.clone(),
                main_ci.into_config(),
            )?;
            match &config.model {
                Some(model) => tracing::info!("claude model: {model}"),
                None => {
                    tracing::warn!(
                        "CONDUCTOR_CLAUDE_MODEL not set; sessions use Claude Code's default model"
                    );
                    tracing::info!("claude model: default");
                }
            }
            tracing::info!(
                max_sessions = config.max_sessions,
                repo_root = %config.repo_root.display(),
                worktree_root = %config.worktree_root.display(),
                agent = %config.agent,
                skip_permissions = config.skip_permissions,
                "dispatcher configured"
            );

            // Cloned before the move below: the resolver reads branch ownership
            // from the same registry the dispatcher writes to.
            let resolver_registry = registry.clone();
            let runtime: Arc<dyn SessionRuntime> = Arc::new(TmuxRuntime::from_env());
            let review_bot_login = config.review.bot_login.clone();
            let review_label = config.review.label.clone();
            let pr_states = github
                .clone()
                .map(|g| g as Arc<dyn conductor::pr_sets::PullRequestState>);
            let (dispatcher, sink, rx) = Dispatcher::new_with_reviews(
                registry,
                config,
                Arc::new(BranchResolver::new(
                    resolver_registry,
                    github.map(|g| g as Arc<dyn ReviewGithub>),
                )),
                Arc::clone(&shutting_down),
                issue_source,
                Arc::clone(&runtime),
                reviews,
            );

            if let Some(linear) = recovery_linear {
                dispatcher.set_recovery_linear(linear);
            }
            if let Some(states) = pr_states {
                dispatcher.set_pr_states(states);
            }

            // Hooks drive the tmux-model states; the listener is loopback only,
            // so it is never reachable through the public webhook address.
            dispatcher
                .reconcile_tmux(conductor::recovery::LostCause::PodRestart)
                .await;
            let hook_addr = format!("127.0.0.1:{}", hooks::hook_port());
            let hook_state = dispatcher.hook_state();
            tokio::spawn(async move {
                if let Err(e) = hooks::serve(&hook_addr, hook_state).await {
                    tracing::error!(error = %e, addr = %hook_addr, "hook listener stopped");
                }
            });

            tokio::spawn(Arc::clone(&dispatcher).run_ingest(rx));
            tokio::spawn(Arc::clone(&dispatcher).run_scheduler());
            if let Some(architect) = architect {
                tokio::spawn(architect.run());
            }

            let intake = Intake {
                github_webhook_secret,
                watched_github_users: watched_users_from_env(),
                review_bot_login,
                review_label,
            };
            let state = AppState {
                sink: Arc::new(sink),
                intake: intake.clone(),
                shutting_down: Arc::clone(&shutting_down),
            };

            let consuming = if consumer.kafka_brokers.trim().is_empty() {
                tracing::info!("KAFKA_BROKERS not set; webhooks are only accepted over HTTP");
                None
            } else {
                let consumer = WebhookConsumer::new(
                    &consumer.kafka_brokers,
                    consumer.webhook_topic,
                    intake,
                    Arc::clone(&dispatcher) as Arc<dyn EventAcceptor>,
                    Arc::clone(&shutting_down),
                )?;
                Some(tokio::spawn(consumer.run()))
            };

            let stopping = Arc::clone(&dispatcher);
            serve_with_shutdown(&bind, state, async move {
                wait_for_termination().await;
                // Refuses further webhooks and drains running work before the
                // container is torn down.
                stopping.shutdown().await;
            })
            .await?;

            if let Some(consuming) = consuming {
                if tokio::time::timeout(CONSUMER_STOP, consuming)
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        "review events are still running; their webhooks are left to the next process"
                    );
                }
            }
            Ok(())
        }
    }
}

/// Builds the review orchestration's clients, or `None` when reviews are off
/// or cannot work (no `LINEAR_API_KEY` to read issues, no GitHub credentials).
///
/// Linear writes go through the reviewer's OAuth app when
/// `REVIEW_LINEAR_CLIENT_ID` and `REVIEW_LINEAR_CLIENT_SECRET` are set, and
/// through `LINEAR_API_KEY` otherwise, with one warning.
fn review_deps(
    config: &ReviewConfig,
    github: Option<Arc<GithubRest>>,
    reviewer_labels: Option<ReviewerLabels>,
    threads: Option<Arc<dyn conductor::review::threads::ThreadsApi>>,
    notices: Option<Arc<dyn conductor::review::ReviewLinear>>,
    architect: Option<Arc<Architect>>,
    main_ci: Option<MainCiConfig>,
) -> Result<Option<ReviewDeps>, Box<dyn std::error::Error>> {
    if !config.enabled {
        tracing::info!("CONDUCTOR_REVIEW_ENABLED is false; automatic and manual reviews are off");
        return Ok(None);
    }
    let Some(api_key) = std::env::var("LINEAR_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
    else {
        tracing::warn!("LINEAR_API_KEY not set; reviews are off");
        return Ok(None);
    };
    let Some(github) = github else {
        tracing::warn!("no GitHub credentials for conductor itself; reviews are off");
        return Ok(None);
    };
    let api_url = std::env::var("CONDUCTOR_LINEAR_API_URL").ok();
    let identity = LinearIdentity::for_reviews(
        std::env::var("REVIEW_LINEAR_CLIENT_ID").ok(),
        std::env::var("REVIEW_LINEAR_CLIENT_SECRET").ok(),
        &api_key,
        std::env::var("CONDUCTOR_LINEAR_OAUTH_URL").ok(),
    )?;
    tracing::info!(
        identity = identity.kind(),
        state = %config.state,
        max_iterations = config.max_iterations,
        max_sessions = config.max_sessions,
        timeout_secs = config.timeout.as_secs(),
        model = ?config.model,
        "reviews configured"
    );
    let main_ci = match (main_ci, &notices) {
        (Some(settings), Some(issues)) => {
            tracing::info!(
                assignee = %settings.assignee,
                team = %settings.team,
                state = %settings.issue_state,
                "CI on main is watched"
            );
            Some(MainCi {
                config: settings,
                github: Arc::clone(&github) as Arc<dyn MainCiGithub>,
                linear: Arc::new(LinearGraphql::new(api_key.clone(), api_url.clone())?),
                issues: Arc::clone(issues),
            })
        }
        _ => {
            tracing::info!("CONDUCTOR_MAIN_CI_ASSIGNEE not set; CI on main is not watched");
            None
        }
    };
    let linear = LinearReviewApi::new(
        LinearGraphql::new(api_key, api_url.clone())?,
        LinearWriter::new(identity, api_url)?,
    );
    Ok(Some(ReviewDeps {
        config: config.clone(),
        linear: Arc::new(linear),
        github,
        reviewer_labels,
        threads,
        notices,
        architect,
        main_ci,
    }))
}

/// Builds the architect jobs, or `None` when they cannot work here.
/// They hang on the pull request checks reviews read, so they need reviews on.
fn build_architect(
    args: ArchitectArgs,
    config: &DispatchConfig,
    github: Option<Arc<GithubRest>>,
    pool: sqlx::PgPool,
    shutting_down: Arc<AtomicBool>,
) -> Result<Option<Arc<Architect>>, Box<dyn std::error::Error>> {
    let api_key = std::env::var("LINEAR_API_KEY")
        .ok()
        .filter(|k| !k.is_empty());
    let (true, Some(api_key), Some(github), Some(repo)) = (
        config.review.enabled,
        api_key,
        github,
        config.review.repo.clone(),
    ) else {
        tracing::error!(
            "architect tickets need reviews on, LINEAR_API_KEY, GitHub credentials and a GitHub \
             `origin`; they are off"
        );
        return Ok(None);
    };
    let linear = LinearGraphql::new(api_key, std::env::var("CONDUCTOR_LINEAR_API_URL").ok())?;
    let session = SwitchSession {
        switch: args.architect_switch,
        uid: args.architect_uid,
        review_root: config
            .review_launch
            .as_ref()
            .and_then(|l| l.identity_dir.parent())
            .map_or_else(|| "/data/review".into(), std::path::Path::to_path_buf),
        model: args.architect_model,
        max_turns: conductor::architect::MAX_TURNS,
        timeout: args.architect_timeout,
    };
    tracing::info!(
        model = %session.model,
        max_sessions = args.max_architect_sessions,
        timeout_secs = session.timeout.as_secs(),
        "architect tickets configured"
    );
    Ok(Some(Arc::new(Architect::new(
        ArchitectConfig {
            repo,
            repo_root: config.repo_root.clone(),
            jobs_dir: args.architect_jobs,
            max_sessions: usize::from(args.max_architect_sessions),
            search_wait: std::time::Duration::from_secs(3),
            release_workflows: args.release_workflows,
            release_poll_interval: args.release_poll_interval,
        },
        pool,
        github,
        Arc::new(linear),
        Arc::new(session),
        shutting_down,
    ))))
}

/// The Linear client lost-turn recovery reads issues and posts its comments
/// with, as `LINEAR_API_KEY` (never the reviewer app); `None` without the key.
fn recovery_linear(
) -> Result<Option<Arc<dyn conductor::review::ReviewLinear>>, Box<dyn std::error::Error>> {
    let Some(api_key) = std::env::var("LINEAR_API_KEY")
        .ok()
        .filter(|k| !k.is_empty())
    else {
        return Ok(None);
    };
    let api_url = std::env::var("CONDUCTOR_LINEAR_API_URL").ok();
    let linear = LinearReviewApi::new(
        LinearGraphql::new(api_key.clone(), api_url.clone())?,
        LinearWriter::new(LinearIdentity::ApiKey(api_key), api_url)?,
    );
    Ok(Some(Arc::new(linear)))
}

/// The client that labels as the reviewer app, from the identity the
/// entrypoint prepared; `None` when there is none, which leaves labels on the
/// author app.
fn reviewer_labels(
    api_url: &str,
    launch: Option<&conductor::dispatcher::ReviewLaunch>,
) -> Option<ReviewerLabels> {
    let launch = launch?;
    let app = launch.app.as_ref()?;
    let token = GithubToken::for_reviewer_app(app, &conductor::review::app::label_permissions());
    match GithubRest::new(api_url, token) {
        Ok(client) => Some(ReviewerLabels {
            github: Arc::new(client),
            launch: launch.clone(),
        }),
        Err(e) => {
            tracing::warn!(error = %e, "cannot build the reviewer's GitHub client; labels use the author app");
            None
        }
    }
}

/// The client that resolves review threads with a write token minted per
/// verdict; `None` without the reviewer app, which resolves nothing.
fn reviewer_threads(
    api_url: &str,
    launch: Option<&conductor::dispatcher::ReviewLaunch>,
) -> Option<Arc<dyn conductor::review::threads::ThreadsApi>> {
    let app = launch?.app.clone()?;
    match conductor::review::threads::GraphqlThreads::new(api_url, app) {
        Ok(client) => Some(Arc::new(client)),
        Err(e) => {
            tracing::warn!(error = %e, "cannot build the thread resolver; threads stay open");
            None
        }
    }
}

/// `owner/name` of the repository's `origin` remote, if it is on GitHub.
async fn origin_repo(repo_root: &std::path::Path) -> Option<String> {
    let out = tokio::process::Command::new("git")
        .current_dir(repo_root)
        .args(["remote", "get-url", "origin"])
        .output()
        .await
        .ok()?;
    let repo = out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
        .and_then(|url| github_repo_from_remote(&url));
    if repo.is_none() {
        tracing::warn!("cannot tell the GitHub repository from `origin`; reviews cover every repository an issue lists");
    }
    repo
}

/// Reads the hook JSON from stdin and POSTs it to the local listener.
///
/// Never fails: every error goes to stderr and the process still exits 0.
async fn run_hook() {
    use tokio::io::AsyncReadExt;

    let mut body = Vec::new();
    if let Err(e) = tokio::io::stdin().read_to_end(&mut body).await {
        tracing::warn!(error = %e, "cannot read hook payload from stdin");
        return;
    }
    let url = format!("http://127.0.0.1:{}/hook", hooks::hook_port());
    if let Err(e) = hooks::forward(&url, body).await {
        tracing::warn!(error = %e, %url, "cannot deliver hook to conductor");
    }
}
