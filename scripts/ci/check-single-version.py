#!/usr/bin/env python3
"""Fails when a Cargo.lock holds more than one version of a crate that must have
exactly one (SINGLE_VERSION, the only list; docs/guides/releases.md,
"Dependency updates").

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
LOCKS = ("Cargo.lock", "verdict/bench/Cargo.lock")


def problems(lock):
    """One line per listed crate that the text of a Cargo.lock holds in several versions."""
    versions = {}
    for package in tomllib.loads(lock).get("package", []):
        versions.setdefault(package["name"], []).append(package["version"])
    return [
        f"{len(versions[name])} versions of {name}: {', '.join(versions[name])}; {why}"
        for name, why in SINGLE_VERSION.items()
        if len(versions.get(name, [])) > 1
    ]


def main(paths):
    root = Path(__file__).resolve().parents[2]
    failed = False
    for path in [Path(p) for p in paths] or [root / p for p in LOCKS]:
        for problem in problems(path.read_text()):
            print(f"::error::{path}: {problem}")
            failed = True
    if not failed:
        print(f"ok: one version of {', '.join(SINGLE_VERSION)}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
