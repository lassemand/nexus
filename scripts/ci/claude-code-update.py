#!/usr/bin/env python3
"""Opens a pull request that bumps the pinned Claude Code when a newer version
is on the `stable` channel, and one that bumps moon when it has a newer release
(.github/workflows/claude-code-update.yml, NEX-370, NEX-382). Dependabot has no
ecosystem for either.

    scripts/ci/claude-code-update.py            # what the workflow runs
    scripts/ci/claude-code-update.py --dry-run  # decide and print, change nothing

Steps, for Claude Code:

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

moon takes the same steps, with `moon` in .prototools as the pin, the latest
GitHub release of moonrepo/moon as the version, its Linux archives as what must
exist, the branch `chore/moon-<version>` and the title
`chore(deps): bump moon to <version>`. A failure of one tool does not stop the
other; the script then exits 1.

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
PROTOTOOLS = ".prototools"
MOON_LATEST_URL = "https://api.github.com/repos/moonrepo/moon/releases/latest"
MOON_ASSETS = ("moon_cli-aarch64-unknown-linux-gnu.tar.xz", "moon_cli-x86_64-unknown-linux-gnu.tar.xz")
MOON_BRANCH_PREFIX = "chore/moon-"
MOON_LINE = re.compile(r'^moon = "(?P<version>[^"\n]*)"[ \t]*$', re.MULTILINE)
ARG_LINE = re.compile(r"^ARG CLAUDE_CODE_VERSION=(?P<version>\S*)[ \t]*$", re.MULTILINE)
VERSION = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")
CHANGELOG_HEADING = re.compile(r"^##\s+(\d+\.\d+\.\d+)\s*$", re.MULTILINE)


class UpdateError(Exception):
    """A reason to stop with a failure and open nothing."""


@dataclass(frozen=True, order=True)
class Version:
    """A version, `x.y.z`, ordered by its numbers."""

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


def branch_for(version: Version, prefix: str = BRANCH_PREFIX) -> str:
    return f"{prefix}{version}"


def version_of_branch(branch: str, prefix: str = BRANCH_PREFIX) -> Optional[Version]:
    if not branch.startswith(prefix):
        return None
    return Version.parse(branch[len(prefix):])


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


def merge_note(old: Version, new: Version, green: str) -> str:
    """How the pull request gets merged (scripts/ci/dependabot-automerge.py)."""
    if new.major != old.major:
        return "This is a major update: it is not merged automatically. Merge it by hand."
    return (f"This is a minor or patch update: it merges itself once {green}. To stop that, add the label "
            "`no-automerge`; a commit by anyone else also stops it, and it is then merged by hand.")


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

Merging releases `nexus-conductor` and `nexus-analyst-prep` (patch) and restarts conductor.

{merge_note(old, new, "CI is green, `image smoke` included")}

## Versions in between
[Changelog]({CHANGELOG_PAGE}), the entries after {old} up to {new}:

{listed}

## Review
What to look for in the entries above, as in NEX-369, is what we use: the conductor hooks (`Stop`, lost
turns), `--resume` and session ids, `--model`/`--agent`/`--permission-mode dontAsk`/`--max-turns`/
`--max-budget-usd`/`--no-session-persistence`/`--allowedTools`, the `-p` stream-json fields
`verdict/prep/common.sh` reads (turns, tokens, model, the rate-limit fields), the reviewer settings
keys, the agent frontmatter, the MCP config and `CLAUDE_CODE_OAUTH_TOKEN`. Adapt any breaking
change on this branch (`docs/guides/releases.md`, "Dependency updates").

## Database changes
None

## Events
None

## Testing
CI. `image smoke` builds both images with {new} and runs the release's smoke checks on them.
"""


class Tool(Protocol):
    """A pinned tool this script bumps."""

    name: str
    branch_prefix: str
    title_prefix: str

    def pinned(self, root: Path) -> Version: ...

    def latest(self, http: Http) -> Version: ...

    def check(self, http: Http, version: Version) -> None:
        """Fails unless the release has what we download from it."""

    def write(self, root: Path, version: Version) -> list[str]:
        """Sets the pin; returns the changed paths."""

    def body(self, http: Http, old: Version, new: Version) -> str: ...


class ClaudeCode:
    name = "Claude Code"
    branch_prefix = BRANCH_PREFIX
    title_prefix = "chore(claude-code)"

    def pinned(self, root: Path) -> Version:
        return pinned_version(root)

    def latest(self, http: Http) -> Version:
        return stable_version(http)

    def check(self, http: Http, version: Version) -> None:
        check_manifest(http, version)

    def write(self, root: Path, version: Version) -> list[str]:
        return write_version(root, version)

    def body(self, http: Http, old: Version, new: Version) -> str:
        return pull_body(old, new, versions_between(http, old, new))


class Moon:
    name = "moon"
    branch_prefix = MOON_BRANCH_PREFIX
    title_prefix = "chore(deps)"

    def pinned(self, root: Path) -> Version:
        try:
            lines = MOON_LINE.findall((root / PROTOTOOLS).read_text())
        except OSError as e:
            raise UpdateError(f"cannot read {PROTOTOOLS}: {e}") from e
        version = Version.parse(lines[0]) if len(lines) == 1 else None
        if version is None:
            raise UpdateError(f'{PROTOTOOLS} needs one `moon = "<x.y.z>"` line, found {lines}')
        return version

    def _release(self, http: Http) -> tuple[Version, set[str]]:
        body = http.get(MOON_LATEST_URL)
        if body is None:
            raise UpdateError(f"{MOON_LATEST_URL} answered 404")
        try:
            release = json.loads(body)
            tag = release["tag_name"]
            assets = {a["name"] for a in release["assets"]}
        except (ValueError, KeyError, TypeError) as e:
            raise UpdateError(f"{MOON_LATEST_URL} is not a release: {e!r}") from e
        version = Version.parse(str(tag).removeprefix("v"))
        if version is None:
            raise UpdateError(f"the latest moon release is {tag!r}, not a v<x.y.z> tag")
        return version, assets

    def latest(self, http: Http) -> Version:
        return self._release(http)[0]

    def check(self, http: Http, version: Version) -> None:
        latest, assets = self._release(http)
        missing = [a for a in MOON_ASSETS if a not in assets]
        if latest != version or missing:
            raise UpdateError(f"moon {version} is not a complete release (missing {missing}); not bumping")

    def write(self, root: Path, version: Version) -> list[str]:
        path = root / PROTOTOOLS
        path.write_text(MOON_LINE.sub(f'moon = "{version}"', path.read_text()))
        return [PROTOTOOLS]

    def body(self, http: Http, old: Version, new: Version) -> str:
        return f"""## Summary
Raises moon from {old} to {new}, its latest release, in `.prototools`. Opened by
`.github/workflows/claude-code-update.yml`. Merging releases nothing: no image holds moon.

{merge_note(old, new, "CI is green")}

## Review
The changes are the [releases](https://github.com/moonrepo/moon/releases) after {old} up to {new}. CI runs
every task with the new version, and `moon config checks` proves the affected selection, which our
scripts depend on (`docs/guides/ci.md`). `.moon/toolchains.yml` pins the Rust plugin apart from
moon: raise it on this branch if the release asks for a newer one.

## Database changes
None

## Events
None

## Testing
CI.
"""


CLAUDE_CODE = ClaudeCode()
TOOLS: tuple[Tool, ...] = (CLAUDE_CODE, Moon())


@dataclass
class Outcome:
    action: str
    message: str
    pull: Optional[OpenPull] = None


def run(root: Path, http: Http, git: Git, github: GitHub, dry_run: bool = False,
        tool: Tool = CLAUDE_CODE) -> Outcome:
    pinned = tool.pinned(root)
    latest = tool.latest(http)
    if latest <= pinned:
        return Outcome("none", f"{tool.name}: {latest} is not newer than the pinned {pinned}; nothing to do")

    branch = branch_for(latest, tool.branch_prefix)
    pulls = github.open_pulls()
    if any(p.branch == branch for p in pulls):
        return Outcome("exists", f"{tool.name}: a pull request from {branch} is open; nothing to do")
    orphan = git.remote_branch_exists(branch)
    if orphan and github.has_pull(branch):
        return Outcome("exists", f"{tool.name}: {branch} already had a pull request; nothing to do")

    tool.check(http, latest)
    if dry_run:
        verb = "open the missing pull request for" if orphan else f"bump {pinned} -> {latest} on"
        return Outcome("dry-run", f"{tool.name}: would {verb} {branch}")

    body = tool.body(http, pinned, latest)
    title = f"{tool.title_prefix}: bump {tool.name} to {latest}"
    if not orphan:
        paths = tool.write(root, latest)
        git.commit_and_push(branch, paths, title)
    pull = github.create_pull(branch, title, body)

    for old in pulls:
        v = version_of_branch(old.branch, tool.branch_prefix)
        if v is not None and v < latest:
            github.close_pull(old.number, f"Superseded by #{pull.number} ({tool.name} {latest}).")
    note = f" for the existing branch {branch}, which had none" if orphan else ""
    return Outcome("opened", f"{tool.name}: opened {pull.url}{note}", pull)


def run_all(root: Path, http: Http, git: Git, github: GitHub, dry_run: bool = False) -> tuple[list[str], list[str]]:
    """Runs every tool, one failure not stopping the next; (messages, errors)."""
    messages, errors = [], []
    for tool in TOOLS:
        try:
            messages.append(run(root, http, git, github, dry_run=dry_run, tool=tool).message)
        except (UpdateError, OSError, subprocess.CalledProcessError) as e:
            detail = e.stderr.strip() if isinstance(e, subprocess.CalledProcessError) and e.stderr else str(e)
            errors.append(f"{tool.name}: {detail}")
    return messages, errors


class UrllibHttp:
    def __init__(self, github_token: str = ""):
        self.github_token = github_token

    def get(self, url: str) -> Optional[str]:
        headers = {"User-Agent": "nexus-claude-code-update"}
        if self.github_token and url.startswith("https://api.github.com/"):
            headers["Authorization"] = f"Bearer {self.github_token}"
        req = urllib.request.Request(url, headers=headers)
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
        self.start = self._git("rev-parse", "HEAD").strip()

    def _git(self, *args: str) -> str:
        return subprocess.run(["git", *args], cwd=self.root, check=True, capture_output=True, text=True).stdout

    def remote_branch_exists(self, branch: str) -> bool:
        return bool(self._git("ls-remote", "--heads", "origin", f"refs/heads/{branch}").strip())

    def commit_and_push(self, branch: str, paths: list[str], message: str) -> None:
        self._git("switch", "-c", branch, self.start)
        self._git("commit", "-m", message, "--", *paths)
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
                if head.get("label", "").startswith(tuple(f"{owner}:{t.branch_prefix}" for t in TOOLS)):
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

    token = os.environ.get("GITHUB_TOKEN", "")
    if args.dry_run:
        github: GitHub = DryRunGitHub()
    else:
        repo = os.environ.get("GITHUB_REPOSITORY", "")
        if not token or not repo:
            print("::error::GITHUB_TOKEN (a GitHub App installation token) and GITHUB_REPOSITORY are required",
                  file=sys.stderr)
            return 1
        github = RestGitHub(repo, token)
    messages, errors = run_all(args.root, UrllibHttp(token), CliGit(args.root), github, dry_run=args.dry_run)
    for message in messages:
        print(message)
    for error in errors:
        print(f"::error::{error}", file=sys.stderr)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as f:
            f.write("## Claude Code and moon updates\n\n" + "".join(f"- {m}\n" for m in messages + errors))
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
