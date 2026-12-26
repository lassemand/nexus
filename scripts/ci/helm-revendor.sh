#!/usr/bin/env bash
# Vendors the dependencies of every chart whose Chart.lock differs from <base>:
# `helm dependency update` in its folder, which downloads the locked versions
# into charts/ and removes the old archives, then stages charts/ and
# Chart.lock. Ends with scripts/ci/check-helm-vendored.py, so it fails rather
# than leave an archive that does not match its lock. Commits nothing.
#
# Run by .github/workflows/helm-revendor.yml on Dependabot's helm pull requests
# (docs/guides/releases.md, "Dependency updates"); works by hand too.
#
# Usage: scripts/ci/helm-revendor.sh <base>   (needs helm 3 on PATH)
set -euo pipefail

base="${1:?usage: helm-revendor.sh <base>}"
cd "$(git rev-parse --show-toplevel)"

mapfile -t locks < <(git diff --name-only --diff-filter=d "$base...HEAD" -- ':(glob)infra/charts/*/*/Chart.lock')
if (( ${#locks[@]} == 0 )); then
  echo "no Chart.lock changed since $base"
  exit 0
fi

helm version --short
for lock in "${locks[@]}"; do
  chart="${lock%/Chart.lock}"
  echo "--- $chart"
  helm dependency update "$chart"
  git add -A -- "$chart/charts" "$lock"
done
git diff --cached --stat
python3 scripts/ci/check-helm-vendored.py
