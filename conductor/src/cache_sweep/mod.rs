//! Nightly sweep of the shared cargo build caches on conductor's volume (NEX-324).
//!
//! Nothing else ever removes anything from `/data/target` (the shared
//! `CARGO_TARGET_DIR` of the author sessions) or `/data/review/target` (the
//! reviewer's), so they grow until the disk is full. A full wipe would make the
//! next build of every set start from scratch, so the sweep removes only what is
//! unlikely to be reused, in this order, and stops as soon as the target dir is
//! under its budget (it checks before every step, so a dir already under budget
//! is not touched at all):
//!
//! 1. [`Rule::OldToolchain`]: units whose fingerprint names a rustc that is not
//!    installed (see [`probe`]). Cargo can never reuse them.
//! 2. [`Rule::Unused`]: units not used for `unused_after` (see [`TimeRule`]).
//! 3. [`Rule::Budget`]: the least recently used units until the dir is under
//!    budget, every `incremental/` unit before any other.
//!
//! A unit is removed whole (a `build/<pkg>/<hash>/` dir, or every file of one
//! hash in the older `.fingerprint`/`deps`/`build` layout), so cargo never sees
//! half a unit and simply rebuilds it.
//!
//! Nothing is deleted without cargo's own build locks: before touching a target
//! dir the sweep holds every lock file of every profile dir in it
//! ([`lock::LockSet`]), waiting at most `lock_wait`. A dir it cannot lock is
//! skipped for the night and reported, never swept. A build that starts while
//! the sweep holds the locks waits for it ("Blocking waiting for file lock").
//!
//! Leftover `worktrees/*/target` dirs (from before the shared target dir) are
//! handled by [`worktrees`].

pub mod lock;
pub mod mounts;
pub mod probe;
pub mod scan;
pub mod worktrees;

use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use scan::{Unit, UnitKind};

/// One gibibyte, the unit of the budgets.
pub const GIB: u64 = 1 << 30;

/// Why something was removed; the `rule` label of
/// `conductor_cache_removed_bytes_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rule {
    /// Built by a rustc that is no longer installed.
    OldToolchain,
    /// Not used for the configured number of days.
    Unused,
    /// Least recently used, removed to get under the size budget.
    Budget,
    /// A whole `worktrees/<set>/target` not modified for days.
    StaleWorktree,
}

impl Rule {
    /// Every rule, in the order the label values are documented.
    pub const ALL: [Rule; 4] = [
        Rule::OldToolchain,
        Rule::Unused,
        Rule::Budget,
        Rule::StaleWorktree,
    ];

    /// The metric label value.
    pub fn label(self) -> &'static str {
        match self {
            Rule::OldToolchain => "old_toolchain",
            Rule::Unused => "unused",
            Rule::Budget => "budget",
            Rule::StaleWorktree => "stale_worktree",
        }
    }
}

/// How "last used" is measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeRule {
    /// The newest access or modification time of any file of the unit. Only
    /// meaningful when the volume is not mounted `noatime`.
    Atime,
    /// The newest modification time of the unit's fingerprint files, which
    /// cargo rewrites whenever it (re)builds the unit. Used on a `noatime`
    /// volume, where access times never change: it measures "last built", so a
    /// unit reused unchanged for longer than the limit counts as unused.
    Fingerprint,
}

impl TimeRule {
    /// The name used in logs and settings.
    pub fn label(self) -> &'static str {
        match self {
            TimeRule::Atime => "atime",
            TimeRule::Fingerprint => "fingerprint",
        }
    }
}

/// Settings for one target dir.
#[derive(Debug, Clone)]
pub struct TargetSettings {
    /// Units not used for this long are removed by [`Rule::Unused`].
    pub unused_after: Duration,
    /// The dir's size budget in bytes.
    pub budget_bytes: u64,
    /// How long to wait for cargo's locks before skipping the dir.
    pub lock_wait: Duration,
    /// How often to try the locks again while waiting.
    pub lock_poll: Duration,
    /// How "last used" is measured.
    pub time_rule: TimeRule,
    /// Report what would be removed without removing anything.
    pub dry_run: bool,
    /// The sweep's notion of now.
    pub now: SystemTime,
}

/// What a sweep of one target dir did.
#[derive(Debug, Default, Clone)]
pub struct TargetReport {
    /// Disk usage before the sweep, in bytes.
    pub before: u64,
    /// Disk usage after the sweep, in bytes (an estimate in a dry run).
    pub after: u64,
    /// Bytes freed by [`Rule::OldToolchain`].
    pub old_toolchain: u64,
    /// Bytes freed by [`Rule::Unused`].
    pub unused: u64,
    /// Bytes freed by [`Rule::Budget`].
    pub budget: u64,
    /// Units removed, over all rules.
    pub units_removed: usize,
    /// The dir was skipped because a build held its locks for the whole wait.
    pub skipped_locked: bool,
    /// Removals that failed; the sweep carries on and reports them.
    pub errors: Vec<String>,
}

impl TargetReport {
    /// Bytes freed by `rule` (zero for [`Rule::StaleWorktree`]).
    pub fn removed(&self, rule: Rule) -> u64 {
        match rule {
            Rule::OldToolchain => self.old_toolchain,
            Rule::Unused => self.unused,
            Rule::Budget => self.budget,
            Rule::StaleWorktree => 0,
        }
    }

    fn add(&mut self, rule: Rule, bytes: u64) {
        match rule {
            Rule::OldToolchain => self.old_toolchain += bytes,
            Rule::Unused => self.unused += bytes,
            Rule::Budget => self.budget += bytes,
            Rule::StaleWorktree => {}
        }
        self.units_removed += 1;
    }
}

/// Sweeps one target dir; see the module docs for the order of the rules.
///
/// `installed` is the set of fingerprint rustc hashes of the installed
/// toolchains ([`probe::installed_rustc_hashes`]); `None` (the probe failed)
/// skips [`Rule::OldToolchain`]. A missing `root` is an empty report.
pub fn sweep_target(
    root: &Path,
    installed: Option<&HashSet<u64>>,
    settings: &TargetSettings,
) -> io::Result<TargetReport> {
    let mut report = TargetReport::default();
    if !root.is_dir() {
        tracing::info!(path = %root.display(), "target dir does not exist; nothing to sweep");
        return Ok(report);
    }
    report.before = scan::disk_usage(root)?;
    report.after = report.before;
    if report.before <= settings.budget_bytes {
        tracing::info!(
            path = %root.display(),
            bytes = report.before,
            budget = settings.budget_bytes,
            "target dir is under budget; nothing removed"
        );
        return Ok(report);
    }

    let profiles = scan::profile_dirs(root)?;
    let Some(locks) = lock::LockSet::acquire(&profiles, settings.lock_wait, settings.lock_poll)?
    else {
        tracing::warn!(
            path = %root.display(),
            profiles = profiles.len(),
            wait_secs = settings.lock_wait.as_secs(),
            "a build held the target dir's locks for the whole wait; skipped for tonight"
        );
        report.skipped_locked = true;
        return Ok(report);
    };

    let mut units = scan::units(&profiles, settings.time_rule)?;
    let mut current = report.before;

    if let Some(installed) = installed {
        if old_toolchain_rule_is_safe(&units, installed, settings) {
            let (old, keep): (Vec<Unit>, Vec<Unit>) = units.into_iter().partition(|u| {
                u.rustc
                    .is_some_and(|hash| hash != 0 && !installed.contains(&hash))
            });
            units = keep;
            remove_all(old, Rule::OldToolchain, settings, &mut current, &mut report);
        } else {
            tracing::warn!(
                path = %root.display(),
                "recent units name no installed rustc; the toolchain probe looks wrong, old_toolchain rule skipped"
            );
        }
    } else {
        tracing::warn!(path = %root.display(), "no installed rustc known; old_toolchain rule skipped");
    }

    if current > settings.budget_bytes {
        let cutoff = settings
            .now
            .checked_sub(settings.unused_after)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let (old, keep): (Vec<Unit>, Vec<Unit>) =
            units.into_iter().partition(|u| u.last_used < cutoff);
        units = keep;
        remove_all(old, Rule::Unused, settings, &mut current, &mut report);
    }

    if current > settings.budget_bytes {
        units.sort_by_key(|u| (u.kind != UnitKind::Incremental, u.last_used));
        for unit in units {
            if current <= settings.budget_bytes {
                break;
            }
            remove_one(unit, Rule::Budget, settings, &mut current, &mut report);
        }
    }

    report.after = if settings.dry_run {
        current
    } else {
        scan::disk_usage(root)?
    };
    drop(locks);
    tracing::info!(
        path = %root.display(),
        before = report.before,
        after = report.after,
        old_toolchain = report.old_toolchain,
        unused = report.unused,
        budget = report.budget,
        units = report.units_removed,
        dry_run = settings.dry_run,
        "target dir swept"
    );
    Ok(report)
}

/// The probe is trusted unless units changed within the unused window carry a
/// rustc hash and none of them is installed: something built recently with a
/// compiler the probe does not know, so the probe, not the units, is wrong.
fn old_toolchain_rule_is_safe(
    units: &[Unit],
    installed: &HashSet<u64>,
    settings: &TargetSettings,
) -> bool {
    if installed.is_empty() {
        return false;
    }
    let cutoff = settings
        .now
        .checked_sub(settings.unused_after)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut recent = units
        .iter()
        .filter(|u| u.last_used >= cutoff)
        .filter_map(|u| u.rustc.filter(|h| *h != 0))
        .peekable();
    if recent.peek().is_none() {
        return true;
    }
    recent.any(|h| installed.contains(&h))
}

fn remove_all(
    units: Vec<Unit>,
    rule: Rule,
    settings: &TargetSettings,
    current: &mut u64,
    report: &mut TargetReport,
) {
    for unit in units {
        remove_one(unit, rule, settings, current, report);
    }
}

fn remove_one(
    unit: Unit,
    rule: Rule,
    settings: &TargetSettings,
    current: &mut u64,
    report: &mut TargetReport,
) {
    match remove_unit(&unit, settings.dry_run) {
        Ok(freed) => {
            tracing::debug!(rule = rule.label(), path = %unit.paths[0].display(), freed, "unit removed");
            *current = current.saturating_sub(freed);
            report.add(rule, freed);
        }
        Err(error) => {
            let message = format!("{}: {error}", unit.paths[0].display());
            tracing::error!(rule = rule.label(), error = %message, "failed to remove unit");
            report.errors.push(message);
        }
    }
}

/// Removes every path of `unit` and returns the bytes that frees: files still
/// linked elsewhere (an uplifted binary next to its unit) free nothing yet.
fn remove_unit(unit: &Unit, dry_run: bool) -> io::Result<u64> {
    let mut freed = 0;
    for path in &unit.paths {
        freed += scan::exclusive_bytes(path)?;
    }
    if dry_run {
        return Ok(freed);
    }
    for path in &unit.paths {
        remove_path(path)?;
    }
    if unit.kind == UnitKind::Build {
        if let Some(parent) = unit.paths[0].parent() {
            let _ = remove_empty_package_dir(parent);
        }
    }
    Ok(freed)
}

fn remove_empty_package_dir(dir: &Path) -> io::Result<()> {
    if dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n == "build" || n == "deps" || n == ".fingerprint" || n == "examples" || n == "incremental"
    }) {
        return Ok(());
    }
    if std::fs::read_dir(dir)?.next().is_none() {
        std::fs::remove_dir(dir)?;
    }
    Ok(())
}

pub(crate) fn remove_path(path: &Path) -> io::Result<()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let result = if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Records one target dir's report as `conductor_cache_bytes`,
/// `conductor_cache_removed_bytes_total` (every rule of a target dir, zero
/// included, so each series exists after every run) and
/// `conductor_cache_sweep_skipped_total`.
pub fn record_target(path: &str, report: &TargetReport) {
    let path = path.to_string();
    metrics::gauge!("conductor_cache_bytes", "path" => path.clone(), "phase" => "before")
        .set(report.before as f64);
    metrics::gauge!("conductor_cache_bytes", "path" => path.clone(), "phase" => "after")
        .set(report.after as f64);
    for rule in [Rule::OldToolchain, Rule::Unused, Rule::Budget] {
        metrics::counter!(
            "conductor_cache_removed_bytes_total",
            "path" => path.clone(),
            "rule" => rule.label()
        )
        .increment(report.removed(rule));
    }
    metrics::counter!("conductor_cache_sweep_skipped_total", "path" => path, "reason" => "locked")
        .increment(u64::from(report.skipped_locked));
}

/// Records the worktree pass like [`record_target`], with `rule="stale_worktree"`.
pub fn record_worktrees(path: &str, report: &worktrees::WorktreeReport) {
    let path = path.to_string();
    metrics::gauge!("conductor_cache_bytes", "path" => path.clone(), "phase" => "before")
        .set(report.before as f64);
    metrics::gauge!("conductor_cache_bytes", "path" => path.clone(), "phase" => "after")
        .set(report.after as f64);
    metrics::counter!(
        "conductor_cache_removed_bytes_total",
        "path" => path.clone(),
        "rule" => Rule::StaleWorktree.label()
    )
    .increment(report.removed);
    metrics::counter!("conductor_cache_sweep_skipped_total", "path" => path, "reason" => "locked")
        .increment(report.skipped_locked);
}
