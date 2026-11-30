#!/usr/bin/env python3
"""Plans the automatic release of the images (docs/guides/releases.md).

For each image it finds the last successful release (the newest git tag of
the image whose image exists on Docker Hub), asks moon whether the commits
since then change what the image contains (the `release/<image>:image` task of
infra/release/<image>/moon.yml), and, when they do, derives the version bump
from the titles of the pull requests whose changes touch the image.

    scripts/release/release.py plan [--image IMAGE] [--head REF] [--base REF]
                                    [--bump auto|patch|minor|major] [--force]
                                    [--json FILE] [--markdown FILE]
    scripts/release/release.py affected --image IMAGE --files-from FILE

`plan` prints, for every image: affected or not and why, the pull requests,
the bump and the next version. Nothing is built, tagged or published; the
workflow .github/workflows/release-image.yml does that from its JSON. Without
a token (GITHUB_TOKEN or GH_TOKEN) the pull requests are read from GitHub's API
anonymously, which is rate limited.

`affected` answers, for a fixed list of touched files, whether moon selects
the image (scripts/ci/test-affected.sh uses it).

Any error (moon fails, a ref cannot be read, GitHub or Docker Hub fails) ends
the run with exit status 2: never a guess.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path
from typing import Callable, Iterable, Optional

DEFAULT_NAMESPACE = "lmapwns"


@dataclasses.dataclass(frozen=True)
class Image:
    """One released image: its moon project, git tag prefix and Docker Hub name."""

    name: str
    tag_prefix: str
    repository: str
    workflow: str

    @property
    def target(self) -> str:
        return f"release/{self.name}:image"

    def tag(self, version: "Version") -> str:
        return f"{self.tag_prefix}{version}"


IMAGES = {
    "nexus": Image("nexus", "v", "nexus", "release.yml"),
    "conductor": Image("conductor", "conductor-v", "nexus-conductor", "release-conductor.yml"),
    "analyst-prep": Image("analyst-prep", "analyst-prep-v", "nexus-analyst-prep", "release-analyst-prep.yml"),
}

# Paths that never go into an image. moon adds the CI workflow and its own
# configuration to the inputs of every task, the release markers included, so
# they are dropped before moon sees the touched files.
NEVER_IN_AN_IMAGE = (".github/", ".moon/")


class ReleaseError(Exception):
    """Something could not be determined; the run must fail, never guess."""


class NotFound(ReleaseError):
    """HTTP 404."""


# --------------------------------------------------------------------------
# Versions and bumps
# --------------------------------------------------------------------------

SEMVER = re.compile(r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$")


@dataclasses.dataclass(frozen=True, order=True)
class Version:
    major: int
    minor: int
    patch: int

    @classmethod
    def parse(cls, text: str) -> Optional["Version"]:
        m = SEMVER.match(text)
        return cls(*(int(g) for g in m.groups())) if m else None

    def __str__(self) -> str:
        return f"{self.major}.{self.minor}.{self.patch}"


# Ordered: a higher value wins when several pull requests are released together.
NONE, PATCH, MINOR, BREAKING = 0, 1, 2, 3
LEVEL_NAMES = {NONE: "none", PATCH: "patch", MINOR: "minor", BREAKING: "breaking"}

PREFIX_LEVELS = {
    "feature": MINOR,
    "bug": PATCH,
    "fix": PATCH,
    "chore": PATCH,
    "migration": PATCH,
    "test": PATCH,
    "perf": PATCH,
    "refactor": PATCH,
    # Counted only when the pull request touched the image's inputs, which is
    # the only way a pull request is counted at all.
    "docs": PATCH,
}

TITLE = re.compile(r"^\s*(?P<prefix>[A-Za-z]+)(?:\((?P<scope>[^)]*)\))?(?P<bang>!)?:\s*\S")
HEADING = re.compile(r"^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$")
EMPTY_SECTION = {"", "none", "n/a", "na", "-", "no", "nothing"}


@dataclasses.dataclass(frozen=True)
class Classification:
    level: int
    reason: str
    warning: Optional[str] = None


def breaking_section(body: Optional[str]) -> Optional[str]:
    """The text of a `## Breaking changes` section, or None when absent or empty."""
    if not body:
        return None
    lines = body.splitlines()
    for i, line in enumerate(lines):
        m = HEADING.match(line)
        if not m or not re.fullmatch(r"breaking changes?", m.group(2).strip(), re.IGNORECASE):
            continue
        depth = len(m.group(1))
        content = []
        for rest in lines[i + 1:]:
            h = HEADING.match(rest)
            if h and len(h.group(1)) <= depth:
                break
            content.append(rest)
        text = re.sub(r"<!--.*?-->", "", "\n".join(content), flags=re.DOTALL).strip()
        if text.strip(" .").lower() in EMPTY_SECTION:
            return None
        return text
    return None


def classify(title: Optional[str], body: Optional[str]) -> Classification:
    """The bump one pull request asks for, from its title and body."""
    if title is None:
        return Classification(PATCH, "commit without a pull request", "a commit without a pull request counts as a patch")
    m = TITLE.match(title)
    if not m:
        return Classification(PATCH, "title without a `<prefix>(<scope>):` prefix",
                              f"unknown prefix in {title!r}; counted as a patch")
    prefix = m.group("prefix")
    if m.group("bang"):
        return Classification(BREAKING, f"`{prefix}!` (breaking)")
    if breaking_section(body):
        return Classification(BREAKING, "non-empty `## Breaking changes` section")
    level = PREFIX_LEVELS.get(prefix)
    if level is None:
        return Classification(PATCH, f"unknown prefix `{prefix}`", f"unknown prefix `{prefix}` in {title!r}; counted as a patch")
    return Classification(level, f"prefix `{prefix}`")


def apply_bump(current: Version, level: int) -> Version:
    """The next version. Below 1.0 a breaking change is a minor bump, so 1.0.0
    is never reached automatically; from 1.0 it is a major bump."""
    if level == NONE:
        return current
    if level == BREAKING:
        if current.major == 0:
            return Version(0, current.minor + 1, 0)
        return Version(current.major + 1, 0, 0)
    if level == MINOR:
        return Version(current.major, current.minor + 1, 0)
    return Version(current.major, current.minor, current.patch + 1)


def override_level(bump: str, current: Version) -> int:
    """The level of a hand-chosen bump (`workflow_dispatch`)."""
    if bump == "patch":
        return PATCH
    if bump == "minor":
        return MINOR
    if bump == "major":
        if current.major == 0:
            raise ReleaseError("a major bump below 1.0 would release 1.0.0, which only a tag pushed by hand may do")
        return BREAKING
    raise ReleaseError(f"unknown bump {bump!r}")


# --------------------------------------------------------------------------
# git, moon, GitHub, Docker Hub
# --------------------------------------------------------------------------


def git(*args: str, cwd: Optional[Path] = None) -> str:
    try:
        return subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, text=True).stdout
    except subprocess.CalledProcessError as e:
        raise ReleaseError(f"git {' '.join(args)} failed: {e.stderr.strip()}") from e


def resolve(ref: str, cwd: Optional[Path] = None) -> str:
    return git("rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}", cwd=cwd).strip()


def is_ancestor(a: str, b: str, cwd: Optional[Path] = None) -> bool:
    r = subprocess.run(["git", "merge-base", "--is-ancestor", a, b], cwd=cwd, capture_output=True, text=True)
    if r.returncode in (0, 1):
        return r.returncode == 0
    raise ReleaseError(f"git merge-base --is-ancestor {a} {b} failed: {r.stderr.strip()}")


def changed_files(base: str, head: str, cwd: Optional[Path] = None) -> list[str]:
    return [f for f in git("diff", "--name-only", "--no-renames", base, head, cwd=cwd).splitlines() if f]


def image_tags(image: Image, cwd: Optional[Path] = None) -> list[tuple[Version, str]]:
    """Every `<prefix><x.y.z>` tag of the image, newest version first."""
    tags = []
    for name in git("tag", "--list", f"{image.tag_prefix}*", cwd=cwd).split():
        v = Version.parse(name[len(image.tag_prefix):])
        if v is not None:
            tags.append((v, name))
    return sorted(tags, reverse=True)


def touched_for_moon(files: Iterable[str]) -> list[str]:
    return [f for f in files if not f.startswith(NEVER_IN_AN_IMAGE)]


def moon_affected(image: Image, files: list[str], cwd: Optional[Path] = None, moon: Optional[str] = None) -> bool:
    """Whether moon runs `release/<image>:image` for these touched files, read
    from what it ran (its run report), as CI does (docs/guides/ci.md)."""
    files = touched_for_moon(files)
    if not files:
        return False
    moon = moon or os.environ.get("MOON", "moon")
    root = Path(git("rev-parse", "--show-toplevel", cwd=cwd).strip())
    report = root / ".moon" / "cache" / "runReport.json"
    report.unlink(missing_ok=True)
    cmd = [moon, "exec", "--affected", "--stdin", "--include-relations", "--downstream", "deep",
           "--upstream", "none", "--ignore-ci-checks", "--summary", "none", image.target]
    env = dict(os.environ, MOON_COLOR="0", NO_COLOR="1")
    for var in ("MOON_BASE", "MOON_HEAD"):
        env.pop(var, None)
    try:
        r = subprocess.run(cmd, cwd=root, input="\n".join(files) + "\n", capture_output=True, text=True, env=env)
    except OSError as e:
        raise ReleaseError(f"cannot run moon: {e}") from e
    output = r.stdout + r.stderr
    if r.returncode != 0:
        raise ReleaseError(f"moon failed (exit {r.returncode}) for {image.target}:\n{output.strip()}")
    if not report.exists():
        if "No tasks affected" in output:
            return False
        raise ReleaseError(f"moon left no run report for {image.target}:\n{output.strip()}")
    data = json.loads(report.read_text())
    for action in data.get("actions", []):
        node = action.get("node", {})
        if node.get("action") == "run-task" and node.get("params", {}).get("target") == image.target:
            if action.get("status") in ("passed", "cached", "cached-from-remote"):
                return True
            raise ReleaseError(f"moon ran {image.target} with status {action.get('status')!r}")
    raise ReleaseError(f"moon's run report does not mention {image.target}")


def http_json(url: str, token: Optional[str] = None) -> object:
    req = urllib.request.Request(url, headers={"Accept": "application/vnd.github+json", "User-Agent": "nexus-release"})
    if token:
        req.add_header("Authorization", f"Bearer {token}")
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return json.load(resp)
    except urllib.error.HTTPError as e:
        if e.code == 404:
            raise NotFound(f"GET {url}: HTTP 404") from e
        raise ReleaseError(f"GET {url}: HTTP {e.code} {e.reason}") from e
    except (urllib.error.URLError, TimeoutError) as e:
        raise ReleaseError(f"GET {url}: {e}") from e


@dataclasses.dataclass(frozen=True)
class PullRequest:
    number: int
    title: str
    body: str
    url: str


class GitHub:
    """The pull request of a commit: `GET /repos/{repo}/commits/{sha}/pulls`."""

    def __init__(self, repo: str, token: Optional[str], api: str = "https://api.github.com"):
        self.repo, self.token, self.api = repo, token, api.rstrip("/")

    def pull_request(self, sha: str) -> Optional[PullRequest]:
        pulls = http_json(f"{self.api}/repos/{self.repo}/commits/{sha}/pulls", self.token)
        if not isinstance(pulls, list):
            raise ReleaseError(f"unexpected answer for the pull requests of {sha}")
        merged = [p for p in pulls if p.get("merge_commit_sha") == sha] or [p for p in pulls if p.get("merged_at")]
        if not merged:
            return None
        p = merged[0]
        return PullRequest(p["number"], p.get("title") or "", p.get("body") or "", p.get("html_url") or "")


class DockerHub:
    """The tags of an image repository on Docker Hub."""

    def __init__(self, namespace: str, api: str = "https://hub.docker.com"):
        self.namespace, self.api = namespace, api.rstrip("/")
        self._cache: dict[str, set[str]] = {}

    def tags(self, repository: str) -> set[str]:
        if repository not in self._cache:
            found: set[str] = set()
            url: Optional[str] = f"{self.api}/v2/repositories/{self.namespace}/{repository}/tags?page_size=100"
            while url:
                try:
                    page = http_json(url)
                except NotFound:
                    # No such repository (or a wrong namespace, or a private
                    # one): no images. plan_image refuses to act on that
                    # unless a first release was asked for.
                    break
                if not isinstance(page, dict):
                    raise ReleaseError(f"unexpected answer from Docker Hub for {repository}")
                found.update(t["name"] for t in page.get("results", []))
                url = page.get("next")
            self._cache[repository] = found
        return self._cache[repository]


# --------------------------------------------------------------------------
# The plan
# --------------------------------------------------------------------------


@dataclasses.dataclass
class Contribution:
    sha: str
    subject: str
    pr: Optional[PullRequest]
    classification: Classification


@dataclasses.dataclass
class Plan:
    image: str
    release: bool
    reason: str
    head: str
    base_tag: Optional[str] = None
    base_sha: Optional[str] = None
    current: Optional[str] = None
    version: Optional[str] = None
    tag: Optional[str] = None
    bump: str = "none"
    decided_by: Optional[str] = None
    contributions: list[Contribution] = dataclasses.field(default_factory=list)
    warnings: list[str] = dataclasses.field(default_factory=list)

    def to_json(self) -> dict:
        d = dataclasses.asdict(self)
        d["contributions"] = [
            {
                "sha": c.sha,
                "subject": c.subject,
                "pr": dataclasses.asdict(c.pr) if c.pr else None,
                "bump": LEVEL_NAMES[c.classification.level],
                "reason": c.classification.reason,
            }
            for c in self.contributions
        ]
        d["notes"] = self.notes()
        return d

    def notes(self) -> str:
        """The GitHub Release text: version, bump and why, the pull requests."""
        lines = [f"**{self.image} {self.version or '(not released)'}**", ""]
        if self.base_tag:
            lines.append(f"Since `{self.base_tag}` (`{self.base_sha[:12]}`), up to `{self.head[:12]}`.")
        lines.append(f"Bump: **{self.bump}**" + (f", decided by {self.decided_by}." if self.decided_by else "."))
        if self.bump == "breaking" or any(c.classification.level == BREAKING for c in self.contributions):
            lines += ["", "> [!WARNING]", "> This release contains a breaking change"
                      + (" (below 1.0 it is a minor bump)." if self.version and self.version.startswith("0.") else ".")]
        if self.contributions:
            lines += ["", "## Changes", ""]
            for c in self.contributions:
                if c.pr:
                    lines.append(f"- #{c.pr.number} {c.pr.title} ({LEVEL_NAMES[c.classification.level]}: {c.classification.reason})")
                else:
                    lines.append(f"- `{c.sha[:12]}` {c.subject} (no pull request; patch)")
        if self.warnings:
            lines += ["", "## Warnings", ""] + [f"- {w}" for w in self.warnings]
        return "\n".join(lines) + "\n"


def last_successful_release(image: Image, registry_tags: set[str],
                            cwd: Optional[Path] = None) -> Optional[tuple[Version, str, str]]:
    """The newest git tag of the image whose image exists on Docker Hub:
    (version, tag, commit); None when no tag ever produced an image."""
    tags = image_tags(image, cwd)
    if not tags:
        raise ReleaseError(f"no tag {image.tag_prefix}<x.y.z>: push the first one by hand (docs/guides/releases.md)")
    for version, tag in tags:
        if str(version) in registry_tags:
            return version, tag, resolve(tag, cwd)
    return None


def highest_version(image: Image, registry_tags: set[str], cwd: Optional[Path] = None) -> Version:
    """The highest version taken by a git tag or an image, so a new one never collides."""
    versions = [v for v, _ in image_tags(image, cwd)]
    versions += [v for v in (Version.parse(t) for t in registry_tags) if v is not None]
    return max(versions)


def plan_image(
    image: Image,
    head_ref: str,
    *,
    registry: DockerHub,
    github: GitHub,
    base_ref: Optional[str] = None,
    bump: str = "auto",
    force: bool = False,
    first_release: bool = False,
    cwd: Optional[Path] = None,
    affected: Callable[[Image, list[str]], bool] = None,
) -> Plan:
    affected = affected or (lambda img, files: moon_affected(img, files, cwd=cwd))
    head = resolve(head_ref, cwd)
    registry_tags = registry.tags(image.repository)
    last = last_successful_release(image, registry_tags, cwd)
    if last is None and not base_ref:
        # Tags, but no image from any of them. That is either a stream that
        # never built (everything is new) or a registry answer that cannot be
        # trusted (a wrong namespace, a renamed or private repository), which
        # would release every image on every run. Only a hand-requested first
        # release may go on; the next version is above every tag, so it never
        # collides with a failed one.
        if not first_release:
            raise ReleaseError(
                f"no tag {image.tag_prefix}<x.y.z> has an image {registry.namespace}/{image.repository}:<x.y.z> "
                f"on Docker Hub; if {image.name} was really never built, release it once with "
                f"Actions -> Release -> Run workflow (first_release) or `plan --first-release` "
                f"(docs/guides/releases.md)")
        top = highest_version(image, registry_tags, cwd)
        level = PATCH if bump == "auto" else override_level(bump, top)
        version = apply_bump(top, level)
        return Plan(image.name, True, "no tag has an image on Docker Hub yet: first successful release", head,
                    current=None, version=str(version), tag=image.tag(version), bump=LEVEL_NAMES[level],
                    decided_by="the first successful release" if bump == "auto" else f"the requested bump `{bump}`",
                    warnings=[f"no successful release of {image.name} so far; every change up to {head[:12]} is in this one"])
    current, base_tag, base_sha = last if last else (highest_version(image, registry_tags, cwd), None, None)
    if base_ref:
        base_tag, base_sha = base_ref, resolve(base_ref, cwd)
    plan = Plan(image.name, False, "", head, base_tag, base_sha, str(current))

    if head != base_sha and is_ancestor(head, base_sha, cwd):
        plan.reason = f"{head[:12]} is older than {base_tag}, which already contains it"
        return plan
    if head == base_sha and not force:
        plan.reason = f"{head[:12]} is {base_tag}"
        return plan
    files = changed_files(base_sha, head, cwd)
    is_affected = affected(image, files) if files else False
    if not is_affected and not force:
        plan.reason = f"nothing in its inputs changed since {base_tag}" if files else f"no change since {base_tag}"
        return plan

    # The pull requests whose changes touch the image: every first-parent
    # commit (a merge of a pull request, or a direct push) is checked alone.
    level = NONE
    if is_affected:
        log = git("log", "--first-parent", "--format=%H%x00%s", f"{base_sha}..{head}", cwd=cwd)
        for line in reversed(log.splitlines()):
            sha, _, subject = line.partition("\x00")
            parent = git("rev-parse", f"{sha}^1", cwd=cwd).strip()
            if not affected(image, changed_files(parent, sha, cwd)):
                continue
            pr = github.pull_request(sha)
            c = classify(pr.title, pr.body) if pr else classify(None, None)
            plan.contributions.append(Contribution(sha, subject, pr, c))
            if c.warning:
                plan.warnings.append(c.warning + (f" (#{pr.number})" if pr else f" (`{sha[:12]}` {subject})"))
            if c.level > level:
                level = c.level
                plan.decided_by = f"#{pr.number} {pr.title}" if pr else f"`{sha[:12]}` {subject}"
        if level == NONE:
            level = PATCH
            plan.warnings.append("the inputs changed, but no single commit did (a change spread over commits); counted as a patch")
            plan.decided_by = "the combined change"

    if bump != "auto":
        level = override_level(bump, current)
        plan.decided_by = f"the requested bump `{bump}`"
    elif level == NONE:
        level = PATCH
        plan.decided_by = "a forced release of an unaffected image"

    top = highest_version(image, registry_tags, cwd)
    next_version = apply_bump(top, level)
    if top > current:
        plan.warnings.append(f"{image.tag_prefix}{top} exists as a tag or an image but is not a successful release; "
                             f"its changes are in this one")
    if next_version.major >= 1 and top.major == 0:
        raise ReleaseError("1.0.0 is only released from a tag pushed by hand")
    plan.release = True
    plan.bump = LEVEL_NAMES[level]
    plan.version = str(next_version)
    plan.tag = image.tag(next_version)
    plan.reason = ("forced" if not is_affected else f"its inputs changed since {base_tag}")
    return plan


def summary_table(plans: list[Plan]) -> str:
    out = ["| Image | Release | Why | Base | Bump | Version |", "| -- | -- | -- | -- | -- | -- |"]
    for p in plans:
        out.append(f"| {p.image} | {'yes' if p.release else 'no'} | {p.reason} | {p.base_tag or ''} | "
                   f"{p.bump if p.release else ''} | {p.version or ''} |")
    out.append("")
    for p in plans:
        if p.release:
            out += [f"### {p.image} {p.version}", "", p.notes()]
    return "\n".join(out)


def repo_slug(cwd: Optional[Path] = None) -> str:
    if os.environ.get("GITHUB_REPOSITORY"):
        return os.environ["GITHUB_REPOSITORY"]
    url = git("remote", "get-url", "origin", cwd=cwd).strip()
    m = re.search(r"github\.com[:/](.+?)(?:\.git)?$", url)
    if not m:
        raise ReleaseError(f"cannot read the GitHub repository from origin {url!r}; set GITHUB_REPOSITORY")
    return m.group(1)


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("plan", help="plan the release of one or every image")
    p.add_argument("--image", choices=[*IMAGES, "all"], default="all")
    p.add_argument("--head", default="HEAD")
    p.add_argument("--base", help="compare with this ref instead of each image's last successful release")
    p.add_argument("--bump", choices=["auto", "patch", "minor", "major"], default="auto")
    p.add_argument("--force", action="store_true", help="release even if unaffected")
    p.add_argument("--first-release", action="store_true",
                   help="allow a release of an image none of whose tags has an image on Docker Hub")
    p.add_argument("--json", type=Path, help="write the plan as JSON here")
    p.add_argument("--markdown", type=Path, help="write the summary as Markdown here")
    a = sub.add_parser("affected", help="does moon select the image for these touched files?")
    a.add_argument("--image", choices=list(IMAGES), required=True)
    a.add_argument("--files-from", type=Path, required=True)
    args = parser.parse_args(argv)

    try:
        if args.command == "affected":
            files = [f for f in args.files_from.read_text().splitlines() if f.strip()]
            print("yes" if moon_affected(IMAGES[args.image], files) else "no")
            return 0
        registry = DockerHub(os.environ.get("DOCKERHUB_NAMESPACE") or DEFAULT_NAMESPACE)
        github = GitHub(repo_slug(), os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN"),
                        os.environ.get("GITHUB_API_URL", "https://api.github.com"))
        names = list(IMAGES) if args.image == "all" else [args.image]
        plans = [plan_image(IMAGES[n], args.head, registry=registry, github=github, base_ref=args.base,
                            bump=args.bump, force=args.force, first_release=args.first_release) for n in names]
    except ReleaseError as e:
        print(f"release: {e}", file=sys.stderr)
        return 2
    table = summary_table(plans)
    print(table)
    if args.markdown:
        args.markdown.write_text(table)
    if args.json:
        args.json.write_text(json.dumps([p.to_json() for p in plans], indent=2) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
