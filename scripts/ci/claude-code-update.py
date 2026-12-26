#!/usr/bin/env python3
"""Opens a pull request that bumps the pinned Claude Code when a newer version
is on the `stable` channel (.github/workflows/claude-code-update.yml, NEX-370).

    scripts/ci/claude-code-update.py            # what the workflow runs
    scripts/ci/claude-code-update.py --dry-run  # decide and print, change nothing

Steps:

1. Reads `ARG CLAUDE_CODE_VERSION=` from infra/Dockerfile.conductor and
   infra/Dockerfile.analyst-prep. They must agree; otherwise it fails before
   anything else.
2. Reads the `stable` channel. If that version is not newer than the pinned one
   (compared as x.y.z numbers, never as strings), it does nothing: it never
   lowers a version that was raised by hand to a `latest` release.
3. If a pull request from the branch `chore/claude-code-<version>` is open,
   or the branch exists and ever had one (closed or merged), it does nothing:
   one pull request per version. A branch that never had one (the push
   worked, opening the pull request did not) gets its pull request now.
4. Checks that `<version>/manifest.json` has a checksum for linux-arm64 and
   linux-x64, the platforms both Dockerfiles download; otherwise it fails and
   opens nothing.
5. Writes the version into both Dockerfiles, commits on the branch, pushes,
   and opens `chore(claude-code): bump Claude Code to <version>` with the
   versions in between (from the changelog on GitHub) in the body.
6. Closes every older open bump pull request with a comment pointing at the
   new one.

Environment: GITHUB_TOKEN (a GitHub App installation token, so CI runs on the
pull request; a pull request opened with the workflow's own GITHUB_TOKEN starts
no `pull_request` workflow) and GITHUB_REPOSITORY (`owner/name`). Not needed
with --dry-run.

Tests: scripts/ci/test_claude_code_update.py, with fakes for the network, git
and GitHub.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Optional, Protocol

RELEASES = "https://downloads.claude.ai/claude-code-releases"
STABLE_URL = f"{RELEASES}/stable"
CHANGELOG_RAW = "https://raw.githubusercontent.com/anthropics/claude-code/main/CHANGELOG.md"
CHANGELOG_PAGE = "https://code.claude.com/docs/en/changelog"
DOCKERFILES = ("infra/Dockerfile.conductor", "infra/Dockerfile.analyst-prep")
PLATFORMS = ("linux-arm64", "linux-x64")
BRANCH_PREFIX = "chore/claude-code-"
ARG_LINE = re.compile(r"^ARG CLAUDE_CODE_VERSION=(?P<version>\S*)[ \t]*$", re.MULTILINE)
VERSION = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")
CHANGELOG_HEADING = re.compile(r"^##\s+(\d+\.\d+\.\d+)\s*$", re.MULTILINE)


class UpdateError(Exception):
    """A reason to stop with a failure and open nothing."""


@dataclass(frozen=True, order=True)
class Version:
    """A Claude Code version, `x.y.z`, ordered by its numbers."""

    major: int
    minor: int
    patch: int

    @classmethod
    def parse(cls, text: str) -> Optional["Version"]:
        m = VERSION.match(text.strip())
        if not m:
            return None
        return cls(int(m.group(1)), int(m.group(2)), int(m.group(3)))

    def __str__(self) -> str:
        return f"{self.major}.{self.minor}.{self.patch}"


def branch_for(version: Version) -> str:
    return f"{BRANCH_PREFIX}{version}"


def version_of_branch(branch: str) -> Optional[Version]:
    if not branch.startswith(BRANCH_PREFIX):
        return None
    return Version.parse(branch[len(BRANCH_PREFIX):])


class Http(Protocol):
    def get(self, url: str) -> Optional[str]:
        """The body of a 200 answer, None for a 404; raises on anything else."""


class Git(Protocol):
    def remote_branch_exists(self, branch: str) -> bool: ...

    def commit_and_push(self, branch: str, paths: list[str], message: str) -> None: ...


@dataclass
class OpenPull:
    number: int
    branch: str
    url: str


class GitHub(Protocol):
    def open_pulls(self) -> list[OpenPull]: ...

    def has_pull(self, branch: str) -> bool:
        """Whether any pull request, open, closed or merged, came from `branch`."""

    def create_pull(self, branch: str, title: str, body: str) -> OpenPull: ...

    def close_pull(self, number: int, comment: str) -> None: ...


def pinned_version(root: Path) -> Version:
    """The version both Dockerfiles pin; fails when one lacks it or they differ."""
    found = {}
    for rel in DOCKERFILES:
        path = root / rel
        try:
            text = path.read_text()
        except OSError as e:
            raise UpdateError(f"cannot read {rel}: {e}") from e
        lines = ARG_LINE.findall(text)
        if len(lines) != 1:
            raise UpdateError(f"{rel} has {len(lines)} `ARG CLAUDE_CODE_VERSION=<x.y.z>` lines, expected 1")
        version = Version.parse(lines[0])
        if version is None:
            raise UpdateError(f"{rel} pins {lines[0]!r}, not an x.y.z version")
        found[rel] = version
    if len(set(found.values())) != 1:
        pins = ", ".join(f"{rel} {v}" for rel, v in found.items())
        raise UpdateError(f"the Dockerfiles pin different Claude Code versions ({pins}); make them equal first")
    return next(iter(found.values()))


def write_version(root: Path, version: Version) -> list[str]:
    """Sets the pinned version in both Dockerfiles; returns their paths."""
    for rel in DOCKERFILES:
        path = root / rel
        text = path.read_text()
        new, n = ARG_LINE.subn(f"ARG CLAUDE_CODE_VERSION={version}", text)
        if n != 1:
            raise UpdateError(f"{rel}: expected one `ARG CLAUDE_CODE_VERSION=` line, found {n}")
        path.write_text(new)
    return list(DOCKERFILES)


def stable_version(http: Http) -> Version:
    body = http.get(STABLE_URL)
    if body is None:
        raise UpdateError(f"{STABLE_URL} answered 404")
    version = Version.parse(body)
    if version is None:
        raise UpdateError(f"{STABLE_URL} answered {body.strip()[:80]!r}, not an x.y.z version")
    return version


def check_manifest(http: Http, version: Version) -> None:
    """Fails unless the release has a checksum for every platform the images use."""
    url = f"{RELEASES}/{version}/manifest.json"
    body = http.get(url)
    if body is None:
        raise UpdateError(f"{url} answered 404")
    try:
        platforms = json.loads(body).get("platforms") or {}
    except (ValueError, AttributeError) as e:
        raise UpdateError(f"{url} is not a manifest: {e}") from e
    missing = [p for p in PLATFORMS if not str((platforms.get(p) or {}).get("checksum") or "").strip()]
    if missing:
        raise UpdateError(f"{url} has no checksum for {', '.join(missing)}; not bumping to {version}")


def versions_between(http: Http, old: Version, new: Version) -> Optional[list[Version]]:
    """The versions after `old` up to `new` in the changelog, newest first; None
    when the changelog cannot be read (the body then says so)."""
    try:
        body = http.get(CHANGELOG_RAW)
    except Exception:  # noqa: BLE001 - the list is a convenience, never a reason to fail
        return None
    if body is None:
        return None
    found = {v for v in (Version.parse(h) for h in CHANGELOG_HEADING.findall(body)) if v and old < v <= new}
    return sorted(found, reverse=True)


def pull_body(old: Version, new: Version, between: Optional[list[Version]]) -> str:
    if between is None:
        listed = f"The changelog could not be read; check every version after {old} up to {new} by hand."
    elif not between:
        listed = f"The changelog lists no version after {old} up to {new}; check it by hand."
    else:
        listed = "\n".join(f"- {v}" for v in between)
    return f"""## Summary
Raises the pinned Claude Code from {old} to {new}, the version on the `stable` channel, in
`infra/Dockerfile.conductor` and `infra/Dockerfile.analyst-prep`. Opened by
`.github/workflows/claude-code-update.yml`; the release has a checksum for {" and ".join(PLATFORMS)}.

Merging releases `nexus-conductor` and `nexus-analyst-prep` (patch).

## Versions in between
[Changelog]({CHANGELOG_PAGE}), the entries after {old} up to {new}:

{listed}

## Review
Read every entry above, as in NEX-369, and check what we use: the conductor hooks (`Stop`, lost
turns), `--resume` and session ids, `--model`/`--agent`/`--permission-mode dontAsk`/`--max-turns`/
`--max-budget-usd`/`--no-session-persistence`/`--allowedTools`, the `-p` stream-json fields
`verdict/prep/common.sh` reads (turns, tokens, model, the rate-limit fields), the reviewer settings
keys, the agent frontmatter, the MCP config and `CLAUDE_CODE_OAUTH_TOKEN`. Adapt any breaking
change on this branch, then merge by hand (`docs/guides/releases.md`, "Dependency updates").

## Database changes
None

## Events
None

## Testing
CI. The image builds run on release.
"""


@dataclass
class Outcome:
    action: str
    message: str
    pull: Optional[OpenPull] = None


def run(root: Path, http: Http, git: Git, github: GitHub, dry_run: bool = False) -> Outcome:
    pinned = pinned_version(root)
    stable = stable_version(http)
    if stable <= pinned:
        return Outcome("none", f"stable {stable} is not newer than the pinned {pinned}; nothing to do")

    branch = branch_for(stable)
    pulls = github.open_pulls()
    if any(p.branch == branch for p in pulls):
        return Outcome("exists", f"a pull request from {branch} is open; nothing to do")
    orphan = git.remote_branch_exists(branch)
    if orphan and github.has_pull(branch):
        return Outcome("exists", f"{branch} already had a pull request; nothing to do")

    check_manifest(http, stable)
    if dry_run:
        verb = "open the missing pull request for" if orphan else f"bump {pinned} -> {stable} on"
        return Outcome("dry-run", f"would {verb} {branch}")

    between = versions_between(http, pinned, stable)
    title = f"chore(claude-code): bump Claude Code to {stable}"
    if not orphan:
        paths = write_version(root, stable)
        git.commit_and_push(branch, paths, title)
    pull = github.create_pull(branch, title, pull_body(pinned, stable, between))

    for old in pulls:
        v = version_of_branch(old.branch)
        if v is not None and v < stable:
            github.close_pull(old.number, f"Superseded by #{pull.number} (Claude Code {stable}).")
    note = f" for the existing branch {branch}, which had none" if orphan else ""
    return Outcome("opened", f"opened {pull.url}{note}", pull)


class UrllibHttp:
    def get(self, url: str) -> Optional[str]:
        req = urllib.request.Request(url, headers={"User-Agent": "nexus-claude-code-update"})
        try:
            with urllib.request.urlopen(req, timeout=60) as resp:
                return resp.read().decode()
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return None
            raise UpdateError(f"{url} answered {e.code}") from e


class CliGit:
    def __init__(self, root: Path):
        self.root = root

    def _git(self, *args: str) -> str:
        return subprocess.run(["git", *args], cwd=self.root, check=True, capture_output=True, text=True).stdout

    def remote_branch_exists(self, branch: str) -> bool:
        return bool(self._git("ls-remote", "--heads", "origin", f"refs/heads/{branch}").strip())

    def commit_and_push(self, branch: str, paths: list[str], message: str) -> None:
        self._git("switch", "-c", branch)
        self._git("add", "--", *paths)
        self._git("commit", "-m", message)
        self._git("push", "-u", "origin", branch)


class RestGitHub:
    def __init__(self, repo: str, token: str, base: str = "main", api: str = "https://api.github.com"):
        self.repo, self.token, self.base, self.api = repo, token, base, api

    def _call(self, method: str, path: str, payload: Optional[dict] = None) -> object:
        data = json.dumps(payload).encode() if payload is not None else None
        req = urllib.request.Request(
            f"{self.api}/repos/{self.repo}{path}", data=data, method=method,
            headers={"Authorization": f"Bearer {self.token}", "Accept": "application/vnd.github+json",
                     "X-GitHub-Api-Version": "2022-11-28", "User-Agent": "nexus-claude-code-update"})
        try:
            with urllib.request.urlopen(req, timeout=60) as resp:
                body = resp.read()
        except urllib.error.HTTPError as e:
            raise UpdateError(f"GitHub {method} {path} answered {e.code}: {e.read()[:300]!r}") from e
        return json.loads(body) if body else None

    def open_pulls(self) -> list[OpenPull]:
        owner = self.repo.split("/")[0]
        pulls = []
        page = 1
        while True:
            batch = self._call("GET", f"/pulls?state=open&base={self.base}&per_page=100&page={page}")
            assert isinstance(batch, list)
            for p in batch:
                head = p.get("head") or {}
                if head.get("label", "").startswith(f"{owner}:{BRANCH_PREFIX}"):
                    pulls.append(OpenPull(p["number"], head["ref"], p["html_url"]))
            if len(batch) < 100:
                return pulls
            page += 1

    def has_pull(self, branch: str) -> bool:
        owner = self.repo.split("/")[0]
        found = self._call("GET", f"/pulls?state=all&head={owner}:{branch}&per_page=1")
        return bool(found)

    def create_pull(self, branch: str, title: str, body: str) -> OpenPull:
        p = self._call("POST", "/pulls", {"title": title, "head": branch, "base": self.base, "body": body})
        assert isinstance(p, dict)
        return OpenPull(p["number"], branch, p["html_url"])

    def close_pull(self, number: int, comment: str) -> None:
        self._call("POST", f"/issues/{number}/comments", {"body": comment})
        self._call("PATCH", f"/pulls/{number}", {"state": "closed"})


class DryRunGitHub:
    def open_pulls(self) -> list[OpenPull]:
        return []

    def has_pull(self, branch: str) -> bool:
        return True

    def create_pull(self, branch: str, title: str, body: str) -> OpenPull:
        raise AssertionError("dry run")

    def close_pull(self, number: int, comment: str) -> None:
        raise AssertionError("dry run")


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dry-run", action="store_true", help="decide and print, change nothing")
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    args = parser.parse_args(argv)

    if args.dry_run:
        github: GitHub = DryRunGitHub()
    else:
        token = os.environ.get("GITHUB_TOKEN", "")
        repo = os.environ.get("GITHUB_REPOSITORY", "")
        if not token or not repo:
            print("::error::GITHUB_TOKEN (a GitHub App installation token) and GITHUB_REPOSITORY are required",
                  file=sys.stderr)
            return 1
        github = RestGitHub(repo, token)
    try:
        outcome = run(args.root, UrllibHttp(), CliGit(args.root), github, dry_run=args.dry_run)
    except (UpdateError, subprocess.CalledProcessError) as e:
        detail = e.stderr.strip() if isinstance(e, subprocess.CalledProcessError) and e.stderr else str(e)
        print(f"::error::{detail}", file=sys.stderr)
        return 1
    print(outcome.message)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as f:
            f.write(f"## Claude Code update\n\n{outcome.message}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
