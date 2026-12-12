#!/usr/bin/env bash
# The moon task `rules`: promtool check and test of the nexus alert rules.
#
# promtool comes from scripts/ci/promtool.sh at PROMETHEUS_VERSION (moon.yml),
# which must be the Prometheus of the vendored kube-prometheus-stack; this
# script checks that first. The three test files (one per evaluation step,
# docs/guides/metrics.md, "Alert tests") run as parallel promtool processes;
# each prints its output when it ends, and the task fails if any of them does.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
version="${PROMETHEUS_VERSION:?PROMETHEUS_VERSION is not set (moon.yml)}"

chart="$(ls "$here"/charts/kube-prometheus-stack-*.tgz)"
tag="$(tar -xzOf "$chart" kube-prometheus-stack/values.yaml |
  awk '!found && /repository: prometheus\/prometheus$/ { getline; print $2; found = 1 }')"
if [[ "${tag%-distroless}" != "v$version" ]]; then
  echo "test-rules.sh: PROMETHEUS_VERSION $version, but $(basename "$chart") runs prometheus $tag; update moon.yml" >&2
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
