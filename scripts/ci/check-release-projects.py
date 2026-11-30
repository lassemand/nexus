#!/usr/bin/env python3
"""Checks that each release project covers what its Dockerfile puts in the image.

A release project (infra/release/<image>/moon.yml, docs/guides/releases.md)
decides when an image is released. If its Dockerfile copies something the
project does not cover, a change to it would never release the image. So:

  * every binary copied from `target/release/` belongs to a Cargo package
    whose project is a dependency of the release project (its `code` and
    that of every crate below it then count, through `^:code`);
  * every file or folder copied from the build context (`COPY <src> <dst>`,
    except `COPY . .`, which is the Cargo build covered above) is matched by
    an input of `release/<image>:image` or lies in the `code` file group of
    a dependency project. Files left out on purpose are not reported: those
    excluded by a negated input, READMEs, tests and moon.yml.

Usage: scripts/ci/check-release-projects.py   (needs cargo and moon on PATH)
"""

import json
import os
import re
import subprocess
import sys

RELEASES = {
    "release/nexus": "infra/Dockerfile",
    "release/conductor": "infra/Dockerfile.conductor",
    "release/analyst-prep": "infra/Dockerfile.analyst-prep",
}
CODE_GROUP = ["src/**/*", "Cargo.toml", "build.rs", "migrations/**/*", "proto/**/*"]


def run(args, cwd):
    return subprocess.run(args, cwd=cwd, check=True, capture_output=True, text=True).stdout


def glob_regex(glob):
    out, i = "", 0
    while i < len(glob):
        if glob.startswith("**/", i):
            out, i = out + "(?:.*/)?", i + 3
        elif glob.startswith("**", i):
            out, i = out + ".*", i + 2
        elif glob[i] == "*":
            out, i = out + "[^/]*", i + 1
        elif glob[i] == "?":
            out, i = out + "[^/]", i + 1
        else:
            out, i = out + re.escape(glob[i]), i + 1
    return re.compile(out + r"\Z")


def covered(path, files, globs, negations):
    if any(n.match(path) for n in negations):
        return False
    return path in files or any(g.match(path) for g in globs)


def main():
    root = run(["git", "rev-parse", "--show-toplevel"], None).strip()
    moon = os.environ.get("MOON", "moon")
    tracked = run(["git", "ls-files"], root).split()
    metadata = json.loads(run(["cargo", "metadata", "--no-deps", "--format-version", "1"], root))
    bin_package_dir = {}
    for pkg in metadata["packages"]:
        pkg_dir = os.path.relpath(os.path.dirname(pkg["manifest_path"]), root)
        for target in pkg["targets"]:
            if "bin" in target["kind"]:
                bin_package_dir[target["name"]] = pkg_dir

    failures = []
    for project, dockerfile in RELEASES.items():
        info = json.loads(run([moon, "project", project, "--json"], root))
        dep_dirs = {}
        for dep in info.get("dependencies") or []:
            dep_dirs[dep["id"]] = json.loads(run([moon, "project", dep["id"], "--json"], root))["source"]
        task = json.loads(run([moon, "task", f"{project}:image", "--json"], root))
        files = set(task["inputFiles"])
        globs = [glob_regex(g) for g in task["inputGlobs"] if not g.startswith("!")]
        negations = [glob_regex(g[1:]) for g in task["inputGlobs"] if g.startswith("!")]
        for src in dep_dirs.values():
            globs += [glob_regex(f"{src}/{g}") for g in CODE_GROUP]

        text = open(os.path.join(root, dockerfile)).read()
        for binary in sorted(set(re.findall(r"/target/release/([A-Za-z0-9_-]+)", text))):
            pkg_dir = bin_package_dir.get(binary)
            if pkg_dir is None:
                failures.append(f"{dockerfile}: binary {binary} is not a bin target of the workspace")
            elif pkg_dir not in dep_dirs.values():
                failures.append(f"{dockerfile}: binary {binary} (package in {pkg_dir}) is not a dependency of {project}")

        for line in re.findall(r"^COPY\s+(?!--from)(.+)$", text, re.MULTILINE):
            parts = [p for p in line.split() if not p.startswith("--")]
            for src in parts[:-1]:
                src = src.rstrip("/")
                if src == ".":
                    continue
                under = [f for f in tracked if f == src or f.startswith(src + "/")]
                if not under:
                    failures.append(f"{dockerfile}: COPY source {src} matches no tracked file")
                # Left out on purpose: a negated input, docs, tests, moon config.
                missing = [f for f in under
                           if not covered(f, files, globs, negations)
                           and not any(n.match(f) for n in negations)
                           and not f.endswith(("README.md", "moon.yml")) and "/tests/" not in f]
                for f in missing:
                    failures.append(f"{dockerfile}: {f} (COPY {src}) is not an input of {project}:image")

        print(f"{project}: {len(dep_dirs)} dependencies, {dockerfile} checked")

    if failures:
        print("\n".join(failures), file=sys.stderr)
        sys.exit(1)
    print("every release project covers its image")


if __name__ == "__main__":
    main()
