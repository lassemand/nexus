#!/usr/bin/env bash
# The moon task `rules`: promtool check and test of the nexus alert rules.
#
# promtool comes from scripts/ci/promtool.sh at PROMETHEUS_VERSION (moon.yml),
# which must be the Prometheus of the kube-prometheus-stack in Chart.lock; this
# script checks that first. The three test files (one per evaluation step,
# docs/guides/metrics.md, "Alert tests") run as parallel promtool processes;
# each prints its output when it ends, and the task fails if any of them does.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
version="${PROMETHEUS_VERSION:?PROMETHEUS_VERSION is not set (moon.yml)}"

chart="$(awk '/name: kube-prometheus-stack$/ { found = 1 } found && /version:/ { print $2; exit }' "$here/Chart.lock")"
[[ -n "$chart" ]] || { echo "test-rules.sh: no kube-prometheus-stack version in Chart.lock" >&2; exit 1; }
values="$(curl -fsSL --retry 3 --retry-all-errors "https://raw.githubusercontent.com/prometheus-community/helm-charts/kube-prometheus-stack-$chart/charts/kube-prometheus-stack/values.yaml")"
tag="$(awk '!found && /repository: prometheus\/prometheus$/ { getline; print $2; found = 1 }' <<< "$values")"
if [[ "${tag%-distroless}" != "v$version" ]]; then
  echo "test-rules.sh: PROMETHEUS_VERSION $version, but kube-prometheus-stack $chart runs prometheus $tag; update moon.yml" >&2
  exit 1
fi

promtool="$("$here/../../../../scripts/ci/promtool.sh" "$version")"
cd "$here/rules"
"$promtool" check rules nexus.rules.yml

# promtool's garbage collector takes a large share of its CPU on these
# files; a higher GOGC trades a little memory for time.
export GOGC="${GOGC:-400}"
files=(nexus.rules.test.yml nexus.rules.5m.test.yml nexus.rules.1h.test.yml)
out="$(mktemp -d)"
trap 'rm -rf "$out"' EXIT
pids=()
for f in "${files[@]}"; do
  ( start=$SECONDS
    rc=0
    "$promtool" test rules "$f" >"$out/$f.log" 2>&1 || rc=$?
    echo "$f: $((SECONDS - start)) s" >>"$out/$f.log"
    exit "$rc" ) &
  pids+=("$!")
done
failed=0
for i in "${!files[@]}"; do
  rc=0
  wait "${pids[$i]}" || rc=$?
  echo "== promtool test rules ${files[$i]}"
  cat "$out/${files[$i]}.log"
  [[ "$rc" -eq 0 ]] || failed=1
done
exit "$failed"
