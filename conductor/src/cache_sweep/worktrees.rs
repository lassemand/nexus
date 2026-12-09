//! Leftover `target/` dirs inside the sets' worktrees.
//!
//! With `CARGO_TARGET_DIR` set, nothing should build inside a worktree, so a
//! `worktrees/<set>/target` is a leftover from before the shared target dir.
//! One not modified for `stale_after` is removed whole (under its cargo locks,
//! taken without waiting); a more recent one is left alone and logged at
//! `warn`, because it means something builds there, which is a bug worth seeing.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{lock::LockSet, remove_path, scan};

/// What the worktree pass did.
#[derive(Debug, Default, Clone)]
pub struct WorktreeReport {
    /// Total disk usage of the worktree `target/` dirs before, in bytes.
    pub before: u64,
    /// The same after the pass.
    pub after: u64,
    /// Bytes freed.
    pub removed: u64,
    /// Stale dirs skipped because a build held one of their locks.
    pub skipped_locked: u64,
    /// Stale dirs removed.
    pub removed_dirs: Vec<PathBuf>,
    /// Dirs modified within `stale_after`, left alone.
    pub fresh: Vec<PathBuf>,
    /// Removals that failed.
    pub errors: Vec<String>,
}

/// Removes every `<root>/*/target` not modified for `stale_after`. A missing
/// `root` is an empty report.
pub fn sweep_worktrees(
    root: &Path,
    stale_after: Duration,
    now: SystemTime,
    dry_run: bool,
) -> io::Result<WorktreeReport> {
    let mut report = WorktreeReport::default();
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(e) => return Err(e),
    };
    let cutoff = now
        .checked_sub(stale_after)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let target = entry.path().join("target");
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.is_dir() => {}
            _ => continue,
        }
        let size = scan::disk_usage(&target)?;
        report.before += size;
        let newest = scan::newest_mtime(&target)?;
        if newest >= cutoff {
            let age_hours = now.duration_since(newest).unwrap_or_default().as_secs() / 3600;
            tracing::warn!(
                path = %target.display(),
                age_hours,
                bytes = size,
                "worktree target/ modified recently: something builds inside a worktree despite CARGO_TARGET_DIR; left alone"
            );
            report.fresh.push(target);
            report.after += size;
            continue;
        }
        let profiles = scan::profile_dirs(&target)?;
        let Some(locks) = LockSet::try_once(&profiles)? else {
            tracing::warn!(path = %target.display(), "stale worktree target/ is locked by a build; skipped");
            report.skipped_locked += 1;
            report.after += size;
            continue;
        };
        let result = if dry_run {
            Ok(())
        } else {
            remove_path(&target)
        };
        drop(locks);
        match result {
            Ok(()) => {
                tracing::info!(path = %target.display(), bytes = size, dry_run, "stale worktree target/ removed");
                report.removed += size;
                report.removed_dirs.push(target);
            }
            Err(error) => {
                let message = format!("{}: {error}", target.display());
                tracing::error!(error = %message, "failed to remove worktree target/");
                report.errors.push(message);
                report.after += scan::disk_usage(&target).unwrap_or(size);
            }
        }
    }
    Ok(report)
}
