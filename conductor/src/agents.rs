//! Keeps the agent definitions the sessions read in step with the ConfigMap.
//!
//! The chart mounts `infra/agents/*.md` at `/etc/conductor/agents`; Kubernetes
//! updates the mount in place when `main` changes. The files Claude reads are
//! copies, so [`refresh_agents`] runs before every session start and resume.

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use nix::fcntl::OFlag;
use nix::sys::stat::Mode;

use crate::dispatcher::ReviewLaunch;

/// Where the chart mounts the agent definitions.
pub const DEFAULT_AGENT_DIR: &str = "/etc/conductor/agents";

/// The reviewer definition's file name.
pub const REVIEWER_FILE: &str = "reviewer.md";

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static REFRESH_LOCK: Mutex<()> = Mutex::new(());

fn unique_tmp(name: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".{name}.{}.{n}.{nanos:x}.tmp", std::process::id())
}

fn errno(e: nix::errno::Errno) -> std::io::Error {
    std::io::Error::from_raw_os_error(e as i32)
}

fn owned(fd: RawFd) -> OwnedFd {
    // SAFETY: `fd` was just returned by a successful open and nothing else owns it.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

fn dir_flags() -> OFlag {
    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}

/// Opens `path` as a directory, following a symlink only if the last
/// component is one. For directories only the author can change.
pub fn open_dir(path: &Path) -> std::io::Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    nix::fcntl::open(path, flags, Mode::empty())
        .map(owned)
        .map_err(errno)
}

/// Opens an absolute `path` one component at a time from `/`, each with
/// `O_DIRECTORY|O_NOFOLLOW`, so no component can be a symlink, and returns a
/// descriptor on the directory itself. Later work relative to that descriptor
/// cannot be redirected by renaming or replacing the path.
pub fn open_dir_nofollow(path: &Path) -> std::io::Result<OwnedFd> {
    let mut fd = nix::fcntl::open("/", dir_flags(), Mode::empty())
        .map(owned)
        .map_err(errno)?;
    for part in path.components() {
        if let Component::Normal(name) = part {
            let next = nix::fcntl::openat(Some(fd.as_raw_fd()), name, dir_flags(), Mode::empty())
                .map(owned)
                .map_err(errno)?;
            fd = next;
        }
    }
    Ok(fd)
}

fn read_in(dir: &OwnedFd, name: &str) -> Option<Vec<u8>> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let fd = nix::fcntl::openat(Some(dir.as_raw_fd()), name, flags, Mode::empty()).ok()?;
    let mut file = fs::File::from(owned(fd));
    if !file.metadata().ok()?.file_type().is_file() {
        return None;
    }
    let mut out = Vec::new();
    file.read_to_end(&mut out).ok()?;
    Some(out)
}

/// Writes `contents` as `name` in the directory `dir` through a temporary file
/// in the same directory and a rename, so a reader sees the old file or the new
/// one, never half. Everything is relative to the open descriptor, so a path
/// swapped for a symlink after `dir` was opened changes nothing. The temporary
/// file has a unique name, is created with `O_EXCL` and `O_NOFOLLOW` and gets
/// its mode on the open handle. Does nothing, and returns `false`, when `name`
/// already holds `contents`.
pub fn write_atomic(
    dir: &OwnedFd,
    name: &str,
    contents: &[u8],
    mode: u32,
) -> std::io::Result<bool> {
    if read_in(dir, name).as_deref() == Some(contents) {
        return Ok(false);
    }
    let tmp = unique_tmp(name);
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let fd = nix::fcntl::openat(
        Some(dir.as_raw_fd()),
        tmp.as_str(),
        flags,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(errno)?;
    let mut f = fs::File::from(owned(fd));
    let result = (|| {
        f.write_all(contents)?;
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        nix::fcntl::renameat(
            Some(dir.as_raw_fd()),
            tmp.as_str(),
            Some(dir.as_raw_fd()),
            name,
        )
        .map_err(errno)
    })();
    if result.is_err() {
        let _ = nix::unistd::unlinkat(
            Some(dir.as_raw_fd()),
            tmp.as_str(),
            nix::unistd::UnlinkatFlags::NoRemoveDir,
        );
    }
    result.map(|()| true)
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
    let author = open_dir(author_dir)
        .map_err(|e| tracing::warn!(dir = %author_dir.display(), error = %e, "cannot open the agents directory"))
        .ok();
    let reviewer = reviewer_dir.and_then(|d| {
        open_dir_nofollow(d)
            .map_err(|e| tracing::warn!(dir = %d.display(), error = %e, "cannot open the reviewer agents directory"))
            .ok()
            .map(|fd| (d, fd))
    });
    let mut changed = 0;
    for (name, bytes) in &files {
        let mut targets: Vec<(PathBuf, &OwnedFd, u32)> = Vec::new();
        if let Some(fd) = &author {
            targets.push((author_dir.join(name), fd, 0o644));
        }
        if let (Some((dir, fd)), true) = (&reviewer, name == REVIEWER_FILE) {
            targets.push((dir.join(name), fd, 0o666));
        }
        for (dest, fd, mode) in targets {
            match write_atomic(fd, name, bytes, mode) {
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
        .map(|root| root.join("home/.claude/agents"))
        .filter(|d| d.is_dir());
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
    fn a_planted_symlink_is_never_written_through() {
        let t = tempfile::tempdir().unwrap();
        let target = t.path().join("victim");
        fs::write(&target, "secret").unwrap();
        let dir = t.path().join("d");
        fs::create_dir(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("x.md")).unwrap();
        let fd = open_dir(&dir).unwrap();
        write_atomic(&fd, "x.md", b"new", 0o666).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "secret");
        assert_eq!(fs::read_to_string(dir.join("x.md")).unwrap(), "new");
        for _ in 0..50 {
            assert_ne!(unique_tmp("x.md"), unique_tmp("x.md"));
        }
    }

    #[test]
    fn a_directory_swapped_for_a_symlink_after_opening_changes_nothing() {
        let t = tempfile::tempdir().unwrap();
        let agents = t.path().join("agents");
        let elsewhere = t.path().join("elsewhere");
        fs::create_dir(&agents).unwrap();
        fs::create_dir(&elsewhere).unwrap();
        let fd = open_dir_nofollow(&agents).unwrap();
        fs::rename(&agents, t.path().join("moved")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &agents).unwrap();
        write_atomic(&fd, "reviewer.md", b"new", 0o666).unwrap();
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert!(t.path().join("moved/reviewer.md").exists());
    }

    #[test]
    fn a_symlink_in_the_path_is_refused() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("real");
        fs::create_dir_all(real.join("agents")).unwrap();
        let link = t.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(open_dir_nofollow(&link.join("agents")).is_err());
        assert!(open_dir_nofollow(&real.join("agents")).is_ok());
        let sym_agents = t.path().join("sym_agents");
        std::os::unix::fs::symlink(real.join("agents"), &sym_agents).unwrap();
        assert!(open_dir_nofollow(&sym_agents).is_err());
    }

    #[test]
    fn a_fifo_at_the_destination_is_replaced_without_blocking() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("d");
        fs::create_dir(&dir).unwrap();
        nix::unistd::mkfifo(&dir.join("reviewer.md"), Mode::from_bits_truncate(0o666)).unwrap();
        let fd = open_dir(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = write_atomic(&fd, "reviewer.md", b"new", 0o666);
            let _ = tx.send(r.is_ok());
        });
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)), Ok(true));
        let meta = fs::symlink_metadata(dir.join("reviewer.md")).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(fs::read_to_string(dir.join("reviewer.md")).unwrap(), "new");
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
