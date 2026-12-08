//! The cache sweep (NEX-324) on temporary target dirs laid out like cargo 1.100's.

use std::collections::HashSet;
use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use conductor::cache_sweep::{
    probe, scan, sweep_target, worktrees::sweep_worktrees, TargetSettings, TimeRule,
};

const DAY: Duration = Duration::from_secs(24 * 3600);
const CURRENT: u64 = 17_196_716_639_556_871_883;
const OLD: u64 = 18_071_862_165_218_894_360;
const KIB: usize = 1024;

fn installed() -> HashSet<u64> {
    HashSet::from([CURRENT])
}

fn settings(now: SystemTime, budget_bytes: u64) -> TargetSettings {
    TargetSettings {
        unused_after: 14 * DAY,
        budget_bytes,
        lock_wait: Duration::from_millis(50),
        lock_poll: Duration::from_millis(10),
        time_rule: TimeRule::Fingerprint,
        dry_run: false,
        now,
    }
}

fn profile(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    for lock in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        File::create(dir.join(lock)).unwrap();
    }
    dir
}

fn payload(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn set_times(path: &Path, accessed: SystemTime, modified: SystemTime) {
    let meta = fs::symlink_metadata(path).unwrap();
    if meta.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            set_times(&entry.unwrap().path(), accessed, modified);
        }
    }
    File::open(path)
        .unwrap()
        .set_times(
            FileTimes::new()
                .set_accessed(accessed)
                .set_modified(modified),
        )
        .unwrap();
}

/// A new-layout unit `build/<pkg>/<hash>/` with a fingerprint naming `rustc`
/// and an rlib of `bytes`, last built `age` ago.
fn unit(
    profile: &Path,
    pkg: &str,
    hash: &str,
    rustc: u64,
    bytes: usize,
    age: Duration,
    now: SystemTime,
) -> PathBuf {
    let dir = profile.join("build").join(pkg).join(hash);
    fs::create_dir_all(dir.join("fingerprint")).unwrap();
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(
        dir.join(format!("fingerprint/lib-{pkg}")),
        "0123456789abcdef",
    )
    .unwrap();
    fs::write(
        dir.join(format!("fingerprint/lib-{pkg}.json")),
        format!(r#"{{"rustc":{rustc},"features":"[]","target":1}}"#),
    )
    .unwrap();
    fs::write(
        dir.join(format!("out/lib{pkg}-{hash}.rlib")),
        payload(bytes, rustc ^ bytes as u64),
    )
    .unwrap();
    set_times(&dir, now - age, now - age);
    dir
}

fn incremental(
    profile: &Path,
    name: &str,
    bytes: usize,
    age: Duration,
    now: SystemTime,
) -> PathBuf {
    let dir = profile.join("incremental").join(name).join("s-session");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("query-cache.bin"), payload(bytes, 7)).unwrap();
    let top = profile.join("incremental").join(name);
    set_times(&top, now - age, now - age);
    top
}

fn usage(path: &Path) -> u64 {
    scan::disk_usage(path).unwrap()
}

#[test]
fn old_toolchain_units_are_removed_and_current_ones_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("target");
    let now = SystemTime::now();
    let debug = profile(&root, "debug");
    let current = unit(
        &debug,
        "serde",
        "05f9e2842e352521",
        CURRENT,
        16 * KIB,
        DAY,
        now,
    );
    let old = unit(
        &debug,
        "serde",
        "1dade1fe7c285682",
        OLD,
        512 * KIB,
        DAY,
        now,
    );
    let old_release = unit(
        &profile(&root, "release"),
        "tokio",
        "a3b2c75dd33a95d2",
        OLD,
        512 * KIB,
        40 * DAY,
        now,
    );

    let budget = usage(&root) - usage(&old) - usage(&old_release) + 4 * KIB as u64;
    let report = sweep_target(&root, Some(&installed()), &settings(now, budget)).unwrap();

    assert!(current.exists());
    assert!(!old.exists());
    assert!(!old_release.exists());
    assert!(
        !old_release.parent().unwrap().exists(),
        "an emptied package dir is removed"
    );
    assert!(report.old_toolchain >= 1024 * KIB as u64);
    assert_eq!(
        (report.unused, report.budget),
        (0, 0),
        "under budget after step 1, so it stops"
    );
    assert_eq!(report.units_removed, 2);
    assert!(report.after < report.before);
    assert!(
        debug.join(".cargo-lock").exists(),
        "lock files are never removed"
    );
}

#[test]
fn the_old_toolchain_rule_is_skipped_when_recent_units_name_no_installed_rustc() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("target");
    let now = SystemTime::now();
    let debug = profile(&root, "debug");
    let recent = unit(&debug, "serde", "05f9e2842e352521", OLD, 64 * KIB, DAY, now);

    let report = sweep_target(&root, Some(&installed()), &settings(now, usage(&root) - 1)).unwrap();

    assert_eq!(report.old_toolchain, 0);
    assert!(
        recent.exists() || report.budget > 0,
        "only the budget rule may remove it"
    );
}

#[test]
fn units_unused_for_longer_than_the_limit_are_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("target");
    let now = SystemTime::now();
    let debug = profile(&root, "debug");
    let fresh = unit(
        &debug,
        "serde",
        "05f9e2842e352521",
        CURRENT,
        16 * KIB,
        13 * DAY,
        now,
    );
    let stale = unit(
        &debug,
        "tokio",
        "1dade1fe7c285682",
        CURRENT,
        512 * KIB,
        15 * DAY,
        now,
    );

    let budget = usage(&root) - usage(&stale) + 4 * KIB as u64;
    let report = sweep_target(&root, Some(&installed()), &settings(now, budget)).unwrap();

    assert!(fresh.exists());
    assert!(!stale.exists());
    assert!(report.unused > 0);
    assert_eq!((report.old_toolchain, report.budget), (0, 0));
}

#[test]
fn the_atime_rule_keeps_a_unit_read_recently() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("target");
    let now = SystemTime::now();
    let debug = profile(&root, "debug");
    let read = unit(
        &debug,
        "serde",
        "05f9e2842e352521",
        CURRENT,
        256 * KIB,
        30 * DAY,
        now,
    );
    set_times(&read, now - DAY, now - 30 * DAY);
    let unread = unit(
        &debug,
        "tokio",
        "1dade1fe7c285682",
        CURRENT,
        256 * KIB,
        30 * DAY,
        now,
    );

    let budget = usage(&root) - usage(&unread) + 4 * KIB as u64;
    let mut s = settings(now, budget);
    s.time_rule = TimeRule::Atime;
    let report = sweep_target(&root, Some(&installed()), &s).unwrap();

    assert!(read.exists());
    assert!(!unread.exists());
    assert!(report.unused > 0);
}

#[test]
fn the_budget_removes_incremental_first_then_least_recently_used_and_stops() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("target");
    let now = SystemTime::now();
    let debug = profile(&root, "debug");
    let oldest = unit(
        &debug,
        "a",
        "0000000000000001",
        CURRENT,
        256 * KIB,
        10 * DAY,
        now,
    );
    let middle = unit(
        &debug,
        "b",
        "0000000000000002",
        CURRENT,
        256 * KIB,
        5 * DAY,
        now,
    );
    let newest = unit(
        &debug,
        "c",
        "0000000000000003",
        CURRENT,
        256 * KIB,
        DAY,
        now,
    );
    let inc = incremental(&debug, "c-1abcdefghijk", 256 * KIB, Duration::ZERO, now);

    let budget = usage(&root) - usage(&inc) - usage(&oldest) + 4 * KIB as u64;
    let report = sweep_target(&root, Some(&installed()), &settings(now, budget)).unwrap();

    assert!(
        !inc.exists(),
        "incremental/ goes first even when it is the newest"
    );
    assert!(!oldest.exists());
    assert!(middle.exists(), "stops as soon as it is under budget");
    assert!(newest.exists());
    assert_eq!(report.units_removed, 2);
    assert!(report.budget > 0);
    assert!(report.after <= budget);
}

#[test]
fn a_target_dir_under_budget_is_not_touched() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("target");
    let now = SystemTime::now();
    let old = unit(
        &profile(&root, "debug"),
        "serde",
        "1dade1fe7c285682",
        OLD,
        16 * KIB,
        30 * DAY,
        now,
    );

    let report = sweep_target(&root, Some(&installed()), &settings(now, usage(&root))).unwrap();

    assert!(old.exists());
    assert_eq!(report.units_removed, 0);
    assert_eq!(report.before, report.after);
}

#[test]
fn a_held_lock_skips_the_dir_and_deletes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("target");
    let now = SystemTime::now();
    let debug = profile(&root, "debug");
    let release = profile(&root, "release");
    let old = unit(
        &debug,
        "serde",
        "1dade1fe7c285682",
        OLD,
        64 * KIB,
        30 * DAY,
        now,
    );
    let other = unit(
        &release,
        "tokio",
        "05f9e2842e352521",
        CURRENT,
        64 * KIB,
        30 * DAY,
        now,
    );

    let build = File::options()
        .write(true)
        .open(release.join(".cargo-build-lock"))
        .unwrap();
    build.lock().unwrap();
    let report = sweep_target(&root, Some(&installed()), &settings(now, 0)).unwrap();

    assert!(report.skipped_locked);
    assert_eq!(report.units_removed, 0);
    assert!(old.exists() && other.exists());
    let held = File::options()
        .write(true)
        .open(debug.join(".cargo-lock"))
        .unwrap();
    assert!(held.try_lock().is_ok(), "nothing stays locked after a skip");
    drop(held);

    build.unlock().unwrap();
    let report = sweep_target(&root, Some(&installed()), &settings(now, 0)).unwrap();
    assert!(!report.skipped_locked);
    assert!(!old.exists() && !other.exists());
}

#[test]
fn old_layout_units_are_removed_whole_by_hash() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("target");
    let now = SystemTime::now();
    let debug = profile(&root, "debug");
    let h = "0123456789abcdef";
    let fp = debug.join(format!(".fingerprint/proc-macro2-{h}"));
    fs::create_dir_all(&fp).unwrap();
    fs::write(
        fp.join("lib-proc_macro2.json"),
        format!(r#"{{"rustc":{OLD}}}"#),
    )
    .unwrap();
    let build = debug.join(format!("build/proc-macro2-{h}/out"));
    fs::create_dir_all(&build).unwrap();
    fs::write(build.join("generated.rs"), payload(64 * KIB, 1)).unwrap();
    fs::create_dir_all(debug.join("deps")).unwrap();
    let rlib = debug.join(format!("deps/libproc_macro2-{h}.rlib"));
    let dep_info = debug.join(format!("deps/proc_macro2-{h}.d"));
    fs::write(&rlib, payload(64 * KIB, 2)).unwrap();
    fs::write(&dep_info, "x").unwrap();
    let current = unit(
        &debug,
        "serde",
        "05f9e2842e352521",
        CURRENT,
        16 * KIB,
        DAY,
        now,
    );

    let budget = usage(&current) + 64 * KIB as u64;
    let report = sweep_target(&root, Some(&installed()), &settings(now, budget)).unwrap();

    assert!(!fp.exists() && !build.exists() && !rlib.exists() && !dep_info.exists());
    assert!(current.exists());
    assert!(report.old_toolchain > 0);
}

#[test]
fn a_stale_worktree_target_is_removed_and_a_fresh_one_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("worktrees");
    let now = SystemTime::now();
    let stale = root.join("old-set/target");
    let fresh = root.join("busy-set/target");
    for (dir, age) in [(&stale, 4 * DAY), (&fresh, DAY)] {
        let debug = profile(dir, "debug");
        unit(
            &debug,
            "serde",
            "05f9e2842e352521",
            CURRENT,
            64 * KIB,
            age,
            now,
        );
        set_times(dir, now - age, now - age);
    }
    fs::create_dir_all(root.join("no-target-set/src")).unwrap();

    let report = sweep_worktrees(&root, 3 * DAY, now, false).unwrap();

    assert!(!stale.exists());
    assert!(fresh.exists());
    assert!(root.join("old-set").exists(), "only target/ is removed");
    assert_eq!(report.removed_dirs, vec![stale]);
    assert_eq!(report.fresh, vec![fresh]);
    assert!(report.removed > 0 && report.after > 0);
    assert_eq!(report.before, report.removed + report.after);
}

#[test]
fn a_locked_stale_worktree_target_is_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("worktrees");
    let now = SystemTime::now();
    let stale = root.join("old-set/target");
    let debug = profile(&stale, "debug");
    unit(
        &debug,
        "serde",
        "05f9e2842e352521",
        CURRENT,
        16 * KIB,
        4 * DAY,
        now,
    );
    set_times(&stale, now - 4 * DAY, now - 4 * DAY);
    let lock = File::options()
        .write(true)
        .open(debug.join(".cargo-lock"))
        .unwrap();
    lock.lock().unwrap();

    let report = sweep_worktrees(&root, 3 * DAY, now, false).unwrap();

    assert!(stale.exists());
    assert_eq!(report.skipped_locked, 1);
    assert_eq!(report.removed, 0);
}

#[test]
fn a_dry_run_removes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("target");
    let now = SystemTime::now();
    let old = unit(
        &profile(&root, "debug"),
        "serde",
        "1dade1fe7c285682",
        OLD,
        64 * KIB,
        30 * DAY,
        now,
    );
    let mut s = settings(now, 0);
    s.dry_run = true;

    let report = sweep_target(&root, Some(&installed()), &s).unwrap();

    assert!(old.exists());
    assert!(report.old_toolchain > 0);
    assert!(report.after < report.before);
}

#[test]
fn the_probe_reads_the_rustc_hash_cargo_writes() {
    let sysroot = std::process::Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .unwrap();
    let sysroot = PathBuf::from(String::from_utf8(sysroot.stdout).unwrap().trim());
    let tmp = tempfile::tempdir().unwrap();

    let hash = probe::probe(
        &sysroot.join("bin/cargo"),
        &sysroot.join("bin/rustc"),
        &tmp.path().join("p"),
    )
    .unwrap();

    assert!(hash.is_some_and(|h| h != 0), "{hash:?}");
    assert!(!tmp.path().join("p").exists(), "the probe cleans up");
}
