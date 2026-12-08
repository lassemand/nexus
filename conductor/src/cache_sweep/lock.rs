//! Cargo's own build locks, held by the sweep while it removes anything.
//!
//! Cargo 1.100 keeps three lock files in every profile dir (`target/debug`,
//! `target/release`, `target/<triple>/debug`, ...): `.cargo-lock`,
//! `.cargo-build-lock` and `.cargo-artifact-lock`. `cargo build` holds all three
//! exclusively (`flock`) for the whole build, `cargo check` and `clippy` the
//! first two; older cargo holds only `.cargo-lock`. Holding every one that
//! exists therefore excludes every build in that profile, and a build that
//! starts meanwhile waits ("Blocking waiting for file lock on build
//! directory"). `flock` locks live in the kernel, so a lock held in the
//! conductor pod excludes the sweep pod on the same node and vice versa.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Cargo's lock file names in a profile dir.
pub const LOCK_FILES: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

/// Exclusive locks on every lock file of a set of profile dirs; released on drop.
#[derive(Debug)]
pub struct LockSet {
    files: Vec<File>,
}

impl LockSet {
    /// The number of lock files held.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether no lock file is held (a target dir without profile dirs).
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Tries [`LockSet::try_once`] every `poll` until it succeeds or `wait` has
    /// passed. All or nothing: a partial set is released before the next try,
    /// so the sweep never keeps a build waiting while it waits for another.
    /// `Ok(None)` when the locks stayed busy.
    pub fn acquire(
        profiles: &[PathBuf],
        wait: Duration,
        poll: Duration,
    ) -> io::Result<Option<Self>> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(set) = Self::try_once(profiles)? {
                return Ok(Some(set));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            std::thread::sleep(poll.min(deadline - now));
        }
    }

    /// Locks every existing lock file of `profiles` without waiting; `Ok(None)`
    /// if any of them is held by someone else (nothing stays locked then).
    pub fn try_once(profiles: &[PathBuf]) -> io::Result<Option<Self>> {
        let mut files = Vec::new();
        for profile in profiles {
            for path in lock_files(profile) {
                let file = match OpenOptions::new().read(true).write(true).open(&path) {
                    Ok(file) => file,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
                    }
                };
                match file.try_lock() {
                    Ok(()) => files.push(file),
                    Err(TryLockError::WouldBlock) => {
                        tracing::debug!(lock = %path.display(), "lock busy");
                        return Ok(None);
                    }
                    Err(TryLockError::Error(e)) => {
                        return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
                    }
                }
            }
        }
        Ok(Some(Self { files }))
    }
}

/// The lock files that exist in `profile`.
pub fn lock_files(profile: &Path) -> Vec<PathBuf> {
    LOCK_FILES
        .iter()
        .map(|name| profile.join(name))
        .filter(|path| path.is_file())
        .collect()
}
