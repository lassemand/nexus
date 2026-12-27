#!/usr/bin/env python3
"""Decides whether a finished CI run of a Dependabot pull request needs a Linear
ticket, and collects what the architect agent reads to write it
(.github/workflows/dependabot-tickets.yml, docs/guides/releases.md, "Dependency
updates", NEX-386).

    scripts/ci/dependabot-tickets.py

- CI failed: kind `dependabot-ci-failed`.
- CI passed and any dependency is a major update: kind `dependabot-major`.
- Anything else (a minor or patch update that passed, a cancelled or skipped run,
  an older head, a closed pull request, another author): no ticket, one log line.

The label `no-automerge` has no say here. Pull requests and Dependabot's commit
messages are read with the code of dependabot-automerge.py, so both workflows
agree on what a major update is. Everything comes from the GitHub API; no code or
file of the pull request is checked out.

Writes `kind`, `dedupe_key`, `title_hint`, `pr_number` and `run_url` to
GITHUB_OUTPUT (`kind` empty: no ticket) and the context, one file per block of the
prompt in the order of their names, to CONTEXT_DIR.

Environment: GITHUB_EVENT_PATH, GITHUB_REPOSITORY, GITHUB_TOKEN (contents,
pull requests and actions: read), CONTEXT_DIR.

Tests: scripts/ci/test_dependabot_tickets.py.
"""

from __future__ import annotations

import importlib.util
import json
import os
import re
import sys
import urllib.request
from dataclasses import dataclass, field
from datetime import datetime, timedelta
from pathlib import Path

spec = importlib.util.spec_from_file_location("dependabot_automerge", Path(__file__).with_name("dependabot-automerge.py"))
assert spec is not None and spec.loader is not None
automerge = importlib.util.module_from_spec(spec)
sys.modules.setdefault("dependabot_automerge", automerge)
spec.loader.exec_module(automerge)

CI_FAILED, MAJOR_UPDATE = "dependabot-ci-failed", "dependabot-major"
AGGREGATE_JOB = "ci-ok"
LAST_LINES = 150
MAX_ERROR_LINES = 100
MAX_LINE = 500
MAX_JOBS = 5
MAX_LOG_BYTES = 22_000
MAX_LOGS_BYTES = 55_000

STAMP = re.compile(r"^\ufeff?(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(?:\.\d+)?Z ?")
ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
ERROR = re.compile(r"error|FAILED|panicked", re.IGNORECASE)
PASSED = re.compile(r"\bPASS \[|\.\.\. ok$|test result: ok\.")
TASK_PREFIX = re.compile(r"^\s*[\w-]+:[\w-]+ \|")


@dataclass
class Ticket:
    kind: str
    reason: str
    pull: dict = field(default_factory=dict)
    dependencies: list = field(default_factory=list)


def decide(run: dict, repo: str, gh) -> Ticket:
    """The ticket's kind, or an empty kind with the reason for none."""
    conclusion = run.get("conclusion")
    if run.get("event") != "pull_request":
        return Ticket("", f"the CI run's event is {run.get('event')}, not pull_request")
    if conclusion not in ("failure", "success"):
        return Ticket("", f"the CI run's conclusion is {conclusion}")
    pull = automerge.find_pull(run, gh)
    if pull is None:
        return Ticket("", f"no open pull request has the head {run['head_sha']}")
    problem = automerge.pull_problem({**pull, "labels": []}, run, repo)
    if problem:
        return Ticket("", problem, pull)
    deps = [dep for c in gh.commits(pull["number"]) if automerge.login(c.get("author")) == automerge.DEPENDABOT
            for dep in automerge.dependencies_of(c["commit"]["message"])]
    if conclusion == "failure":
        return Ticket(CI_FAILED, "CI failed", pull, deps)
    majors = list(dict.fromkeys(d.name for d in deps if d.update == automerge.MAJOR))
    if majors:
        return Ticket(MAJOR_UPDATE, f"major update of {', '.join(majors)}", pull, deps)
    return Ticket("", "CI passed and no dependency is a major update", pull, deps)


def failing_steps(job: dict) -> list[dict]:
    return [s for s in job.get("steps") or [] if s.get("conclusion") in ("failure", "timed_out")]


def instant(text: str) -> datetime:
    return datetime.fromisoformat(text[:19])


def fit(lines: list[str], limit: int) -> list[str]:
    """The last of the lines that fit in `limit` bytes together."""
    kept: list[str] = []
    for line in reversed(lines):
        limit -= len(line.encode()) + 1
        if limit < 0:
            break
        kept.insert(0, line)
    return kept


def trim_log(log: str, steps: list[dict], limit: int = MAX_LOG_BYTES) -> str:
    """The last lines of the failing steps (of the whole log when no step's time is
    known), then every other distinct error line, in about `limit` bytes. The end of the
    step gets two thirds, and is cut from its start: the root cause is usually last. Step times are whole seconds, so
    the next steps can fall in the same one: the text ends at the step's `##[error]`."""
    windows = [(instant(s["started_at"]), instant(s["completed_at"]) + timedelta(seconds=1))
               for s in steps if s.get("started_at") and s.get("completed_at")]
    lines: list[tuple[bool, str]] = []
    inside = not windows
    for raw in log.splitlines():
        stamp = STAMP.match(raw)
        if stamp:
            raw = raw[stamp.end():]
            if windows:
                at = instant(stamp.group(1))
                inside = any(start <= at <= end for start, end in windows)
        lines.append((inside, ANSI.sub("", raw).rstrip()[:MAX_LINE]))
    in_step = [i for i, (inside, _) in enumerate(lines) if inside] or list(range(len(lines)))
    ends = [n for n, i in enumerate(in_step) if lines[i][1].startswith("##[error]")]
    if ends:
        in_step = in_step[:ends[-1] + 1]
    tail = in_step[-LAST_LINES:]
    shown = set(tail)
    errors = list(dict.fromkeys(TASK_PREFIX.sub("", text).strip() for i, (_, text) in enumerate(lines)
                                if i not in shown and ERROR.search(text) and not PASSED.search(text)))
    last = fit([lines[i][1] for i in tail], limit * 2 // 3)
    out = [f"== last {len(last)} lines of the failing step", *last]
    first = fit(errors[:MAX_ERROR_LINES][::-1], limit // 3)[::-1]
    if first:
        out += [f"== other error lines of the log ({len(errors)}, the first {len(first)})", *first]
    return "\n".join(out) + "\n"


def write_context(ticket: Ticket, run: dict, gh, folder: Path) -> None:
    folder.mkdir(parents=True, exist_ok=True)
    pull = ticket.pull
    deps = "\n".join(f"{d.name}: {d.old} -> {d.new} ({d.update})" for d in ticket.dependencies)
    (folder / "1-dependencies.txt").write_text((deps or "Dependabot's commits list none") + "\n", encoding="utf-8")
    if ticket.kind == CI_FAILED:
        jobs = [j for j in gh.jobs(run["id"]) if j.get("conclusion") in ("failure", "timed_out")]
        jobs = [j for j in jobs if j["name"] != AGGREGATE_JOB] or jobs
        listed = []
        for j in jobs:
            steps = ", ".join(s["name"] for s in failing_steps(j)) or "unknown"
            listed.append(f"{j['name']} ({j['conclusion']}): {j['html_url']}\n  failing step: {steps}")
        (folder / "2-failed-checks.txt").write_text("\n".join(listed or ["no failed job found"]) + "\n", encoding="utf-8")
        limit = min(MAX_LOG_BYTES, MAX_LOGS_BYTES // max(1, min(len(jobs), MAX_JOBS)))
        for n, j in enumerate(jobs[:MAX_JOBS], start=1):
            name = re.sub(r"[^A-Za-z0-9-]+", "-", j["name"]).strip("-")
            try:
                text = trim_log(gh.job_log(j["id"]), failing_steps(j), limit)
            except automerge.AutomergeError as e:
                text = f"the log could not be read: {e}\n"
            (folder / f"3-log-{n}-{name}.txt").write_text(text, encoding="utf-8")
    files = sorted(gh.files(pull["number"]), key=lambda f: (f["filename"].endswith(".lock"), f["filename"]))
    diff = "\n".join(f"--- {f['filename']} ({f['status']}, +{f['additions']} -{f['deletions']})\n"
                     f"{f.get('patch') or '[GitHub gives no patch: too large or binary]'}" for f in files)
    body = f"Title: {pull['title']}\n\n{pull.get('body') or ''}\n"
    order = ("4-diff.txt", "5-pull-request.txt") if ticket.kind == CI_FAILED else ("5-diff.txt", "4-pull-request.txt")
    (folder / order[0]).write_text(diff + "\n", encoding="utf-8")
    (folder / order[1]).write_text(body, encoding="utf-8")


class RestGitHub(automerge.RestGitHub):
    def jobs(self, run_id: int) -> list[dict]:
        return self._try("GET", f"/actions/runs/{run_id}/jobs?filter=latest&per_page=100", self.read_token)["jobs"]

    def files(self, number: int) -> list[dict]:
        return self._pages(f"/pulls/{number}/files")

    def job_log(self, job_id: int) -> str:
        """GitHub redirects to a storage host, which must not get the token."""
        req = urllib.request.Request(f"{self.api}/repos/{self.repo}/actions/jobs/{job_id}/logs",
                                     headers={"User-Agent": "nexus-dependabot-tickets"})
        req.add_unredirected_header("Authorization", f"Bearer {self.read_token}")
        try:
            with urllib.request.urlopen(req, timeout=120) as resp:
                return resp.read().decode("utf-8", errors="replace")
        except OSError as e:
            raise automerge.AutomergeError(f"reading the log of job {job_id} failed: {e}") from e


def outputs(ticket: Ticket, run: dict) -> str:
    if not ticket.kind:
        return "kind=\n"
    number = ticket.pull["number"]
    title = re.sub(r"\s+", " ", ticket.pull["title"]).strip()[:200]
    return (f"kind={ticket.kind}\ndedupe_key=dependabot-pr-{number}\npr_number={number}\n"
            f"title_hint={title}\nrun_url={run['html_url']}\n")


def main() -> int:
    env = os.environ
    with open(env["GITHUB_EVENT_PATH"], encoding="utf-8") as f:
        run = json.load(f)["workflow_run"]
    gh = RestGitHub(env["GITHUB_REPOSITORY"], env["GITHUB_TOKEN"])
    try:
        ticket = decide(run, env["GITHUB_REPOSITORY"], gh)
        print(f"{'Ticket ' + ticket.kind if ticket.kind else 'No ticket'}: {ticket.reason}.")
        if ticket.kind:
            write_context(ticket, run, gh, Path(env["CONTEXT_DIR"]))
        automerge.append("GITHUB_OUTPUT", outputs(ticket, run))
    except automerge.AutomergeError as e:
        print(f"::error::{e}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
