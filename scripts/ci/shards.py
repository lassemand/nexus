#!/usr/bin/env python3
"""Splits moon targets into the CI shards of scripts/ci/shards.json.

  shards.py assign [--strict]   targets on stdin (one per line) -> the matrix
                                of .github/workflows/ci.yml (job `shard`) as
                                JSON: one entry per shard with at least one
                                target, in the file's order, with `name`,
                                `targets` (space separated), `cache` (the
                                rust-cache key), `postgres` and `rust`. A
                                target goes to the shard that lists it in
                                `targets`, else to the shard of its project. A
                                target of a project in no shard goes to the
                                default shard with a warning; with --strict
                                that is an error instead.
  shards.py check               every moon project with a task that runs in CI
                                is in exactly one shard's `projects`, every
                                listed project exists, every listed target is
                                a CI task of a listed project and in one shard
                                only, and the default shard exists (needs moon
                                on PATH).

docs/guides/ci.md, "Shards".
"""

import json
import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
NAME = re.compile(r"^[a-z0-9][a-z0-9-]*$")


def load():
    with open(os.path.join(HERE, "shards.json"), encoding="utf-8") as f:
        return json.load(f)


def project_of(target):
    return target.rsplit(":", 1)[0]


def assign(targets, strict=False):
    config = load()
    owner = {}
    target_owner = {}
    for shard in config["shards"]:
        for project in shard.get("projects", []):
            owner[project] = shard["name"]
        for target in shard.get("targets", []):
            target_owner[target] = shard["name"]
    picked = {shard["name"]: [] for shard in config["shards"]}
    unknown = []
    for target in targets:
        name = target_owner.get(target) or owner.get(project_of(target))
        if name is None:
            unknown.append(target)
            name = config["default"]
        if target not in picked[name]:
            picked[name].append(target)
    for target in unknown:
        print(f"shards.py: {target} is in no shard, running it in {config['default']}", file=sys.stderr)
    if strict and unknown:
        sys.exit(f"shards.py: in no shard: {' '.join(unknown)}")
    return [
        {
            "name": shard["name"],
            "targets": " ".join(sorted(picked[shard["name"]])),
            "cache": shard.get("cache", shard["name"]),
            "postgres": bool(shard["postgres"]),
            "rust": bool(shard["rust"]),
        }
        for shard in config["shards"]
        if picked[shard["name"]]
    ]


def ci_tasks():
    out = subprocess.run(
        [os.environ.get("MOON", "moon"), "query", "tasks"], check=True, capture_output=True, text=True
    ).stdout
    tasks = json.loads(out).get("tasks", {})
    return {
        f"{project}:{name}"
        for project, project_tasks in tasks.items()
        for name, task in project_tasks.items()
        if task.get("options", {}).get("runInCI") not in (False, "skip")
    }


def check():
    config = load()
    problems = []
    names = [shard["name"] for shard in config["shards"]]
    for name in names:
        if not NAME.match(name):
            problems.append(f"shard name {name!r} is not lowercase letters, digits and dashes")
    if len(set(names)) != len(names):
        problems.append("shard names are not unique")
    if config.get("default") not in names:
        problems.append(f"the default shard {config.get('default')!r} is not a shard")
    listed = {}
    listed_targets = {}
    for shard in config["shards"]:
        for project in shard.get("projects", []):
            listed.setdefault(project, []).append(shard["name"])
        for target in shard.get("targets", []):
            listed_targets.setdefault(target, []).append(shard["name"])
    for project, shards in sorted(listed.items()):
        if len(shards) > 1:
            problems.append(f"{project} is in more than one shard: {', '.join(shards)}")
    tasks = ci_tasks()
    projects = {project_of(t) for t in tasks}
    for target, shards in sorted(listed_targets.items()):
        if len(shards) > 1:
            problems.append(f"{target} is in more than one shard: {', '.join(shards)}")
        if target not in tasks:
            problems.append(f"{target} is listed but is not a task that runs in CI")
        elif project_of(target) not in listed:
            problems.append(f"{target} is listed but its project is in no shard's projects")
    for project in sorted(projects - listed.keys()):
        problems.append(f"{project} has CI tasks but is in no shard")
    for project in sorted(listed.keys() - projects):
        problems.append(f"{project} is listed but has no CI task (or is not a moon project)")
    if problems:
        for problem in problems:
            print(f"FAIL {problem}")
        sys.exit(1)
    print(f"every one of {len(projects)} CI projects is in exactly one of {len(names)} shards")


def main():
    args = sys.argv[1:]
    if args[:1] == ["assign"]:
        targets = [line.strip() for line in sys.stdin if line.strip()]
        print(json.dumps(assign(targets, strict="--strict" in args)))
    elif args[:1] == ["check"]:
        check()
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main()
