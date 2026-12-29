#!/usr/bin/env python3
"""Decides what a CI run compares with, for scripts/ci/moon-ci.sh.

Prints, and appends to $GITHUB_OUTPUT and $GITHUB_ENV:

  MOON_BASE=<ref or sha>   the base of the affected selection;
  MOON_CI_ALL=<reason>     set when every task runs (then MOON_BASE is empty).

and writes the decision to $GITHUB_STEP_SUMMARY. docs/guides/ci.md, "What a
push to main runs".

  pull_request       MOON_BASE=origin/<base branch>. Everything when the pull
                     request changes a run-everything file (FULL_RUN_FILES),
                     so a bump of moon is tested by the tasks it runs, or when
                     its changes cannot be read.
  workflow_dispatch  everything.
  schedule           everything (the nightly full run).
  push to main       MOON_BASE=<the commit of the last successful CI run on
                     main>, read from the Actions API, so the commits of a
                     failed, cancelled or dropped run are tested again by the
                     next one. Everything when that commit cannot be found (an
                     API error, no such run, none in this push's history, a
                     shallow clone, `before` all zeros) or when the range
                     touches a run-everything file (FULL_RUN_FILES).

A successful run is one of this workflow with conclusion `success`, on branch
main of this repository, from a push, the schedule or a manual run (a pull
request run never counts), other than this run. Of those whose commit is an
ancestor of the pushed commit, the nearest wins.

CI_RANGE_RUNS_FILE=<json> replaces the API answer (tests: test_ci_range.py).
"""

import fnmatch
import json
import os
import subprocess
import sys
import urllib.error
import urllib.request

FULL_RUN_FILES = [
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
    ".prototools",
    ".moon/*",
    ".github/workflows/*",
]
COUNTED_EVENTS = {"push", "schedule", "workflow_dispatch"}
ZERO_SHA = "0" * 40


def git(*args):
    return subprocess.run(["git", *args], capture_output=True, text=True)


def full_run_file(path):
    for pattern in FULL_RUN_FILES:
        if pattern.endswith("/*"):
            if path.startswith(pattern[:-1]):
                return True
        elif fnmatch.fnmatchcase(path, pattern):
            return True
    return False


def successful_runs(env):
    path = env.get("CI_RANGE_RUNS_FILE")
    if path:
        with open(path) as f:
            return json.load(f)["workflow_runs"]
    api = env.get("GITHUB_API_URL", "https://api.github.com")
    repo = env["GITHUB_REPOSITORY"]
    workflow = env.get("CI_RANGE_WORKFLOW", "ci.yml")
    url = f"{api}/repos/{repo}/actions/workflows/{workflow}/runs?branch=main&status=success&per_page=100"
    request = urllib.request.Request(url, headers={"Accept": "application/vnd.github+json"})
    token = env.get("GITHUB_TOKEN")
    if token:
        request.add_header("Authorization", f"Bearer {token}")
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)["workflow_runs"]


def last_green(runs, env, head):
    """The (sha, run) of the nearest successful main run in head's history."""
    repo = env.get("GITHUB_REPOSITORY")
    own = str(env.get("GITHUB_RUN_ID", ""))
    best = None
    for run in runs:
        if run.get("conclusion") != "success" or run.get("head_branch") != "main":
            continue
        if run.get("event") not in COUNTED_EVENTS or str(run.get("id")) == own:
            continue
        if repo and (run.get("head_repository") or {}).get("full_name", repo) != repo:
            continue
        sha = run.get("head_sha", "")
        if git("cat-file", "-e", f"{sha}^{{commit}}").returncode != 0:
            continue
        if git("merge-base", "--is-ancestor", sha, head).returncode != 0:
            continue
        distance = int(git("rev-list", "--count", f"{sha}..{head}").stdout.strip() or 0)
        if best is None or distance < best[0]:
            best = (distance, sha, run)
    return (best[1], best[2]) if best else (None, None)


def full_run_change(base, head):
    """The first run-everything file changed between two commits, or None; raises
    ValueError when git cannot tell."""
    diff = git("diff", "--name-only", "--no-renames", base, head)
    if diff.returncode != 0:
        raise ValueError(f"git diff {base[:12]}..{head[:12]} failed")
    return next((path for path in diff.stdout.splitlines() if full_run_file(path)), None)


def pull_request(env, head):
    """(base, reason, note) for a pull request, against its merge base with the base branch."""
    base = f"origin/{env.get('GITHUB_BASE_REF') or 'main'}"
    merge_base = git("merge-base", base, head)
    if merge_base.returncode != 0:
        return None, f"no merge base of {base} and the pull request", ""
    try:
        path = full_run_change(merge_base.stdout.strip(), head)
    except ValueError as e:
        return None, str(e), ""
    if path:
        return None, f"the pull request changes {path}, a run-everything file", ""
    return base, None, ""


def push_to_main(env, head):
    """(base, reason, note) for a push to main; reason set means everything."""
    before = ""
    if env.get("GITHUB_EVENT_PATH") and os.path.exists(env["GITHUB_EVENT_PATH"]):
        with open(env["GITHUB_EVENT_PATH"]) as f:
            before = json.load(f).get("before") or ""
    if before == ZERO_SHA:
        return None, "the push has no previous commit (before is all zeros)", ""
    if git("rev-parse", "--is-shallow-repository").stdout.strip() == "true":
        return None, "the clone is shallow, the last tested commit may be missing", ""
    try:
        runs = successful_runs(env)
    except (OSError, urllib.error.URLError, KeyError, ValueError) as e:
        return None, f"could not read the last successful main CI run ({e})", ""
    sha, run = last_green(runs, env, head)
    if sha is None:
        return None, "no successful main CI run whose commit is in this push's history", ""
    note = f"last successful main CI run: [#{run.get('run_number')}]({run.get('html_url')}) ({run.get('event')}) on `{sha[:12]}`"
    if before and before != sha:
        note += f"; the push's own `before` is `{before[:12]}`"
    try:
        path = full_run_change(sha, head)
    except ValueError as e:
        return None, str(e), note
    if path:
        return None, f"the push changes {path}, a run-everything file", note
    return sha, None, note


def decide(env):
    event = env.get("GITHUB_EVENT_NAME", "")
    head = env.get("GITHUB_SHA") or "HEAD"
    if event == "pull_request":
        return pull_request(env, head)
    if event == "workflow_dispatch":
        return None, "manual run (workflow_dispatch)", ""
    if event == "schedule":
        return None, "nightly full run (schedule)", ""
    if event == "push" and env.get("GITHUB_REF") == "refs/heads/main":
        return push_to_main(env, head)
    return None, f"{event or 'unknown event'} on {env.get('GITHUB_REF', '?')}", ""


def append(name, lines):
    path = os.environ.get(name)
    if path:
        with open(path, "a") as f:
            f.write("".join(line + "\n" for line in lines))


def main():
    base, reason, note = decide(os.environ)
    lines = [f"MOON_BASE={base or ''}", f"MOON_CI_ALL={reason or ''}"]
    print("\n".join(lines))
    append("GITHUB_ENV", lines)
    append("GITHUB_OUTPUT", [f"base={base or ''}", f"all={reason or ''}"])
    summary = ["## range", ""]
    summary.append(f"- every task: {reason}" if reason else f"- affected since `{base}`")
    if note:
        summary.append(f"- {note}")
    append("GITHUB_STEP_SUMMARY", summary + [""])
    if note:
        print(note, file=sys.stderr)


if __name__ == "__main__":
    main()
