#!/usr/bin/env python3
"""Fails when a chart's vendored dependencies do not match its Chart.lock.

ArgoCD deploys the archives committed in infra/charts/<ns>/<chart>/charts/, so
a Chart.lock bumped without its archive changes nothing, or breaks the sync.
For every chart folder with a Chart.lock or a charts/*.tgz this checks that

- every dependency in Chart.lock has exactly one archive with its name and
  version;
- there is no other archive.

The name and version are read from the Chart.yaml inside the archive, never
from the file name: strimzi-kafka-operator 1.0.0 ships as
strimzi-kafka-operator-helm-3-chart-1.0.0.tgz.

Chart.lock and Chart.yaml are read with a small parser (no PyYAML on the CI
runner); a Chart.lock without a dependency it can read is an error, not a pass.

Fix a failure with `helm dependency update <chart folder>` and commit both
charts/ and Chart.lock. On a Dependabot pull request
.github/workflows/helm-revendor.yml does it (docs/guides/releases.md,
"Dependency updates").

Usage: scripts/ci/check-helm-vendored.py [repo-root]
"""

import re
import sys
import tarfile
from pathlib import Path

CHARTS_DIR = "infra/charts"
FIELD = re.compile(r"^(?P<lead>- |  )(?P<key>[A-Za-z]+):\s*(?P<value>.*?)\s*$")
TOP_LEVEL = re.compile(r"^(?P<key>name|version):\s*(?P<value>.*?)\s*$")


class CheckError(Exception):
    pass


def unquote(value):
    if len(value) >= 2 and value[0] == value[-1] and value[0] in "'\"":
        return value[1:-1]
    return value


def lock_dependencies(text):
    """The (name, version) pairs of a Chart.lock, as helm writes it."""
    entries = []
    inside = False
    for line in text.splitlines():
        if not line.startswith((" ", "-")):
            inside = line.rstrip() == "dependencies:"
            continue
        m = FIELD.match(line) if inside else None
        if not m:
            continue
        if m["lead"] == "- ":
            entries.append({})
        if entries:
            entries[-1][m["key"]] = unquote(m["value"])
    if not entries or any(not e.get("name") or not e.get("version") for e in entries):
        raise CheckError("no readable dependencies in Chart.lock")
    return [(e["name"], e["version"]) for e in entries]


def archive_chart(path):
    """The (name, version) in the top-level Chart.yaml of a chart archive."""
    try:
        with tarfile.open(path, "r:gz") as tar:
            for member in tar:
                parts = member.name.removeprefix("./").split("/")
                if len(parts) == 2 and parts[1] == "Chart.yaml" and member.isfile():
                    text = tar.extractfile(member).read().decode()
                    break
            else:
                raise CheckError(f"{path.name} has no Chart.yaml")
    except (tarfile.TarError, OSError, EOFError, UnicodeDecodeError) as e:
        raise CheckError(f"{path.name} is not a readable chart archive: {e}") from e
    found = {m["key"]: unquote(m["value"]) for m in map(TOP_LEVEL.match, text.splitlines()) if m}
    if not found.get("name") or not found.get("version"):
        raise CheckError(f"{path.name}: its Chart.yaml has no name or version")
    return found["name"], found["version"]


def check_chart(chart):
    """The problems of one chart folder."""
    problems = []
    lock = chart / "Chart.lock"
    locked = []
    if lock.is_file():
        try:
            locked = lock_dependencies(lock.read_text())
        except CheckError as e:
            return [str(e)]
    vendored = {}
    for path in sorted(chart.glob("charts/*.tgz")):
        try:
            vendored.setdefault(archive_chart(path), []).append(path.name)
        except CheckError as e:
            problems.append(str(e))
    for name, version in locked:
        files = vendored.pop((name, version), [])
        if not files:
            others = [f"{v} in {fs[0]}" for (n, v), fs in vendored.items() if n == name]
            found = f" (found {', '.join(others)})" if others else ""
            problems.append(f"Chart.lock has {name} {version}, but charts/ has no archive of it{found}")
        elif len(files) > 1:
            problems.append(f"{name} {version} is vendored more than once: {', '.join(files)}")
    for (name, version), files in vendored.items():
        for file in files:
            problems.append(f"charts/{file} ({name} {version}) is not in Chart.lock")
    return problems


def check(root):
    """Returns (number of charts checked, problems)."""
    base = Path(root, CHARTS_DIR)
    charts = {p.parent for p in base.glob("*/*/Chart.lock")}
    charts |= {p.parent.parent for p in base.glob("*/*/charts/*.tgz")}
    problems = []
    for chart in sorted(charts):
        problems += [f"{chart.relative_to(root)}: {p}" for p in check_chart(chart)]
    return len(charts), problems


def main():
    root = Path(sys.argv[1] if len(sys.argv) > 1 else Path(__file__).resolve().parents[2]).resolve()
    count, problems = check(root)
    if count == 0:
        problems.append(f"no chart with a Chart.lock under {CHARTS_DIR}")
    if problems:
        print("\n".join(problems), file=sys.stderr)
        print("run `helm dependency update <chart folder>` and commit charts/ and Chart.lock", file=sys.stderr)
        return 1
    print(f"{count} charts: every vendored archive matches its Chart.lock")
    return 0


if __name__ == "__main__":
    sys.exit(main())
