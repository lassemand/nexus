#!/usr/bin/env python3
"""Merges a minor or patch update once its CI is green: Dependabot's pull
requests, and the moon and Claude Code ones of the update App
(.github/workflows/dependabot-automerge.yml, docs/guides/releases.md,
"Dependency updates", NEX-385, NEX-389).

    scripts/ci/dependabot-automerge.py precheck  # is this run such a pull request at all?
    scripts/ci/dependabot-automerge.py merge     # every check, then the merge
    scripts/ci/dependabot-automerge.py repair    # Cargo.lock of every open Dependabot pull request

`precheck` and `merge` run after a `workflow_run` of CI, `repair` after a push to
`main` that changes `Cargo.lock`. Everything comes from the GitHub API, except the
merge of a `Cargo.lock`, which is tried with git and cargo, in a container
(dependabot-automerge-lock.py). `precheck` writes `candidate=true|false`
to GITHUB_OUTPUT, so the App token is minted only for an update's pull request.

A Dependabot pull request is merged (squash, its title as the commit title) only when:

- the CI run was for a pull request and succeeded;
- the pull request is open, by dependabot[bot], from a branch of this
  repository, has no `no-automerge` label, and its head is the run's head;
- every commit is Dependabot's own (signed, as GitHub signs them) or the App's;
- every dependency Dependabot lists is a minor or patch update;
- `mergeable_state` is `clean` (re-read while GitHub has not settled it);
- merged into `main` as it is now, its `Cargo.lock` is what cargo wants. If not,
  a merge of `main` with the corrected file is pushed to it instead, and the CI run
  of that commit leads here again (NEX-414);
- `ci-ok` is successful on the head, read again right before the merge.

A pull request of the update App (claude-code-update.py) has no such commit
message. The rules on the run, the head, the label, `mergeable_state` and
`ci-ok` are the same, and besides:

- the author is the App's bot, its login read from the App (APP_SLUG), never
  written here; `precheck`, before the token, takes any bot on such a branch;
- the branch is `chore/moon-<x.y.z>` or `chore/claude-code-<x.y.z>`;
- every commit is authored and committed by that bot. The App's commits are
  not signed, so this alone proves nothing, and therefore:
- the changed files are exactly the ones that pin the tool, and each is the
  file at the merge base with only the version replaced by the branch's;
- that version is a minor or patch update of the one at the merge base;
- for Claude Code, the check `image smoke` succeeded on the head.

Anything else is a skip: one log line with the reason, exit 0. A major update
whose `ci-ok` is successful also gets one comment per head, and one by Dependabot
the label `review` right after it, `no-automerge` or not: conductor answers the
label with a dependency review (conductor chart README, "Dependency reviews",
NEX-395) and reads what is updated from the comment. When `main` moved during the merge (another
pull request merged at the same moment), everything is checked again and the
merge retried, a few times. An API error, or GitHub refusing the merge for any
reason but a moved head, exits 1.

The update types come from the `updated-dependencies` block Dependabot writes at
the end of its commit message. An indirect dependency (a security update) has no
`update-type` there; its type is worked out from the versions in the message. A
type that cannot be told is never merged.

Environment: GITHUB_EVENT_PATH, GITHUB_REPOSITORY, GITHUB_TOKEN (reads), and for
`merge` and `repair` PUSH_TOKEN (the corrected `Cargo.lock`) and APP_BOT_ID (the
App's user id, for the commit's author), and for
`merge` APP_TOKEN (the comment, the label and the merge: a merge made with GITHUB_TOKEN
starts no workflow, so nothing would be released) and APP_SLUG (from the action
that mints the token, which reads it from the App; `repair` needs it too).

Tests: scripts/ci/test_dependabot_automerge.py.
"""

from __future__ import annotations

import base64
import importlib.util
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, Optional, Protocol



def load(name: str, file: str):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(file))
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


updates = load("claude_code_update", "claude-code-update.py")
locks = load("dependabot_automerge_lock", "dependabot-automerge-lock.py")

DEPENDABOT = "dependabot[bot]"
GITHUB_COMMITTER = "web-flow"
OPT_OUT_LABEL = "no-automerge"
REVIEW_LABEL = "review"
CHECK = "ci-ok"
SMOKE_CHECK = "image smoke"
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


@dataclass(frozen=True)
class Tool:
    """What the update App bumps: its branch, the files that pin it, the line that does."""

    name: str
    branch_prefix: str
    files: tuple[str, ...]
    pin: re.Pattern
    checks: tuple[str, ...] = ()


TOOLS = (
    Tool("moon", updates.MOON_BRANCH_PREFIX, (updates.PROTOTOOLS,), updates.MOON_LINE),
    Tool("Claude Code", updates.BRANCH_PREFIX, updates.DOCKERFILES, updates.ARG_LINE, (SMOKE_CHECK,)),
)


@dataclass
class Decision:
    merge: bool
    reason: str
    pull: dict = field(default_factory=dict)
    dependencies: list[Dependency] = field(default_factory=list)
    majors: list[str] = field(default_factory=list)


class Locks(Protocol):
    """dependabot-automerge-lock.py's `LockKeeper`."""

    def main(self) -> str: ...

    def check(self, head: str): ...

    def push(self, merge, branch: str) -> str: ...


class GitHub(Protocol):
    def open_pulls(self) -> list[dict]: ...

    def pull(self, number: int) -> dict: ...

    def pulls_of(self, sha: str) -> list[dict]: ...

    def commits(self, number: int) -> list[dict]: ...

    def check_runs(self, sha: str, name: str) -> list[dict]: ...

    def compare(self, base: str, head: str) -> dict: ...

    def file(self, path: str, ref: str) -> str: ...

    def comments(self, number: int) -> list[dict]: ...

    def comment(self, number: int, body: str) -> int: ...

    def delete_comment(self, comment: int) -> None: ...

    def add_label(self, number: int, label: str) -> None: ...

    def remove_label(self, number: int, label: str) -> None: ...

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


def tool_of(pull: dict) -> Optional[Tool]:
    branch = pull["head"].get("ref") or ""
    return next((t for t in TOOLS if branch.startswith(t.branch_prefix)), None)


def author_problem(pull: dict, app_bot: Optional[str]) -> Optional[str]:
    """`app_bot` is None before the App token exists: any bot may then be the App's."""
    author = login(pull.get("user"))
    if author == DEPENDABOT:
        return None
    is_app = author == app_bot if app_bot else author.endswith("[bot]")
    if not is_app:
        return f"the author is {author or 'unknown'}, not {DEPENDABOT}{f' or {app_bot}' if app_bot else ''}"
    if tool_of(pull) is None:
        return f"the author is {author}, but the branch {pull['head'].get('ref')} is not one of the update App's"
    return None


def pull_problem(pull: dict, run: dict, repo: str, app_bot: Optional[str] = None) -> Optional[str]:
    if pull.get("state") != "open":
        return "the pull request is not open"
    problem = author_problem(pull, app_bot)
    if problem:
        return problem
    head = pull["head"]
    head_repo = (head.get("repo") or {}).get("full_name")
    if head_repo != repo:
        return f"the head is in {head_repo or 'a deleted repository'}, not {repo}"
    if head["sha"] != run["head_sha"]:
        return f"the head is {head['sha']}, but CI ran on {run['head_sha']}"
    return None


def has_label(pull: dict, name: str) -> bool:
    return any((label.get("name") or "").lower() == name for label in pull.get("labels") or [])


def opt_out_problem(pull: dict) -> Optional[str]:
    return f"it has the label {OPT_OUT_LABEL}" if has_label(pull, OPT_OUT_LABEL) else None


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


def app_commits_problem(commits: list[dict], expected: int, app_bot: str) -> Optional[str]:
    """The App pushes plain commits: it is both author and committer, on every one."""
    if not commits or len(commits) != expected:
        return f"read {len(commits)} of its {expected} commits"
    for c in commits:
        for role, did in (("author", "authored"), ("committer", "committed")):
            who = login(c.get(role))
            if who != app_bot:
                return f"commit {c['sha'][:12]} was {did} by {who or 'an unknown user'}, not {app_bot}"
    return None


def check_problem(checks: list[dict], name: str = CHECK) -> Optional[str]:
    """Every run of the check must have succeeded. A skipped one counts only when no
    other exists: a manual CI run on the same head skips `image smoke`."""
    if not checks:
        return f"{name} has not run on the head"
    ran = [c for c in checks if c.get("conclusion") != "skipped"]
    for c in ran or checks:
        if c.get("status") != "completed" or c.get("conclusion") != "success":
            return f"{name} on the head is {c.get('conclusion') or c.get('status')}"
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
    """The checks that need no App token. A Dependabot pull request that opted out of
    the merge is still a candidate: a major update in it is reviewed."""
    problem = run_problem(run)
    if problem:
        return Decision(False, problem)
    pull = find_pull(run, gh)
    if pull is None:
        return Decision(False, f"no open pull request has the head {run['head_sha']}")
    problem = pull_problem(pull, run, repo)
    if login(pull.get("user")) != DEPENDABOT:
        problem = problem or opt_out_problem(pull)
    return Decision(problem is None, problem or "an update's pull request with green CI", pull)


def app_update(pull: dict, tool: Tool, gh: GitHub) -> tuple[Optional[Dependency], Optional[str]]:
    """What the App's pull request updates, or why it is not the plain bump its branch names."""
    branch = pull["head"]["ref"]
    new = updates.version_of_branch(branch, tool.branch_prefix)
    if new is None or branch != f"{tool.branch_prefix}{new}":
        return None, f"the branch {branch} names no x.y.z version"
    compared = gh.compare(pull["base"]["ref"], pull["head"]["sha"])
    changed = compared.get("files") or []
    others = [f["filename"] for f in changed if f["filename"] not in tool.files or f.get("status") != "modified"]
    if others:
        return None, f"it changes more than the {tool.name} pin: {', '.join(others)}"
    if len(changed) != len(tool.files):
        return None, f"it changes {len(changed)} of the {len(tool.files)} files that pin {tool.name}"

    pinned = set()
    for path in tool.files:
        before = gh.file(path, compared["merge_base_commit"]["sha"])
        after = gh.file(path, pull["head"]["sha"])
        old_pins, new_pins = tool.pin.findall(before), tool.pin.findall(after)
        if len(old_pins) != 1 or new_pins != [str(new)]:
            return None, f"{path} pins {', '.join(new_pins) or 'nothing'}, but the branch says {new}"
        at = tool.pin.search(before)
        assert at is not None
        if after != before[:at.start("version")] + str(new) + before[at.end("version"):]:
            return None, f"it changes more in {path} than the version"
        pinned.add(old_pins[0])
    if len(pinned) != 1:
        return None, f"{tool.name} was pinned to different versions: {', '.join(sorted(pinned))}"
    old = pinned.pop()
    if updates.Version.parse(old) is None:
        return None, f"the pinned {tool.name} {old} is not an x.y.z version"
    update = update_between(old, str(new))
    if update == UNKNOWN:
        return None, f"{tool.name} {old} to {new} is not an update"
    return Dependency(tool.name, old, str(new), update), None


def decide(run: dict, repo: str, app_bot: str, gh: GitHub, sleep: Callable[[float], None] = time.sleep) -> Decision:
    first = precheck(run, repo, gh)
    if not first.merge:
        return first
    pull = first.pull
    number = pull["number"]

    problem = author_problem(pull, app_bot)
    if problem:
        return Decision(False, problem, pull)
    tool = tool_of(pull) if login(pull.get("user")) == app_bot else None
    commits = gh.commits(number)
    problem = (app_commits_problem if tool else commits_problem)(commits, pull["commits"], app_bot)
    if problem:
        return Decision(False, problem, pull)

    deps: list[Dependency] = []
    if tool:
        update, problem = app_update(pull, tool, gh)
        if update is None:
            return Decision(False, problem or "", pull)
        deps.append(update)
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
        reason = f"major update of {', '.join(majors)}"
        problem = check_problem(gh.check_runs(run["head_sha"], CHECK))
        if problem:
            return Decision(False, f"{reason}, and {problem}", pull, deps)
        return Decision(False, reason, pull, deps, majors)
    problem = opt_out_problem(pull)
    if problem:
        return Decision(False, problem, pull, deps)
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

    problem = pull_problem(pull, run, repo, app_bot) or opt_out_problem(pull)
    for name in (CHECK, *(tool.checks if tool else ())):
        problem = problem or check_problem(gh.check_runs(run["head_sha"], name), name)
    return Decision(problem is None, problem or "every check passed", pull, deps)


def updates_marker(dependencies: list[Dependency]) -> str:
    """The updates for conductor, which never works them out itself: hex, so that no
    name can end the HTML comment."""
    updates = [{"name": d.name, "old": d.old, "new": d.new, "update": d.update} for d in dependencies]
    return f"<!-- dependabot-automerge updates {json.dumps(updates).encode().hex()} -->"


def comment_major(decision: Decision, gh: GitHub) -> bool:
    """Says once per head why a major update was left alone, and asks for its review."""
    number, sha = decision.pull["number"], decision.pull["head"]["sha"]
    marker = f"<!-- dependabot-automerge major {sha} -->"
    if any(marker in (c.get("body") or "") for c in gh.comments(number)):
        return False
    names = ", ".join(f"`{n}`" for n in decision.majors)
    comment = gh.comment(number, f"Not auto-merged: major update of {names}.\n\n{marker}\n"
                                 f"{updates_marker(decision.dependencies)}")
    if login(decision.pull.get("user")) == DEPENDABOT:
        try:
            ask_for_review(decision.pull, gh)
        except AutomergeError:
            gh.delete_comment(comment)
            raise
    return True


def ask_for_review(pull: dict, gh: GitHub) -> None:
    """GitHub sends no event for a label that is already there, so one left from an
    earlier head is taken off first."""
    if has_label(pull, REVIEW_LABEL):
        gh.remove_label(pull["number"], REVIEW_LABEL)
    gh.add_label(pull["number"], REVIEW_LABEL)


def summary(decision: Decision) -> str:
    pull = decision.pull
    lines = [f"## Merged #{pull['number']}", "", f"[{pull['title']}]({pull['html_url']})", "",
             "| Dependency | From | To | Update |", "|---|---|---|---|"]
    lines += [f"| {d.name} | {d.old} | {d.new} | {d.update} |" for d in decision.dependencies]
    return "\n".join(lines) + "\n"


def repair(pull: dict, merge, lock: Locks) -> str:
    """Pushes the corrected `Cargo.lock` to the pull request; returns what happened."""
    try:
        commit = lock.push(merge, pull["head"]["ref"])
    except locks.BranchMoved:
        return "the head moved while its Cargo.lock was corrected"
    return f"with main its Cargo.lock would be out of date; pushed the corrected one as {commit[:12]}"


def repair_open(repo: str, app_bot: str, gh: GitHub, lock: Locks) -> bool:
    """Corrects every open Dependabot pull request that `main` made stale, so that one
    merged by hand is right too. Returns whether all of them could be checked."""
    complete = True
    for pull in gh.open_pulls():
        number, head = pull["number"], pull["head"]
        if login(pull.get("user")) != DEPENDABOT or (head.get("repo") or {}).get("full_name") != repo:
            continue
        try:
            problem = commits_problem(gh.commits(number), gh.pull(number)["commits"], app_bot)
            if problem is None:
                merge = lock.check(head["sha"])
                if merge.state is locks.State.STALE:
                    problem = repair(pull, merge, lock)
                elif merge.state is locks.State.CONFLICT:
                    problem = "it conflicts with main; Dependabot rebases it"
            print(f"#{number}: {problem or 'its Cargo.lock is fine with main'}.")
        except (AutomergeError, locks.LockError) as e:
            complete = False
            print(f"::error::#{number}: {e}")
    return complete


def run_merge(run: dict, repo: str, app_bot: str, gh: GitHub, lock: Locks, write_summary: Callable[[str], None],
              sleep: Callable[[float], None] = time.sleep) -> bool:
    """Decides, then merges or comments; again from the start when `main` moved
    during the merge. Returns whether it merged."""
    for attempt in range(1, MERGE_ATTEMPTS + 1):
        try:
            return merge_once(run, repo, app_bot, gh, lock, write_summary, sleep)
        except BaseMoved:
            if attempt == MERGE_ATTEMPTS:
                raise
            print(f"main moved during the merge; checking again (attempt {attempt + 1} of {MERGE_ATTEMPTS}).")
            sleep(BACKOFF_SECONDS)
    raise AssertionError("unreachable")


def merge_once(run: dict, repo: str, app_bot: str, gh: GitHub, lock: Locks, write_summary: Callable[[str], None],
               sleep: Callable[[float], None]) -> bool:
    decision = decide(run, repo, app_bot, gh, sleep)
    name = f"#{decision.pull['number']}" if decision.pull else "this run"
    if not decision.merge:
        print(f"Not merging {name}: {decision.reason}.")
        if decision.majors:
            comment_major(decision, gh)
        return False
    merge = lock.check(run["head_sha"])
    if merge.state is locks.State.STALE:
        print(f"Not merging {name}: {repair(decision.pull, merge, lock)}.")
        return False
    if merge.state is locks.State.CONFLICT:
        print(f"Not merging {name}: it conflicts with main.")
        return False
    if lock.main() != merge.main:
        raise BaseMoved(f"main moved while {name} was checked")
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
            return json.loads(resp.read() or b"null")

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

    def open_pulls(self) -> list[dict]:
        return self._pages("/pulls")

    def pull(self, number: int) -> dict:
        return self._try("GET", f"/pulls/{number}", self.read_token)

    def pulls_of(self, sha: str) -> list[dict]:
        return self._pages(f"/commits/{sha}/pulls")

    def commits(self, number: int) -> list[dict]:
        return self._pages(f"/pulls/{number}/commits")

    def check_runs(self, sha: str, name: str) -> list[dict]:
        path = f"/commits/{sha}/check-runs?check_name={urllib.parse.quote(name)}&filter=latest&per_page=100"
        return self._try("GET", path, self.read_token)["check_runs"]

    def compare(self, base: str, head: str) -> dict:
        return self._try("GET", f"/compare/{base}...{head}", self.read_token)

    def file(self, path: str, ref: str) -> str:
        answer = self._try("GET", f"/contents/{path}?ref={ref}", self.read_token)
        return base64.b64decode(answer["content"]).decode()

    def comments(self, number: int) -> list[dict]:
        return self._pages(f"/issues/{number}/comments")

    def comment(self, number: int, body: str) -> int:
        return self._try("POST", f"/issues/{number}/comments", self.app_token, {"body": body})["id"]

    def delete_comment(self, comment: int) -> None:
        self._try("DELETE", f"/issues/comments/{comment}", self.app_token)

    def add_label(self, number: int, label: str) -> None:
        self._try("POST", f"/issues/{number}/labels", self.app_token, {"labels": [label]})

    def remove_label(self, number: int, label: str) -> None:
        try:
            self._call("DELETE", f"/issues/{number}/labels/{urllib.parse.quote(label)}", self.app_token)
        except urllib.error.HTTPError as e:
            if e.code != 404:
                raise AutomergeError(f"GitHub refused to remove the label {label} from #{number}: {e.code}") from e
        except OSError as e:
            raise AutomergeError(f"removing the label {label} from #{number} failed: {e}") from e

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
    if argv not in (["precheck"], ["merge"], ["repair"]):
        print("usage: dependabot-automerge.py precheck|merge|repair", file=sys.stderr)
        return 2
    env = os.environ
    repo = env["GITHUB_REPOSITORY"]
    gh = RestGitHub(repo, env["GITHUB_TOKEN"], env.get("APP_TOKEN", ""))
    app_bot = f"{env.get('APP_SLUG', '')}[bot]"
    lock = locks.LockKeeper(f"https://github.com/{repo}.git", env["GITHUB_TOKEN"], env.get("PUSH_TOKEN", ""),
                            app_bot, env.get("APP_BOT_ID", ""))
    try:
        if argv == ["repair"]:
            return 0 if repair_open(repo, app_bot, gh, lock) else 1
        with open(env["GITHUB_EVENT_PATH"], encoding="utf-8") as f:
            run = json.load(f)["workflow_run"]
        if argv == ["precheck"]:
            decision = precheck(run, repo, gh)
            print(f"{'Candidate' if decision.merge else 'Not merging'}: {decision.reason}.")
            append("GITHUB_OUTPUT", f"candidate={'true' if decision.merge else 'false'}\n")
        else:
            run_merge(run, repo, app_bot, gh, lock, lambda s: append("GITHUB_STEP_SUMMARY", s))
    except (AutomergeError, locks.LockError) as e:
        print(f"::error::{e}")
        return 1
    finally:
        lock.close()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
