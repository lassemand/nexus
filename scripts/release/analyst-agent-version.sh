#!/usr/bin/env bash
# Prints the analyst's agent_version (NEX-365): the commit date and short hash
# of the newest commit that touched the agent definition a kernel is written
# from, like 2026-12-20.a1b2c3d. The prep image's release workflow bakes it
# into the image (build arg AGENT_VERSION), and the preparation Job sends it
# with every upload.
#
# Only these paths count, so a release for the profile or order-limit scripts
# keeps the same agent_version. Needs the full history: in a shallow clone the
# oldest commit seems to add every file, so the script refuses one.
#
# Usage: scripts/release/analyst-agent-version.sh [<commit>]  (default HEAD)
set -euo pipefail

commit="${1:-HEAD}"
paths=(
  infra/agents/analyst.md
  verdict/prep/PROMPT.md
  verdict/template
  verdict/sdk
  ':(exclude)verdict/template/moon.yml'
  ':(exclude)verdict/sdk/moon.yml'
)

if [[ "$(git rev-parse --is-shallow-repository)" == true ]]; then
  echo "analyst-agent-version: the clone is shallow; check out with fetch-depth: 0" >&2
  exit 1
fi

version="$(git log -1 --format='%cs.%h' "$commit" -- "${paths[@]}")"
if [[ -z "$version" ]]; then
  echo "analyst-agent-version: no commit touched the agent definition" >&2
  exit 1
fi
printf '%s\n' "$version"
