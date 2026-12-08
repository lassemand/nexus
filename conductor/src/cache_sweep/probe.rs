//! The fingerprint rustc hashes of the installed toolchains.
//!
//! Cargo writes `"rustc": <hash>` into every unit's fingerprint JSON, a hash of
//! `rustc -vV` computed with cargo's own hasher (whose algorithm has changed
//! between cargo versions). Rather than re-implement it, the sweep builds a
//! one-line library with each installed toolchain's own cargo and rustc and
//! reads the hash back from that fingerprint. `cargo clippy` writes the same
//! hash as `cargo build` (checked on cargo 1.100), so clippy's units count as
//! current too.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::scan;

/// The hashes of every toolchain in `<rustup_home>/toolchains`, probed in
/// scratch dirs under `work` (removed afterwards). A toolchain whose probe
/// fails is logged and left out; an empty set means none worked.
pub fn installed_rustc_hashes(rustup_home: &Path, work: &Path) -> HashSet<u64> {
    let mut hashes = HashSet::new();
    let toolchains = match fs::read_dir(rustup_home.join("toolchains")) {
        Ok(entries) => entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect::<Vec<_>>(),
        Err(error) => {
            tracing::error!(%error, rustup_home = %rustup_home.display(), "cannot list toolchains");
            return hashes;
        }
    };
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for (i, toolchain) in toolchains.iter().enumerate() {
        let cargo = toolchain.join("bin/cargo");
        let rustc = toolchain.join("bin/rustc");
        if !cargo.is_file() || !rustc.is_file() {
            continue;
        }
        if !seen.insert(fs::canonicalize(&rustc).unwrap_or(rustc.clone())) {
            continue;
        }
        match probe(&cargo, &rustc, &work.join(format!("cache-sweep-probe-{i}"))) {
            Ok(Some(hash)) => {
                tracing::info!(toolchain = %toolchain.display(), hash, "installed rustc");
                hashes.insert(hash);
            }
            Ok(None) => {
                tracing::warn!(toolchain = %toolchain.display(), "probe build wrote no rustc hash")
            }
            Err(error) => {
                tracing::warn!(toolchain = %toolchain.display(), %error, "probe build failed")
            }
        }
    }
    hashes
}

/// Builds a tiny library with `cargo` and `rustc` in `dir` (created and
/// removed again) and returns the rustc hash of its fingerprint. Offline, with
/// a cleared environment, so nothing of the caller's cargo setup leaks in.
pub fn probe(cargo: &Path, rustc: &Path, dir: &Path) -> io::Result<Option<u64>> {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir.join("src"))?;
    let result = run_probe(cargo, rustc, dir);
    let _ = fs::remove_dir_all(dir);
    result
}

fn run_probe(cargo: &Path, rustc: &Path, dir: &Path) -> io::Result<Option<u64>> {
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"cache_sweep_probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )?;
    fs::write(dir.join("src/lib.rs"), "pub fn probe() {}\n")?;
    let mut cmd = Command::new(cargo);
    cmd.args(["build", "--offline", "--quiet"])
        .current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("CARGO_HOME", dir.join("cargo-home"))
        .env("CARGO_TARGET_DIR", dir.join("target"))
        .env("RUSTC", rustc)
        .stdin(Stdio::null());
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "{} build failed: {}",
            cargo.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let mut found = None;
    scan::walk(&dir.join("target"), &mut |path, meta| {
        if found.is_some() || !meta.is_file() || path.extension().is_none_or(|x| x != "json") {
            return;
        }
        let in_fingerprint = path.ancestors().any(|a| {
            a.file_name()
                .is_some_and(|n| n == "fingerprint" || n == ".fingerprint")
        });
        if !in_fingerprint {
            return;
        }
        found = fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.get("rustc")?.as_u64())
            .filter(|h| *h != 0);
    })?;
    Ok(found)
}
