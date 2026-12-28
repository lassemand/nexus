#!/usr/bin/env python3
"""Fails when a Cargo.lock holds more than one version of a crate that must have
exactly one (SINGLE_VERSION), or any version of a crate that must not be in it
at all (FORBIDDEN); docs/guides/releases.md, "Dependency updates".

Two versions of a crate are unrelated crates to Rust: their traits do not match,
and a global set through one is not seen through the other. When the crate and
the one built on it are updated together, there is one again
(`cargo tree -d -i <crate>` shows who asks for which).

Usage: scripts/ci/check-single-version.py [<Cargo.lock>...]
Without arguments, the lock files of LOCKS. Tests: test_check_single_version.py.
"""

import sys
import tomllib
from pathlib import Path

SINGLE_VERSION = {
    "metrics": "metrics-exporter-prometheus must be built on the version our crates record "
    "with, or /metrics and the Pushgateway get nothing (PR #465)",
}
FORBIDDEN = {
    "aws-lc-rs": "a second rustls crypto provider next to ring: the images build the "
    "workspace in one cargo build, so rustls then has both providers and kube's client "
    "panics at startup (NEX-392); pick a dependency's ring feature instead "
    "(`cargo tree -i aws-lc-rs -e features` shows who asks for it)",
}
LOCKS = ("Cargo.lock", "verdict/bench/Cargo.lock")


def problems(lock):
    """One line per SINGLE_VERSION crate a Cargo.lock's text holds in several versions,
    and per FORBIDDEN crate it holds at all."""
    versions = {}
    for package in tomllib.loads(lock).get("package", []):
        versions.setdefault(package["name"], []).append(package["version"])
    return [
        f"{len(versions[name])} versions of {name}: {', '.join(versions[name])}; {why}"
        for name, why in SINGLE_VERSION.items()
        if len(versions.get(name, [])) > 1
    ] + [
        f"{name} {', '.join(versions[name])} must not be a dependency: {why}"
        for name, why in FORBIDDEN.items()
        if name in versions
    ]


def main(paths):
    root = Path(__file__).resolve().parents[2]
    failed = False
    for path in [Path(p) for p in paths] or [root / p for p in LOCKS]:
        for problem in problems(path.read_text()):
            print(f"::error::{path}: {problem}")
            failed = True
    if not failed:
        print(f"ok: one version of {', '.join(SINGLE_VERSION)}; none of {', '.join(FORBIDDEN)}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
