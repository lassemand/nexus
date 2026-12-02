#!/usr/bin/env python3
"""Fails when a chart refers to an image path that the image it pins lacks.

ArgoCD applies a chart the moment it merges, but an image changes only after a
release is tagged, built and picked up by Image Updater. A chart change
therefore runs against the image the chart pins *now*. If the same pull request
adds a file to the image and a chart reference to it, the new pod crash-loops
until the next release (conductor was down 35 minutes in NEX-297 this way).

For every chart under infra/charts whose `image.repository` is built here, this
reads the pinned `image.tag`, finds the release git tag, reads the Dockerfile
at that tag (`git show`, no Docker), and collects what its last stage puts in
the image: COPY/ADD destinations, `-o` outputs, `ln`/`cp`/`mv`/`install`
targets. Every absolute path under /usr/local/bin, /usr/local/libexec,
/usr/local/share or /app that the chart's templates mention (outside comments
and `mountPath` lines) must be provided, or be in BASE_IMAGE_PATHS.

Not covered: new CLI flags, subcommands or environment variables the chart
passes to a binary. The two-step rule (docs/guides/ci.md) still applies.

Only the top-level `image.repository`/`image.tag` of a chart is read; an image pinned
elsewhere in the values (the analyst chart's `analyst.prepImage`) is not covered.

A pinned tag that is missing is fetched again from origin for up to
TAG_WAIT_SECONDS before it is an error: the automatic release creates the git
tag after pushing the image, and Image Updater can commit the chart bump in
between (NEX-307).

Usage: scripts/ci/check-chart-image-compat.py [repo-root]   (needs git, tags)
"""

import posixpath
import re
import subprocess
import sys
import time
from pathlib import Path

IMAGES = {
    "lmapwns/nexus": ("v", "infra/Dockerfile"),
    "lmapwns/nexus-conductor": ("conductor-v", "infra/Dockerfile.conductor"),
    "lmapwns/nexus-analyst-prep": ("analyst-prep-v", "infra/Dockerfile.analyst-prep"),
}
CHECKED_ROOTS = {"/usr/local/bin", "/usr/local/libexec", "/usr/local/share", "/app"}
BASE_IMAGE_PATHS = {"/usr/local/bin/python3", "/usr/local/bin/pip"}
TAG_WAIT_SECONDS = 180
TAG_POLL_SECONDS = 10
PATH_RE = re.compile(
    r"(?<![\w./-])(/usr/local/(?:bin|libexec|share)/[\w.@+/-]*[\w@+]|/app/[\w.@+/-]*[\w@+])"
)


def git(root, *args):
    r = subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=True)
    if r.returncode != 0:
        raise LookupError(r.stderr.strip())
    return r.stdout


def await_tag(root, tag, wait, poll):
    """Resolves a release tag, fetching tags from origin until it exists or `wait`
    seconds have passed. A failed fetch's error is kept in the message."""
    deadline = time.monotonic() + wait
    fetch_error = ""
    while True:
        r = subprocess.run(
            ["git", "-C", str(root), "rev-parse", "--verify", "--quiet", f"refs/tags/{tag}^{{commit}}"],
            capture_output=True,
            text=True,
        )
        if r.returncode == 0:
            return
        if time.monotonic() >= deadline:
            waited = f" after waiting {wait:g} s" if wait else ""
            detail = f"; last fetch failed: {fetch_error}" if fetch_error else ""
            raise LookupError(f"tag {tag} does not exist{waited}{detail}")
        time.sleep(poll)
        try:
            f = subprocess.run(
                ["git", "-C", str(root), "fetch", "--quiet", "--tags", "origin"],
                capture_output=True,
                text=True,
                timeout=max(1, deadline - time.monotonic()),
            )
            fetch_error = f.stderr.strip() if f.returncode != 0 else ""
        except subprocess.TimeoutExpired:
            fetch_error = "git fetch timed out"


def logical_lines(text):
    out, cur = [], ""
    for line in text.splitlines():
        s = line.strip()
        if not cur and (not s or s.startswith("#")):
            continue
        if s.startswith("#"):
            continue
        if s.endswith("\\"):
            cur += s[:-1] + " "
        else:
            out.append(cur + s)
            cur = ""
    if cur:
        out.append(cur)
    return out


def provided_paths(root, tag, dockerfile):
    """Returns (exact paths, directory prefixes) the last stage of the Dockerfile at `tag` provides."""
    lines = logical_lines(git(root, "show", f"{tag}:{dockerfile}"))
    start = max((i for i, l in enumerate(lines) if l.upper().startswith("FROM ")), default=0)
    files, dirs = set(), set()
    for line in lines[start:]:
        word, _, rest = line.partition(" ")
        word = word.upper()
        if word in ("COPY", "ADD"):
            args = [a for a in rest.split() if not a.startswith("--")]
            from_stage = "--from" in rest
            if len(args) < 2:
                continue
            *srcs, dest = args
            if not dest.startswith("/"):
                continue
            for src in srcs:
                if from_stage or "*" in src or src in (".", "./"):
                    entries = None
                else:
                    try:
                        entries = git(root, "ls-tree", "-r", "--name-only", tag, "--", src.rstrip("/")).split()
                    except LookupError:
                        entries = None
                if entries and entries != [src.rstrip("/")]:
                    base = src.rstrip("/")
                    for e in entries:
                        files.add(posixpath.join(dest, posixpath.relpath(e, base)))
                elif from_stage and src.endswith("/"):
                    if dest.rstrip("/") not in CHECKED_ROOTS:
                        dirs.add(dest.rstrip("/"))
                elif dest.endswith("/") or dest in CHECKED_ROOTS or len(srcs) > 1:
                    files.add(posixpath.join(dest, posixpath.basename(src.rstrip("/"))))
                else:
                    files.add(dest)
        elif word == "RUN":
            for cmd in re.split(r"&&|;|\|\|", rest):
                toks = cmd.split()
                for a, b in zip(toks, toks[1:]):
                    if a == "-o" and b.startswith("/"):
                        files.add(b)
                if toks and toks[0] in ("ln", "cp", "mv", "install") and toks[-1].startswith("/"):
                    files.add(toks[-1])
    return files, dirs


def referenced_paths(chart_dir):
    """Returns {path: template file name} for the image paths the chart templates mention."""
    found = {}
    for f in sorted((chart_dir / "templates").rglob("*")):
        if not f.is_file():
            continue
        for line in f.read_text().splitlines():
            if line.strip().startswith("#") or "mountPath" in line:
                continue
            line = line.split(" #")[0]
            for m in PATH_RE.finditer(line):
                found.setdefault(m.group(1).rstrip("/"), f.name)
    return found


def pinned_image(values_file):
    text = values_file.read_text()
    m = re.search(r"^image:\s*\n((?:[ \t]+.*\n?)+)", text, re.M)
    if not m:
        return None
    repo = re.search(r'^\s+repository:\s*"?([^"\s#]+)', m.group(1), re.M)
    tag = re.search(r'^\s+tag:\s*"?([^"\s#]+)', m.group(1), re.M)
    if not repo or not tag:
        return None
    return repo.group(1), tag.group(1)


def check(root, tag_wait=0, tag_poll=TAG_POLL_SECONDS):
    """Returns the list of error messages for every chart under root/infra/charts.

    A missing release tag is waited for up to `tag_wait` seconds."""
    errors = []
    missing = {}
    for values in sorted(Path(root, "infra/charts").glob("*/*/values.yaml")):
        chart_dir = values.parent
        pin = pinned_image(values)
        if not pin or pin[0] not in IMAGES:
            continue
        repo, version = pin
        prefix, dockerfile = IMAGES[repo]
        tag = f"{prefix}{version}"
        name = chart_dir.name
        try:
            if tag in missing:
                raise LookupError(missing[tag])
            try:
                await_tag(root, tag, tag_wait, tag_poll)
            except LookupError as e:
                missing[tag] = str(e)
                raise
            files, dirs = provided_paths(root, tag, dockerfile)
        except LookupError as e:
            errors.append(
                f"{name}: pins {repo}:{version} but git tag {tag} (or {dockerfile} at it) "
                f"cannot be read ({e}). Fetch tags (fetch-depth: 0) or fix the pin."
            )
            continue
        for path, template in referenced_paths(chart_dir).items():
            if path in BASE_IMAGE_PATHS or path in files or any(f.startswith(path + "/") for f in files):
                continue
            if any(path.startswith(d.rstrip("/") + "/") for d in dirs):
                continue
            errors.append(
                f"{name}: {template} runs {path}, which {repo}:{version} ({tag}) does not "
                f"provide. Release the image first, then change the chart (docs/guides/ci.md)."
            )
    return errors


def main():
    root = Path(sys.argv[1] if len(sys.argv) > 1 else ".")
    errors = check(root, tag_wait=TAG_WAIT_SECONDS)
    for e in errors:
        print(f"error: {e}", file=sys.stderr)
    if errors:
        return 1
    print("chart-image-compat: every chart only refers to paths its pinned image provides")
    return 0


if __name__ == "__main__":
    sys.exit(main())
