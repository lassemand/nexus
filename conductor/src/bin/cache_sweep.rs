//! `conductor-cache-sweep`: the nightly sweep of conductor's cargo build caches
//! (NEX-324), run by the conductor chart's CronJob, one container per uid.
//! See [`conductor::cache_sweep`] and the chart README, "Disk".

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use conductor::cache_sweep::{self, mounts, probe, worktrees, TargetSettings, TimeRule, GIB};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Role {
    /// The author sessions' target dir (uid 1000), with the worktrees.
    Author,
    /// The reviewer's target dir (uid 1001).
    Review,
}

impl Role {
    fn job(self) -> &'static str {
        match self {
            Role::Author => "conductor-cache-sweep-author",
            Role::Review => "conductor-cache-sweep-review",
        }
    }

    fn default_budget_gib(self) -> u64 {
        match self {
            Role::Author => 60,
            Role::Review => 15,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TimeRuleArg {
    /// `fingerprint` on a `noatime` mount, else `atime`.
    Auto,
    Atime,
    Fingerprint,
}

/// Sweeps one cargo target dir (and optionally the worktrees' leftover target dirs).
#[derive(Debug, Parser)]
#[command(name = "conductor-cache-sweep")]
struct Args {
    /// Which sweep this is; names the Pushgateway job and the default budget.
    #[arg(long, env = "CACHE_SWEEP_ROLE", value_enum)]
    role: Role,
    /// The target dir to sweep.
    #[arg(long, env = "CACHE_SWEEP_TARGET")]
    target: PathBuf,
    /// The dir holding the sets' worktrees; their `target/` dirs are swept too.
    #[arg(long, env = "CACHE_SWEEP_WORKTREES")]
    worktrees: Option<PathBuf>,
    /// Size budget of the target dir in GiB (author 60, review 15).
    #[arg(long, env = "CACHE_SWEEP_BUDGET_GIB")]
    budget_gib: Option<u64>,
    /// Units not used for this many days are removed while over budget.
    #[arg(long, env = "CACHE_SWEEP_UNUSED_DAYS", default_value_t = 14)]
    unused_days: u64,
    /// How long to wait for cargo's build locks before skipping the dir.
    #[arg(long, env = "CACHE_SWEEP_LOCK_WAIT_MINUTES", default_value_t = 20)]
    lock_wait_minutes: u64,
    /// A worktree `target/` not modified for this many days is removed.
    #[arg(long, env = "CACHE_SWEEP_STALE_WORKTREE_DAYS", default_value_t = 3)]
    stale_worktree_days: u64,
    /// How "last used" is measured.
    #[arg(
        long,
        env = "CACHE_SWEEP_TIME_RULE",
        value_enum,
        default_value = "auto"
    )]
    time_rule: TimeRuleArg,
    /// Where the toolchains live; their rustc hashes are probed.
    #[arg(long, env = "RUSTUP_HOME", default_value = "/usr/local/rustup")]
    rustup_home: PathBuf,
    /// A writable scratch dir for the toolchain probe (default: the temp dir).
    #[arg(long, env = "CACHE_SWEEP_PROBE_DIR")]
    probe_dir: Option<PathBuf>,
    /// Report what would be removed, remove nothing and push no metrics.
    #[arg(long)]
    dry_run: bool,
}

const DAY: Duration = Duration::from_secs(24 * 3600);

fn main() -> std::process::ExitCode {
    let _guard = telemetry::trace::init("conductor-cache-sweep");
    let args = Args::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "cannot start the runtime");
            return std::process::ExitCode::FAILURE;
        }
    };
    let (dry_run, job) = (args.dry_run, args.role.job());
    let result = runtime.block_on(async move {
        let body = async move {
            tokio::task::spawn_blocking(move || run(&args))
                .await
                .context("sweep thread panicked")?
        };
        if dry_run {
            body.await
        } else {
            telemetry::run_batch(job, body).await
        }
    });
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = %format!("{error:#}"), "cache sweep failed");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> Result<()> {
    let now = SystemTime::now();
    let time_rule = match args.time_rule {
        TimeRuleArg::Auto => mounts::time_rule_for(&args.target),
        TimeRuleArg::Atime => TimeRule::Atime,
        TimeRuleArg::Fingerprint => TimeRule::Fingerprint,
    };
    let budget_gib = args.budget_gib.unwrap_or(args.role.default_budget_gib());
    tracing::info!(
        target = %args.target.display(),
        time_rule = time_rule.label(),
        budget_gib,
        unused_days = args.unused_days,
        dry_run = args.dry_run,
        "cache sweep starting"
    );

    let probe_dir = args.probe_dir.clone().unwrap_or_else(std::env::temp_dir);
    let installed = probe::installed_rustc_hashes(&args.rustup_home, &probe_dir);
    let settings = TargetSettings {
        unused_after: DAY * args.unused_days as u32,
        budget_bytes: budget_gib.saturating_mul(GIB),
        lock_wait: Duration::from_secs(args.lock_wait_minutes * 60),
        lock_poll: Duration::from_secs(5),
        time_rule,
        dry_run: args.dry_run,
        now,
    };
    let installed = (!installed.is_empty()).then_some(installed);
    let report = cache_sweep::sweep_target(&args.target, installed.as_ref(), &settings)
        .with_context(|| format!("sweeping {}", args.target.display()))?;
    cache_sweep::record_target(&args.target.display().to_string(), &report);
    let mut errors = report.errors.clone();

    if let Some(root) = &args.worktrees {
        let stale = DAY * args.stale_worktree_days as u32;
        let wt = worktrees::sweep_worktrees(root, stale, now, args.dry_run)
            .with_context(|| format!("sweeping {}", root.display()))?;
        tracing::info!(
            path = %root.display(),
            before = wt.before,
            after = wt.after,
            removed = wt.removed,
            removed_dirs = wt.removed_dirs.len(),
            fresh = wt.fresh.len(),
            skipped_locked = wt.skipped_locked,
            "worktree target dirs swept"
        );
        cache_sweep::record_worktrees(&root.display().to_string(), &wt);
        errors.extend(wt.errors);
    }

    if !errors.is_empty() {
        bail!("{} removal(s) failed: {}", errors.len(), errors.join("; "));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    metrics::gauge!("conductor_cache_sweep_last_success_timestamp").set(now);
    Ok(())
}
