#!/usr/bin/env python3
"""Fails when a manifest under infra/ uses an external-secrets.io apiVersion
that the CRDs of the pinned External Secrets Operator chart do not serve.

Needs helm and network access: it downloads the version in Chart.lock and
renders it with our values. Usage: check-eso-api-versions.py [repo root]
"""

import pathlib
import re
import shutil
import subprocess
import sys
import tempfile

CHART = pathlib.Path("infra/charts/nexus/external-secrets")
API_VERSION = re.compile(
    r"""^[\s-]*apiVersion:\s*["']?((?:[\w-]+\.)*external-secrets\.io)/(\w+)""", re.M
)
KIND = re.compile(r"""^(?:- |  )?kind:\s*["']?(\w+)""", re.M)
SEPARATOR = re.compile(r"^---.*$", re.M)


def served_versions(rendered):
    """(group, kind) -> served versions, from the CRDs in `helm template` output."""
    served = {}
    for document in SEPARATOR.split(rendered):
        if not re.search(r"^kind: CustomResourceDefinition$", document, re.M):
            continue
        group = kind = name = None
        section = None
        versions = set()
        for line in document.splitlines():
            if re.match(r"  \S", line):
                section = line.strip().split(":")[0]
                if section == "group":
                    group = line.split(":", 1)[1].strip().strip("\"'")
            if section == "names" and (match := re.match(r"    kind: (\w+)", line)):
                kind = match[1]
            if section != "versions":
                continue
            if line.startswith("    - "):
                name = None
                line = "      " + line[6:]
            if match := re.match(r"      name: (\w+)", line):
                name = match[1]
            if re.match(r"      served: true$", line) and name:
                versions.add(name)
        if group and kind:
            served[(group, kind)] = versions
    return served


def violations(root, served):
    """Every use of an unserved apiVersion in the YAML and templates under infra/."""
    found = []
    for path in sorted((root / "infra").rglob("*")):
        if path.suffix not in (".yaml", ".yml", ".tpl") or "charts" in path.parts[len(root.parts) + 4 :]:
            continue
        for document in SEPARATOR.split(path.read_text()):
            kind = KIND.search(document)
            for group, version in API_VERSION.findall(document):
                if kind and version in served.get((group, kind[1]), set()):
                    continue
                found.append(
                    f"{path.relative_to(root)}: {kind[1] if kind else 'unknown kind'} "
                    f"uses {group}/{version}, which the pinned chart does not serve"
                )
    return found


def render(root):
    lock = (root / CHART / "Chart.lock").read_text()
    name = re.search(r"- name: (\S+)", lock)[1]
    repository = re.search(r"repository: (\S+)", lock)[1]
    version = re.search(r"version: (\S+)", lock)[1].strip("\"'")
    with tempfile.TemporaryDirectory() as temporary:
        chart = pathlib.Path(temporary) / "chart"
        shutil.copytree(root / CHART, chart, ignore=shutil.ignore_patterns("charts"))
        (chart / "charts").mkdir()
        subprocess.run(
            ["helm", "pull", name, "--repo", repository, "--version", version,
             "--destination", str(chart / "charts")],
            check=True,
        )
        return subprocess.run(
            ["helm", "template", name, str(chart)],
            check=True, capture_output=True, text=True,
        ).stdout


def main():
    root = pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".").resolve()
    served = served_versions(render(root))
    if not served:
        print("no external-secrets CRDs found in the rendered chart")
        return 1
    found = violations(root, served)
    print("\n".join(found) or f"ok: {len(served)} CRDs, every apiVersion under infra/ is served")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
