#!/usr/bin/env python3
"""Checks that rustls gets at most one crypto provider in every crate's build.

rustls 0.23 picks its process-wide default provider from its own cargo
features. When a dependency enables `aws_lc_rs` next to the `ring` the rest of
the stack uses (yahoo_finance_api 5 did, through reqwest 0.13), rustls can no
longer pick one, and every TLS client that relies on the default (sqlx's
Postgres TLS, the Slack client) panics at runtime.

Cargo unifies features per build, and moon builds and tests one crate at a
time, so the check asks cargo, for each workspace member, which features of
each rustls version that crate's build enables (`cargo tree -i rustls -f {f}`,
dev-dependencies included), and fails when more than one provider is on.

Usage: scripts/ci/check-rustls-providers.py   (needs cargo on PATH)
"""

import json
import re
import subprocess
import sys

WORKSPACES = [".", "verdict/bench"]

# rustls feature -> the provider it turns on.
PROVIDER_FEATURES = {
    "ring": "ring",
    "aws_lc_rs": "aws-lc-rs",
    "aws-lc-rs": "aws-lc-rs",
    "fips": "aws-lc-rs",
}

TREE_LINE = re.compile(r"^rustls v(?P<version>\S+)(?: \([^)]*\))?\|(?P<features>.*)$")


def providers(features):
    """The providers a set of rustls features turns on."""
    return {PROVIDER_FEATURES[f] for f in features if f in PROVIDER_FEATURES}


def parse_tree(output):
    """(version, features) for every rustls line of `cargo tree -f '{p}|{f}'`."""
    found = []
    for line in output.splitlines():
        m = TREE_LINE.match(line.strip())
        if m:
            features = {f for f in m.group("features").split(",") if f}
            found.append((m.group("version"), features))
    return found


def cargo(args, workspace):
    return subprocess.run(
        ["cargo", *args, "--manifest-path", f"{workspace}/Cargo.toml", "--locked"],
        capture_output=True,
        text=True,
    )


def metadata(workspace, deps):
    args = ["metadata", "--format-version", "1"] + ([] if deps else ["--no-deps"])
    out = cargo(args, workspace)
    if out.returncode != 0:
        sys.exit(f"cargo metadata failed in {workspace}:\n{out.stderr}")
    return json.loads(out.stdout)


def problems_in(workspace):
    members = [p["name"] for p in metadata(workspace, deps=False)["packages"]]
    versions = sorted(
        {p["version"] for p in metadata(workspace, deps=True)["packages"] if p["name"] == "rustls"}
    )
    problems = []
    seen = 0
    for member in members:
        for version in versions:
            out = cargo(
                [
                    "tree",
                    "-p",
                    member,
                    "-i",
                    f"rustls@{version}",
                    "--target",
                    "all",
                    "--depth",
                    "0",
                    "-f",
                    "{p}|{f}",
                ],
                workspace,
            )
            if out.returncode != 0:
                if "did not match any packages" in out.stderr:
                    continue
                sys.exit(f"cargo tree failed for {member} in {workspace}:\n{out.stderr}")
            for found_version, features in parse_tree(out.stdout):
                seen += 1
                on = providers(features)
                if len(on) > 1:
                    problems.append(
                        f"{workspace}: {member} builds rustls {found_version} with "
                        f"{' and '.join(sorted(on))} (features: {', '.join(sorted(features))})"
                    )
    if versions and not seen:
        sys.exit(
            f"{workspace}: rustls is in the lockfile but no crate's `cargo tree` output "
            "was understood; has cargo's output format changed?"
        )
    return problems


def main():
    problems = [p for ws in WORKSPACES for p in problems_in(ws)]
    if problems:
        print("rustls gets more than one crypto provider, so it cannot pick a default:")
        for p in problems:
            print(f"  {p}")
        print(
            "Find the dependency that adds the second one with "
            "`cargo tree -p <crate> -e features -i rustls` and keep it on a version or "
            "feature set that uses ring."
        )
        sys.exit(1)
    print("rustls: at most one crypto provider in every crate's build")


if __name__ == "__main__":
    main()
