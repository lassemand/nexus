//! Keeps the agent definitions the sessions read in step with the ConfigMap.
//!
//! The chart mounts `infra/agents/*.md` at `/etc/conductor/agents`; Kubernetes
//! updates the mount in place when `main` changes. The files Claude reads are
//! copies, so [`refresh_agents`] runs before every session start and resume.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::dispatcher::ReviewLaunch;

/// Where the chart mounts the agent definitions.
pub const DEFAULT_AGENT_DIR: &str = "/etc/conductor/agents";

/// The reviewer definition's file name.
pub const REVIEWER_FILE: &str = "reviewer.md";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static REFRESH_LOCK: Mutex<()> = Mutex::new(());

fn unique_tmp(dir: &Path, name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{name}.{}.{n}.{nanos:x}.tmp", std::process::id()))
}

/// Writes `contents` to `dest` through a temporary file in the same directory
/// and a rename, so a reader sees the old file or the new one, never half.
/// The temporary file has a unique name, is created with `O_EXCL` and
/// `O_NOFOLLOW` (an existing entry, a planted symlink included, makes the write
/// fail) and gets its mode on the open handle. Does nothing, and returns
/// `false`, when `dest` already holds `contents`.
pub fn write_atomic(dest: &Path, contents: &[u8], mode: u32) -> std::io::Result<bool> {
    if fs::read(dest).map(|c| c == contents).unwrap_or(false) {
        return Ok(false);
    }
    let dir = dest.parent().unwrap_or_else(|| Path::new("."));
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = unique_tmp(dir, &name);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp)?;
    let result = (|| {
        f.write_all(contents)?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        fs::rename(&tmp, dest)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map(|()| true)
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
}

fn sources(src: &Path) -> Vec<(String, Vec<u8>)> {
    let Ok(entries) = fs::read_dir(src) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || !name.ends_with(".md") {
            continue;
        }
        if let Ok(bytes) = fs::read(entry.path()) {
            if !bytes.is_empty() {
                out.push((name, bytes));
            }
        }
    }
    out
}

/// Copies every `*.md` of `src` into `author_dir` (mode 0644) and
/// `reviewer.md` also into `reviewer_dir` (mode 0666, as the entrypoint
/// makes it) when one is given. A missing or empty `src` only warns. Returns
/// the number of files that changed.
pub fn refresh_agents(src: &Path, author_dir: &Path, reviewer_dir: Option<&Path>) -> usize {
    let files = sources(src);
    if files.is_empty() {
        tracing::warn!(dir = %src.display(), "no agent definitions to refresh");
        return 0;
    }
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut changed = 0;
    for (name, bytes) in &files {
        let mut targets = vec![(author_dir.join(name), 0o644)];
        if let (Some(dir), true) = (reviewer_dir, name == REVIEWER_FILE) {
            targets.push((dir.join(name), 0o666));
        }
        for (dest, mode) in targets {
            match write_atomic(&dest, bytes, mode) {
                Ok(true) => {
                    changed += 1;
                    tracing::info!(file = %dest.display(), "agent definition refreshed");
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(file = %dest.display(), error = %e, "cannot refresh agent definition")
                }
            }
        }
    }
    changed
}

/// [`refresh_agents`] with the pod's locations: `CONDUCTOR_AGENT_DIR`,
/// `$HOME/.claude/agents`, and the reviewer home beside the identity directory.
pub fn refresh_agents_from_env(review: Option<&ReviewLaunch>) -> usize {
    let src = std::env::var("CONDUCTOR_AGENT_DIR")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_AGENT_DIR.into());
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return 0;
    };
    let reviewer_dir = review
        .and_then(|l| l.identity_dir.parent())
        .map(|root| root.join("home/.claude"))
        .filter(|d| is_real_dir(d) && is_real_dir(&d.join("agents")))
        .map(|d| d.join("agents"));
    refresh_agents(
        Path::new(&src),
        &home.join(".claude/agents"),
        reviewer_dir.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_source_is_in_place_and_modes_are_kept() {
        let t = tempfile::tempdir().unwrap();
        let (src, author, rev) = (t.path().join("s"), t.path().join("a"), t.path().join("r"));
        for d in [&src, &author, &rev] {
            fs::create_dir(d).unwrap();
        }
        fs::write(src.join("backend.md"), "one").unwrap();
        fs::write(src.join("reviewer.md"), "rone").unwrap();
        assert_eq!(refresh_agents(&src, &author, Some(&rev)), 3);
        assert_eq!(refresh_agents(&src, &author, Some(&rev)), 0);
        fs::write(src.join("reviewer.md"), "rtwo").unwrap();
        assert_eq!(refresh_agents(&src, &author, Some(&rev)), 2);
        assert_eq!(
            fs::read_to_string(author.join("reviewer.md")).unwrap(),
            "rtwo"
        );
        assert_eq!(fs::read_to_string(rev.join("reviewer.md")).unwrap(), "rtwo");
        assert!(!rev.join("backend.md").exists());
        let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(rev.join("reviewer.md")), 0o666);
        assert_eq!(mode(author.join("backend.md")), 0o644);
        assert_eq!(fs::read_dir(&rev).unwrap().count(), 1);
    }

    #[test]
    fn a_missing_or_empty_source_changes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let author = t.path().join("a");
        fs::create_dir(&author).unwrap();
        fs::write(author.join("backend.md"), "keep").unwrap();
        assert_eq!(refresh_agents(&t.path().join("none"), &author, None), 0);
        let src = t.path().join("s");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("backend.md"), "").unwrap();
        assert_eq!(refresh_agents(&src, &author, None), 0);
        assert_eq!(
            fs::read_to_string(author.join("backend.md")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn a_planted_symlink_at_the_temp_path_is_never_followed() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("victim");
        fs::write(&target, "secret").unwrap();
        let dir = t.path().join("d");
        fs::create_dir(&dir).unwrap();
        let tmp = unique_tmp(&dir, "x.md");
        std::os::unix::fs::symlink(&target, &tmp).unwrap();
        let f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&tmp);
        assert!(f.is_err());
        for _ in 0..50 {
            let a = unique_tmp(&dir, "x.md");
            assert_ne!(a, unique_tmp(&dir, "x.md"));
        }
        std::os::unix::fs::symlink(&target, dir.join("x.md")).unwrap();
        write_atomic(&dir.join("x.md"), b"new", 0o666).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "secret");
        assert_eq!(fs::read_to_string(dir.join("x.md")).unwrap(), "new");
    }

    #[test]
    fn a_symlinked_reviewer_directory_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("review");
        fs::create_dir_all(root.join("home/.claude")).unwrap();
        let elsewhere = t.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join("home/.claude/agents")).unwrap();
        assert!(!is_real_dir(&root.join("home/.claude/agents")));
        assert!(is_real_dir(&root.join("home/.claude")));
    }

    #[test]
    fn concurrent_refreshes_leave_whole_files_and_no_temp_files() {
        let t = tempfile::tempdir().unwrap();
        let (src, author) = (t.path().join("s"), t.path().join("a"));
        fs::create_dir(&src).unwrap();
        fs::create_dir(&author).unwrap();
        fs::write(src.join("backend.md"), "x".repeat(100_000)).unwrap();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (s, a) = (src.clone(), author.clone());
                std::thread::spawn(move || refresh_agents(&s, &a, None))
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(fs::read(author.join("backend.md")).unwrap().len(), 100_000);
        assert_eq!(fs::read_dir(&author).unwrap().count(), 1);
    }
}
