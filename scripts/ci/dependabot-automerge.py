#!/usr/bin/env python3
"""Merges a Dependabot minor or patch pull request once its CI is green
(.github/workflows/dependabot-automerge.yml, docs/guides/releases.md,
"Dependency updates", NEX-385).

    scripts/ci/dependabot-automerge.py precheck  # is this run a Dependabot pull request at all?
    scripts/ci/dependabot-automerge.py merge     # every check, then the merge

Runs after a `workflow_run` of CI. It never reads the pull request's files:
everything comes from the GitHub API. `precheck` writes `candidate=true|false`
to GITHUB_OUTPUT, so the App token is minted only for a Dependabot pull request.

A pull request is merged (squash, its title as the commit title) only when:

- the CI run was for a pull request and succeeded;
- the pull request is open, by dependabot[bot], from a branch of this
  repository, has no `no-automerge` label, and its head is the run's head;
- every commit is Dependabot's own (signed, as GitHub signs them) or the App's;
- every dependency Dependabot lists is a minor or patch update;
- `mergeable_state` is `clean` (re-read while GitHub has not settled it);
- `ci-ok` is successful on the head, read again right before the merge.

Anything else is a skip: one log line with the reason, exit 0. A major update
also gets one comment per head. When `main` moved during the merge (another
pull request merged at the same moment), everything is checked again and the
merge retried, a few times. An API error, or GitHub refusing the merge for any
reason but a moved head, exits 1.

The update types come from the `updated-dependencies` block Dependabot writes at
the end of its commit message. An indirect dependency (a security update) has no
`update-type` there; its type is worked out from the versions in the message. A
type that cannot be told is never merged.

Environment: GITHUB_EVENT_PATH, GITHUB_REPOSITORY, GITHUB_TOKEN (reads), and for
`merge` APP_TOKEN (the comment and the merge: a merge made with GITHUB_TOKEN
starts no workflow, so nothing would be released) and APP_SLUG.

Tests: scripts/ci/test_dependabot_automerge.py.
"""

from __future__ import annotations

import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from typing import Callable, Optional, Protocol

DEPENDABOT = "dependabot[bot]"
GITHUB_COMMITTER = "web-flow"
OPT_OUT_LABEL = "no-automerge"
CHECK = "ci-ok"
REREADS = 5
BACKOFF_SECONDS = 5
MERGE_ATTEMPTS = 4
BASE_MOVED = "Base branch was modified"
UNSETTLED = ("unknown", "unstable")
MAJOR, MINOR, PATCH, UNKNOWN = "major", "minor", "patch", "unknown"

BLOCK = re.compile(r"^---\nupdated-dependencies:\n(?P<body>.*?)^\.\.\.$", re.MULTILINE | re.DOTALL)
FIELD = re.compile(r"^(?:- |  )(?P<key>[a-z-]+):[ \t]*(?P<value>.*?)[ \t]*$", re.MULTILINE)
FROM_TO = re.compile(
    r"^(?:Updates|Bumps) (?:`(?P<quoted>[^`]+)`|\[(?P<linked>[^\]]+)\]\([^)]*\)|(?P<plain>\S+))"
    r" from (?P<old>\S+) to (?P<new>\S+)", re.MULTILINE)
VERSION = re.compile(r"^v?(\d+(?:\.\d+)*)(?:[-+].*)?$")


class AutomergeError(Exception):
    """The run fails: an API error, or a merge GitHub refused."""


class HeadMoved(Exception):
    """GitHub refused the merge because the head is no longer the checked one."""


class BaseMoved(AutomergeError):
    """GitHub refused the merge because `main` moved meanwhile; worth another try."""


@dataclass(frozen=True)
class Dependency:
    name: str
    old: str
    new: str
    update: str


@dataclass
class Decision:
    merge: bool
    reason: str
    pull: dict = field(default_factory=dict)
    dependencies: list[Dependency] = field(default_factory=list)
    majors: list[str] = field(default_factory=list)


class GitHub(Protocol):
    def pull(self, number: int) -> dict: ...

    def pulls_of(self, sha: str) -> list[dict]: ...

    def commits(self, number: int) -> list[dict]: ...

    def check_runs(self, sha: str, name: str) -> list[dict]: ...

    def comments(self, number: int) -> list[dict]: ...

    def comment(self, number: int, body: str) -> None: ...

    def merge(self, number: int, sha: str, title: str) -> None: ...


def update_between(old: str, new: str) -> str:
    """The update type from two versions; `unknown` unless both are numeric and `new` is higher."""
    a, b = VERSION.match(old), VERSION.match(new)
    if not a or not b:
        return UNKNOWN
    x, y = ([int(p) for p in m.group(1).split(".")] for m in (a, b))
    width = max(len(x), len(y), 3)
    x += [0] * (width - len(x))
    y += [0] * (width - len(y))
    if y <= x:
        return UNKNOWN
    if x[0] != y[0]:
        return MAJOR
    return MINOR if x[1] != y[1] else PATCH


def dependencies_of(message: str) -> list[Dependency]:
    """What a Dependabot commit message says it updates; empty when it has no such block."""
    blocks = list(BLOCK.finditer(message))
    if not blocks:
        return []
    versions: dict[str, list[tuple[str, str]]] = {}
    for m in FROM_TO.finditer(message[:blocks[-1].start()]):
        name = m["quoted"] or m["linked"] or m["plain"]
        versions.setdefault(name, []).append((m["old"].strip("`"), m["new"].rstrip(".").strip("`")))
    out = []
    for entry in re.split(r"^(?=- )", blocks[-1]["body"], flags=re.MULTILINE):
        fields = {m["key"]: m["value"].strip("'\"") for m in FIELD.finditer(entry)}
        if not fields:
            continue
        name = fields.get("dependency-name", "")
        pairs = versions.get(name, [])
        stated = fields.get("update-type")
        if stated is not None:
            update = stated.rpartition("version-update:semver-")[2]
            if update not in (MAJOR, MINOR, PATCH):
                update = UNKNOWN
        else:
            found = {update_between(old, new) for old, new in pairs} or {UNKNOWN}
            update = next(u for u in (MAJOR, UNKNOWN, MINOR, PATCH) if u in found)
        old = ", ".join(dict.fromkeys(o for o, _ in pairs)) or "?"
        new = fields.get("dependency-version") or ", ".join(dict.fromkeys(n for _, n in pairs)) or "?"
        out.append(Dependency(name or "?", old, new, update))
    return out


def login(user: Optional[dict]) -> str:
    return (user or {}).get("login") or ""


def run_problem(run: dict) -> Optional[str]:
    if run.get("event") != "pull_request":
        return f"the CI run's event is {run.get('event')}, not pull_request"
    if run.get("conclusion") != "success":
        return f"the CI run's conclusion is {run.get('conclusion')}"
    return None


def pull_problem(pull: dict, run: dict, repo: str) -> Optional[str]:
    if pull.get("state") != "open":
        return "the pull request is not open"
    if login(pull.get("user")) != DEPENDABOT:
        return f"the author is {login(pull.get('user')) or 'unknown'}, not {DEPENDABOT}"
    head = pull["head"]
    head_repo = (head.get("repo") or {}).get("full_name")
    if head_repo != repo:
        return f"the head is in {head_repo or 'a deleted repository'}, not {repo}"
    if head["sha"] != run["head_sha"]:
        return f"the head is {head['sha']}, but CI ran on {run['head_sha']}"
    if any(label.get("name") == OPT_OUT_LABEL for label in pull.get("labels") or []):
        return f"it has the label {OPT_OUT_LABEL}"
    return None


def commits_problem(commits: list[dict], expected: int, app_bot: str) -> Optional[str]:
    if not commits or len(commits) != expected:
        return f"read {len(commits)} of its {expected} commits"
    for c in commits:
        sha, author, committer = c["sha"][:12], login(c.get("author")), login(c.get("committer"))
        if author not in (DEPENDABOT, app_bot):
            return f"commit {sha} was authored by {author or 'an unknown user'}"
        if committer not in (DEPENDABOT, app_bot, GITHUB_COMMITTER):
            return f"commit {sha} was committed by {committer or 'an unknown user'}"
        if author == DEPENDABOT and not (c["commit"].get("verification") or {}).get("verified"):
            return f"commit {sha} says it is Dependabot's but its signature is not verified"
    return None


def check_problem(checks: list[dict]) -> Optional[str]:
    if not checks:
        return f"{CHECK} has not run on the head"
    for c in checks:
        if c.get("status") != "completed" or c.get("conclusion") != "success":
            return f"{CHECK} on the head is {c.get('conclusion') or c.get('status')}"
    return None


def find_pull(run: dict, gh: GitHub) -> Optional[dict]:
    """The run's pull request: from the event, else the open one whose head is the run's commit."""
    listed = run.get("pull_requests") or []
    if listed:
        return gh.pull(listed[0]["number"])
    for p in gh.pulls_of(run["head_sha"]):
        if p.get("state") == "open" and p["head"]["sha"] == run["head_sha"]:
            return gh.pull(p["number"])
    return None


def precheck(run: dict, repo: str, gh: GitHub) -> Decision:
    """The checks that need no App token."""
    problem = run_problem(run)
    if problem:
        return Decision(False, problem)
    pull = find_pull(run, gh)
    if pull is None:
        return Decision(False, f"no open pull request has the head {run['head_sha']}")
    problem = pull_problem(pull, run, repo)
    return Decision(problem is None, problem or "a Dependabot pull request with green CI", pull)


def decide(run: dict, repo: str, app_bot: str, gh: GitHub, sleep: Callable[[float], None] = time.sleep) -> Decision:
    first = precheck(run, repo, gh)
    if not first.merge:
        return first
    pull = first.pull
    number = pull["number"]

    commits = gh.commits(number)
    problem = commits_problem(commits, pull["commits"], app_bot)
    if problem:
        return Decision(False, problem, pull)

    deps: list[Dependency] = []
    for c in commits:
        if login(c.get("author")) == DEPENDABOT:
            found = dependencies_of(c["commit"]["message"])
            if not found:
                return Decision(False, f"commit {c['sha'][:12]} does not list its updated dependencies", pull)
            deps += found
    if not deps:
        return Decision(False, "no Dependabot commit lists the updated dependencies", pull)
    majors = list(dict.fromkeys(d.name for d in deps if d.update == MAJOR))
    if majors:
        return Decision(False, f"major update of {', '.join(majors)}", pull, deps, majors)
    unknown = [d.name for d in deps if d.update == UNKNOWN]
    if unknown:
        return Decision(False, f"the update type of {', '.join(unknown)} is unknown", pull, deps)

    for attempt in range(REREADS + 1):
        if attempt:
            sleep(BACKOFF_SECONDS)
        pull = gh.pull(number)
        state = pull.get("mergeable_state") or "unknown"
        if state not in UNSETTLED:
            break
    if state != "clean":
        return Decision(False, f"mergeable_state is {state}", pull, deps)

    problem = pull_problem(pull, run, repo) or check_problem(gh.check_runs(run["head_sha"], CHECK))
    return Decision(problem is None, problem or "every check passed", pull, deps)


def comment_major(decision: Decision, gh: GitHub) -> bool:
    """Says once per head why a major update was left alone."""
    number, sha = decision.pull["number"], decision.pull["head"]["sha"]
    marker = f"<!-- dependabot-automerge major {sha} -->"
    if any(marker in (c.get("body") or "") for c in gh.comments(number)):
        return False
    names = ", ".join(f"`{n}`" for n in decision.majors)
    gh.comment(number, f"Not auto-merged: major update of {names}.\n\n{marker}")
    return True


def summary(decision: Decision) -> str:
    pull = decision.pull
    lines = [f"## Merged #{pull['number']}", "", f"[{pull['title']}]({pull['html_url']})", "",
             "| Dependency | From | To | Update |", "|---|---|---|---|"]
    lines += [f"| {d.name} | {d.old} | {d.new} | {d.update} |" for d in decision.dependencies]
    return "\n".join(lines) + "\n"


def run_merge(run: dict, repo: str, app_bot: str, gh: GitHub, write_summary: Callable[[str], None],
              sleep: Callable[[float], None] = time.sleep) -> bool:
    """Decides, then merges or comments; again from the start when `main` moved
    during the merge. Returns whether it merged."""
    for attempt in range(1, MERGE_ATTEMPTS + 1):
        try:
            return merge_once(run, repo, app_bot, gh, write_summary, sleep)
        except BaseMoved:
            if attempt == MERGE_ATTEMPTS:
                raise
            print(f"main moved during the merge; checking again (attempt {attempt + 1} of {MERGE_ATTEMPTS}).")
            sleep(BACKOFF_SECONDS)
    raise AssertionError("unreachable")


def merge_once(run: dict, repo: str, app_bot: str, gh: GitHub, write_summary: Callable[[str], None],
               sleep: Callable[[float], None]) -> bool:
    decision = decide(run, repo, app_bot, gh, sleep)
    name = f"#{decision.pull['number']}" if decision.pull else "this run"
    if not decision.merge:
        print(f"Not merging {name}: {decision.reason}.")
        if decision.majors:
            comment_major(decision, gh)
        return False
    try:
        gh.merge(decision.pull["number"], run["head_sha"], decision.pull["title"])
    except HeadMoved:
        print(f"Not merging {name}: the head moved while it was checked.")
        return False
    print(f"Merged {name} at {run['head_sha']}.")
    write_summary(summary(decision))
    return True


class RestGitHub:
    def __init__(self, repo: str, read_token: str, app_token: str = "", api: str = "https://api.github.com"):
        self.repo, self.read_token, self.app_token, self.api = repo, read_token, app_token, api

    def _call(self, method: str, path: str, token: str, payload: Optional[dict] = None):
        data = json.dumps(payload).encode() if payload is not None else None
        req = urllib.request.Request(
            f"{self.api}/repos/{self.repo}{path}", data=data, method=method,
            headers={"Authorization": f"Bearer {token}", "Accept": "application/vnd.github+json",
                     "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "nexus-dependabot-automerge"})
        with urllib.request.urlopen(req, timeout=60) as resp:
            return json.loads(resp.read())

    def _try(self, method: str, path: str, token: str, payload: Optional[dict] = None):
        try:
            return self._call(method, path, token, payload)
        except urllib.error.HTTPError as e:
            raise AutomergeError(f"GitHub {method} {path} answered {e.code}: {e.read()[:500]!r}") from e
        except OSError as e:
            raise AutomergeError(f"GitHub {method} {path} failed: {e}") from e

    def _pages(self, path: str) -> list[dict]:
        out: list[dict] = []
        page = 1
        while True:
            batch = self._try("GET", f"{path}?per_page=100&page={page}", self.read_token)
            out += batch
            if len(batch) < 100:
                return out
            page += 1

    def pull(self, number: int) -> dict:
        return self._try("GET", f"/pulls/{number}", self.read_token)

    def pulls_of(self, sha: str) -> list[dict]:
        return self._pages(f"/commits/{sha}/pulls")

    def commits(self, number: int) -> list[dict]:
        return self._pages(f"/pulls/{number}/commits")

    def check_runs(self, sha: str, name: str) -> list[dict]:
        path = f"/commits/{sha}/check-runs?check_name={name}&filter=latest&per_page=100"
        return self._try("GET", path, self.read_token)["check_runs"]

    def comments(self, number: int) -> list[dict]:
        return self._pages(f"/issues/{number}/comments")

    def comment(self, number: int, body: str) -> None:
        self._try("POST", f"/issues/{number}/comments", self.app_token, {"body": body})

    def merge(self, number: int, sha: str, title: str) -> None:
        payload = {"merge_method": "squash", "sha": sha, "commit_title": title}
        try:
            self._call("PUT", f"/pulls/{number}/merge", self.app_token, payload)
        except urllib.error.HTTPError as e:
            if e.code == 409:
                raise HeadMoved() from e
            answer = e.read()[:500].decode(errors="replace")
            error = BaseMoved if e.code == 405 and BASE_MOVED in answer else AutomergeError
            raise error(f"GitHub refused to merge #{number} ({e.code}): {answer}") from e
        except OSError as e:
            raise AutomergeError(f"merging #{number} failed: {e}") from e


def append(variable: str, text: str) -> None:
    path = os.environ.get(variable)
    if path:
        with open(path, "a", encoding="utf-8") as f:
            f.write(text)


def main(argv: list[str]) -> int:
    if argv not in (["precheck"], ["merge"]):
        print("usage: dependabot-automerge.py precheck|merge", file=sys.stderr)
        return 2
    env = os.environ
    repo = env["GITHUB_REPOSITORY"]
    with open(env["GITHUB_EVENT_PATH"], encoding="utf-8") as f:
        run = json.load(f)["workflow_run"]
    gh = RestGitHub(repo, env["GITHUB_TOKEN"], env.get("APP_TOKEN", ""))
    try:
        if argv == ["precheck"]:
            decision = precheck(run, repo, gh)
            print(f"{'Candidate' if decision.merge else 'Not merging'}: {decision.reason}.")
            append("GITHUB_OUTPUT", f"candidate={'true' if decision.merge else 'false'}\n")
        else:
            run_merge(run, repo, f"{env['APP_SLUG']}[bot]", gh, lambda s: append("GITHUB_STEP_SUMMARY", s))
    except AutomergeError as e:
        print(f"::error::{e}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
