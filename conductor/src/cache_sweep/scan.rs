//! Finding profile dirs and the units in them, and measuring disk usage.
//!
//! Cargo 1.100 lays a profile dir out per unit: `build/<package>/<hash>/` holds
//! the unit's `fingerprint/`, its outputs (`out/`) and a build script run's
//! `run/`. Older cargo used `.fingerprint/<name>-<hash>/`, `deps/<name>-<hash>.*`
//! and `build/<name>-<hash>/`; such leftovers are grouped by hash so one unit
//! is still removed whole. `incremental/<crate>-<id>/` dirs are units of their
//! own, as are the uplifted files directly in the profile dir (`target/debug/<bin>`,
//! hard links to a unit's output that cargo writes again on the next build).

use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::lock::LOCK_FILES;
use super::TimeRule;

/// How deep below a target root profile dirs are looked for
/// (`<root>/<nested target>/<triple>/<profile>`).
const MAX_PROFILE_DEPTH: usize = 4;

/// What kind of thing a [`Unit`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitKind {
    /// A compiled unit: its fingerprint and outputs.
    Build,
    /// An `incremental/` session dir. Always safe to drop; the next build of
    /// that crate is just not incremental.
    Incremental,
    /// A file uplifted into the profile dir (`target/debug/<bin>`, `lib<x>.rlib`,
    /// `<x>.d`), or an example's in `examples/`.
    Uplifted,
}

/// A set of paths removed together.
#[derive(Debug, Clone)]
pub struct Unit {
    /// What it is.
    pub kind: UnitKind,
    /// The paths that make it up; the first names it in logs.
    pub paths: Vec<PathBuf>,
    /// When it was last used, by the sweep's [`TimeRule`].
    pub last_used: SystemTime,
    /// The rustc hash in its fingerprint, if it has one.
    pub rustc: Option<u64>,
}

/// The profile dirs under `root`: dirs holding one of cargo's lock files, up
/// to [`MAX_PROFILE_DEPTH`] levels down. Sorted, so locks are always taken in
/// the same order.
pub fn profile_dirs(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    find_profiles(root, 0, &mut out)?;
    out.sort();
    Ok(out)
}

fn find_profiles(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> io::Result<()> {
    if LOCK_FILES.iter().any(|name| dir.join(name).is_file()) {
        out.push(dir.to_path_buf());
        return Ok(());
    }
    if depth >= MAX_PROFILE_DEPTH {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            find_profiles(&entry.path(), depth + 1, out)?;
        }
    }
    Ok(())
}

/// Every unit of every profile dir in `profiles`.
pub fn units(profiles: &[PathBuf], rule: TimeRule) -> io::Result<Vec<Unit>> {
    let mut out = Vec::new();
    for profile in profiles {
        profile_units(profile, rule, &mut out)?;
    }
    Ok(out)
}

struct Pending {
    kind: UnitKind,
    paths: Vec<PathBuf>,
    fingerprints: Vec<PathBuf>,
}

fn profile_units(profile: &Path, rule: TimeRule, out: &mut Vec<Unit>) -> io::Result<()> {
    let mut pending: Vec<Pending> = Vec::new();
    let mut legacy: HashMap<String, Pending> = HashMap::new();

    for entry in read_dir_or_empty(&profile.join("build"))? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if let Some(hash) = legacy_hash(&name) {
            legacy_entry(&mut legacy, hash).paths.push(path);
            continue;
        }
        if !entry.file_type()?.is_dir() {
            continue;
        }
        for unit in read_dir_or_empty(&path)? {
            let unit_name = unit.file_name().to_string_lossy().into_owned();
            if is_hash(&unit_name) && unit.file_type()?.is_dir() {
                let dir = unit.path();
                pending.push(Pending {
                    kind: UnitKind::Build,
                    fingerprints: vec![dir.join("fingerprint")],
                    paths: vec![dir],
                });
            }
        }
    }

    for entry in read_dir_or_empty(&profile.join(".fingerprint"))? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(hash) = legacy_hash(&name) {
            let group = legacy_entry(&mut legacy, hash);
            group.fingerprints.push(entry.path());
            group.paths.push(entry.path());
        }
    }

    for dir in ["deps", "examples"] {
        for entry in read_dir_or_empty(&profile.join(dir))? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let stem = name.split('.').next().unwrap_or(&name);
            match legacy_hash(stem) {
                Some(hash) => legacy_entry(&mut legacy, hash).paths.push(entry.path()),
                None if dir == "examples" && entry.file_type()?.is_file() => {
                    pending.push(single(UnitKind::Uplifted, entry.path()))
                }
                None => {}
            }
        }
    }

    for entry in read_dir_or_empty(&profile.join("incremental"))? {
        pending.push(single(UnitKind::Incremental, entry.path()));
    }

    for entry in fs::read_dir(profile)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type()?.is_file() && !LOCK_FILES.contains(&name.as_str()) {
            pending.push(single(UnitKind::Uplifted, entry.path()));
        }
    }

    pending.extend(legacy.into_values());
    for p in pending {
        let last_used = last_used(&p, rule)?;
        let rustc = p.fingerprints.iter().find_map(|dir| fingerprint_rustc(dir));
        out.push(Unit {
            kind: p.kind,
            paths: p.paths,
            last_used,
            rustc,
        });
    }
    Ok(())
}

fn single(kind: UnitKind, path: PathBuf) -> Pending {
    Pending {
        kind,
        paths: vec![path],
        fingerprints: Vec::new(),
    }
}

fn legacy_entry<'a>(map: &'a mut HashMap<String, Pending>, hash: &str) -> &'a mut Pending {
    map.entry(hash.to_string()).or_insert_with(|| Pending {
        kind: UnitKind::Build,
        paths: Vec::new(),
        fingerprints: Vec::new(),
    })
}

fn read_dir_or_empty(dir: &Path) -> io::Result<Vec<fs::DirEntry>> {
    match fs::read_dir(dir) {
        Ok(entries) => entries.collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Cargo's unit hash: 16 lowercase hex digits.
fn is_hash(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The hash of an old-layout name `<name>-<hash>`.
fn legacy_hash(name: &str) -> Option<&str> {
    let (_, hash) = name.rsplit_once('-')?;
    is_hash(hash).then_some(hash)
}

fn last_used(p: &Pending, rule: TimeRule) -> io::Result<SystemTime> {
    let mut newest = SystemTime::UNIX_EPOCH;
    match rule {
        TimeRule::Atime => {
            for path in &p.paths {
                walk(path, &mut |_, meta| {
                    if meta.is_file() {
                        for t in [meta.accessed(), meta.modified()].into_iter().flatten() {
                            newest = newest.max(t);
                        }
                    }
                })?;
            }
        }
        TimeRule::Fingerprint => {
            let mut found = false;
            for dir in &p.fingerprints {
                walk(dir, &mut |_, meta| {
                    if meta.is_file() {
                        if let Ok(t) = meta.modified() {
                            newest = newest.max(t);
                            found = true;
                        }
                    }
                })?;
            }
            if !found {
                for path in &p.paths {
                    walk(path, &mut |_, meta| {
                        if meta.is_file() {
                            if let Ok(t) = meta.modified() {
                                newest = newest.max(t);
                            }
                        }
                    })?;
                }
            }
        }
    }
    Ok(newest)
}

/// The rustc hash of the first fingerprint JSON in `dir` that has one. Read
/// with `O_NOATIME` where allowed, so the sweep itself never makes a unit look used.
fn fingerprint_rustc(dir: &Path) -> Option<u64> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    entries.sort();
    entries.into_iter().find_map(|path| {
        let text = read_noatime(&path).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        value.get("rustc")?.as_u64().filter(|h| *h != 0)
    })
}

/// Reads a file without updating its access time when the caller owns it.
pub fn read_noatime(path: &Path) -> io::Result<String> {
    let noatime = nix::fcntl::OFlag::O_NOATIME.bits();
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(noatime)
        .open(path)
    {
        Ok(file) => file,
        Err(_) => OpenOptions::new().read(true).open(path)?,
    };
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// Calls `f` for `path` and everything below it, without following symlinks.
/// Entries that vanish meanwhile are skipped.
pub fn walk(path: &Path, f: &mut dyn FnMut(&Path, &Metadata)) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    f(path, &meta);
    if meta.is_dir() {
        for entry in read_dir_or_empty(path)? {
            walk(&entry.path(), f)?;
        }
    }
    Ok(())
}

/// Disk usage of everything under `root`, counting each hard-linked inode once.
pub fn disk_usage(root: &Path) -> io::Result<u64> {
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let mut total = 0u64;
    walk(root, &mut |_, meta| {
        if meta.nlink() > 1 && !meta.is_dir() && !seen.insert((meta.dev(), meta.ino())) {
            return;
        }
        total += meta.blocks() * 512;
    })?;
    Ok(total)
}

/// The bytes removing `path` frees: files and dirs with no other hard link.
pub fn exclusive_bytes(path: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    walk(path, &mut |_, meta| {
        if meta.is_dir() || meta.nlink() <= 1 {
            total += meta.blocks() * 512;
        }
    })?;
    Ok(total)
}

/// The newest modification time of `path` or anything below it, dirs included.
pub fn newest_mtime(path: &Path) -> io::Result<SystemTime> {
    let mut newest = SystemTime::UNIX_EPOCH;
    walk(path, &mut |_, meta| {
        if let Ok(t) = meta.modified() {
            newest = newest.max(t);
        }
    })?;
    Ok(newest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_are_16_lowercase_hex() {
        assert!(is_hash("05f9e2842e352521"));
        assert!(!is_hash("05F9E2842E352521"));
        assert!(!is_hash("05f9e2842e35252"));
        assert_eq!(
            legacy_hash("serde_json-05f9e2842e352521"),
            Some("05f9e2842e352521")
        );
        assert_eq!(
            legacy_hash("proc-macro2-05f9e2842e352521"),
            Some("05f9e2842e352521")
        );
        assert_eq!(legacy_hash("serde_json"), None);
        assert_eq!(legacy_hash("alpha-0phtu55583lmb"), None);
    }
}
