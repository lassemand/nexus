#!/usr/bin/env python3
"""Timing of the CI shards (docs/guides/ci.md, "Shards").

  shard-report.py record <shard> <out.json>
      In a shard job, after `moon ci`: writes the shard's wall time (from
      $RUNNER_TEMP/shard-start), its setup time (until
      $RUNNER_TEMP/shard-setup-end, written just before `moon ci`), and every
      task moon ran with its time and result (.moon/cache/moon-ci/report.json).

  shard-report.py summary <dir>
      In ci-ok: reads every <dir>/*.json, writes a table to the job summary
      (each shard's wall time and setup, both from the job's start in the
      Actions API so the service containers count, and its slowest task), and
      the run's wall
      time: from the run's start (the Actions API, else $STARTED, the plan's
      start) to now. A run over 5 minutes gets a warning annotation naming the
      slowest shard and task, unless $COLD is true (a change to Cargo.lock,
      rust-toolchain.toml or .cargo/config.toml builds every dependency), which
      gets a notice instead. Never fails the job.
"""

import json
import os
import sys
import time
import urllib.request
from datetime import datetime

TARGET_SECONDS = 300


def read_epoch(path):
    try:
        with open(path, encoding="utf-8") as f:
            return int(f.read().strip())
    except (OSError, ValueError):
        return None


def tasks_from_report(path):
    try:
        with open(path, encoding="utf-8") as f:
            report = json.load(f)
    except (OSError, ValueError):
        return []
    tasks = []
    for action in report.get("actions", []):
        node = action.get("node", {})
        if node.get("action") != "run-task":
            continue
        duration = action.get("duration") or {}
        secs = duration.get("secs", 0) + duration.get("nanos", 0) / 1e9
        tasks.append({"target": node["params"]["target"], "secs": round(secs, 1), "status": action.get("status", "?")})
    return tasks


def record(shard, out):
    temp = os.environ.get("RUNNER_TEMP", "/tmp")
    now = int(time.time())
    start = read_epoch(os.path.join(temp, "shard-start"))
    setup_end = read_epoch(os.path.join(temp, "shard-setup-end"))
    data = {
        "shard": shard,
        "wall": now - start if start else None,
        "setup": setup_end - start if start and setup_end else None,
        "setup_end": setup_end,
        "end": now,
        "tasks": tasks_from_report(".moon/cache/moon-ci/report.json"),
    }
    with open(out, "w", encoding="utf-8") as f:
        json.dump(data, f)
    print(json.dumps(data))


def api_get(path):
    token = os.environ.get("GITHUB_TOKEN")
    repo = os.environ.get("GITHUB_REPOSITORY")
    api = os.environ.get("GITHUB_API_URL", "https://api.github.com")
    request = urllib.request.Request(
        f"{api}/repos/{repo}/{path}",
        headers={"Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json"},
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        return json.load(response)


def epoch(stamp):
    return int(datetime.fromisoformat(stamp.replace("Z", "+00:00")).timestamp())


def job_starts():
    """Each shard job's start (`moon ci (<shard>)`), from the Actions jobs API.

    The job starts before its service containers (Postgres), which the first
    step's clock misses."""
    run = os.environ.get("GITHUB_RUN_ID")
    if not (os.environ.get("GITHUB_TOKEN") and os.environ.get("GITHUB_REPOSITORY") and run):
        return {}
    starts = {}
    try:
        page = 1
        while True:
            jobs = api_get(f"actions/runs/{run}/jobs?per_page=100&page={page}").get("jobs", [])
            for job in jobs:
                name = job.get("name", "")
                if name.startswith("moon ci (") and name.endswith(")") and job.get("started_at"):
                    starts[name[len("moon ci ("):-1]] = epoch(job["started_at"])
            if len(jobs) < 100:
                return starts
            page += 1
    except Exception as error:  # noqa: BLE001 - the summary never fails the job
        print(f"shard-report.py: job starts from the API failed ({error}), using each shard's clock", file=sys.stderr)
        return starts


def run_started():
    token = os.environ.get("GITHUB_TOKEN")
    repo = os.environ.get("GITHUB_REPOSITORY")
    run = os.environ.get("GITHUB_RUN_ID")
    api = os.environ.get("GITHUB_API_URL", "https://api.github.com")
    if token and repo and run:
        try:
            request = urllib.request.Request(
                f"{api}/repos/{repo}/actions/runs/{run}",
                headers={"Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json"},
            )
            with urllib.request.urlopen(request, timeout=10) as response:
                started = json.load(response)["run_started_at"]
            return int(datetime.fromisoformat(started.replace("Z", "+00:00")).timestamp())
        except Exception as error:  # noqa: BLE001 - the summary never fails the job
            print(f"shard-report.py: run start from the API failed ({error}), using the plan's", file=sys.stderr)
    return read_int(os.environ.get("STARTED"))


def read_int(value):
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


def mmss(secs):
    if secs is None:
        return "?"
    secs = int(round(secs))
    return f"{secs // 60}m{secs % 60:02d}s"


def summary(directory):
    shards = []
    if os.path.isdir(directory):
        for name in sorted(os.listdir(directory)):
            if name.endswith(".json"):
                try:
                    with open(os.path.join(directory, name), encoding="utf-8") as f:
                        shards.append(json.load(f))
                except (OSError, ValueError):
                    pass
    starts = job_starts()
    for shard in shards:
        start = starts.get(shard.get("shard"))
        if start is None:
            continue
        if shard.get("end"):
            shard["wall"] = shard["end"] - start
        if shard.get("setup_end"):
            shard["setup"] = shard["setup_end"] - start
    started = run_started()
    wall = int(time.time()) - started if started else None
    cold = os.environ.get("COLD") == "true"

    out = ["## CI timing", ""]
    out.append(
        f"Run wall time to ci-ok: **{mmss(wall)}** (target {mmss(TARGET_SECONDS)}"
        + ("; exempt: a cold dependency build" if cold else "")
        + ")."
    )
    out += ["", "| Shard | Wall | Setup | moon | Slowest task |", "|---|---|---|---|---|"]
    slowest_shard = None
    for shard in sorted(shards, key=lambda s: -(s.get("wall") or 0)):
        tasks = shard.get("tasks") or []
        top = max(tasks, key=lambda t: t["secs"]) if tasks else None
        moon = (shard["wall"] - shard["setup"]) if shard.get("wall") and shard.get("setup") else None
        top_text = f"`{top['target']}` {mmss(top['secs'])}" if top else ""
        out.append(f"| {shard['shard']} | {mmss(shard.get('wall'))} | {mmss(shard.get('setup'))} | {mmss(moon)} | {top_text} |")
        if slowest_shard is None:
            slowest_shard = (shard, top)
    out.append("")
    text = "\n".join(out) + "\n"
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    if path:
        with open(path, "a", encoding="utf-8") as f:
            f.write(text)
    sys.stdout.write(text)

    if wall is not None and wall > TARGET_SECONDS:
        where = ""
        if slowest_shard:
            shard, top = slowest_shard
            where = f"; slowest shard {shard['shard']} ({mmss(shard.get('wall'))})"
            if top:
                where += f", slowest task {top['target']} ({mmss(top['secs'])})"
        kind = "notice" if cold else "warning"
        reason = " (cold dependency build, exempt)" if cold else ""
        print(f"::{kind} title=CI over 5 minutes::The run took {mmss(wall)}{reason}{where}.")


def main():
    args = sys.argv[1:]
    try:
        if len(args) == 3 and args[0] == "record":
            record(args[1], args[2])
        elif len(args) == 2 and args[0] == "summary":
            summary(args[1])
        else:
            sys.exit(__doc__)
    except SystemExit:
        raise
    except Exception as error:  # noqa: BLE001 - timing never fails a job
        print(f"shard-report.py: {error}", file=sys.stderr)


if __name__ == "__main__":
    main()
