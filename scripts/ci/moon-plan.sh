#!/usr/bin/env bash
# Tells CI, before it sets anything up, what scripts/ci/moon-ci.sh will run.
#
# It lets moon-ci.sh choose as it will in the real run (the same MOON_BASE,
# MOON_CI_ALL and fallbacks), then, for the affected case, runs moon-ci.sh with
# those touched files in the stubbed copy of scripts/ci/stub-workspace.sh and
# reads what `moon ci` ran from its report. So the plan is what moon ci
# executes, not `moon query tasks --affected` (moon issue 2706). It runs twice:
# once as the main job does, once for `conductor/deploy:isolation`.
#
# Writes to $GITHUB_OUTPUT (and prints):
#   heavy=true      something other than the light tasks (root:fmt and
#                   infra/argocd's coverage and helm-vendored, which need
#                   only rustfmt and python3) runs, so the shard jobs are needed;
#   shards=[...]    when heavy, the matrix of the `shard` job: the planned
#                   targets split by scripts/ci/shards.py (scripts/ci/shards.json),
#                   one entry per shard with a target; `[]` when not heavy;
#   isolation=true  conductor/deploy:isolation runs;
#   mode=...        "affected" or "everything: <reason>";
#   cold=true       the run changes Cargo.lock, rust-toolchain.toml or
#                   .cargo/config.toml, so dependencies build from scratch
#                   (exempt from the 5-minute target, docs/guides/ci.md);
#   started=<s>     this script's start, Unix seconds (the run's wall time
#                   in the ci-ok summary is measured from it).
# When anything goes wrong, heavy and isolation are true and shards is one
# entry, `all`, that runs what moon-ci.sh runs, as before the shards.
#
# Usage: scripts/ci/moon-plan.sh
set -uo pipefail

repo="$(git rev-parse --show-toplevel)"
cd "$repo" || exit 2
moon="${MOON:-moon}"
state=.moon/cache/moon-ci

started="$(date +%s)"
fallback='[{"name":"all","targets":"","cache":"all","postgres":true,"rust":true}]'

is_cold() {
  grep -qxE 'Cargo.lock|rust-toolchain.toml|\.cargo/config.toml' "$state/touched" 2>/dev/null ||
    grep -qE 'Cargo.lock|rust-toolchain.toml|\.cargo/config.toml' <<< "${1:-}"
}

# emit heavy isolation mode shards
emit() {
  local cold=false lines
  is_cold "$3" && cold=true
  lines="$(printf 'heavy=%s\nisolation=%s\nmode=%s\nshards=%s\ncold=%s\nstarted=%s\n' "$1" "$2" "$3" "$4" "$cold" "$started")"
  echo "$lines"
  [[ -n "${GITHUB_OUTPUT:-}" ]] && echo "$lines" >> "$GITHUB_OUTPUT"
  exit 0
}

if ! MOON_CI_DECIDE_ONLY=1 bash scripts/ci/moon-ci.sh >&2 || [[ ! -s "$state/mode" ]]; then
  emit true true "everything: moon-ci.sh could not choose" "$fallback"
fi
mode="$(cat "$state/mode")"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
cp "$state/touched" "$work/touched" 2>/dev/null || : > "$work/touched"
if ! bash scripts/ci/stub-workspace.sh "$work" >&2; then
  emit true true "everything: the stubbed copy failed" "$fallback"
fi

# planned [VAR=value...] -- <moon-ci args...>: the targets moon runs in the
# stubbed copy (none when moon finds nothing affected and writes no report).
planned() {
  local vars=()
  while [[ $# -gt 0 && "$1" != "--" ]]; do vars+=("$1"); shift; done
  shift
  (
    cd "$work/repo" &&
      env -u MOON_BASE -u MOON_HEAD -u MOON_CI_ALL -u MOON_CI_IGNORE_CI_CHECKS -u MOON_CI_DECIDE_ONLY \
        CARGO_HOME="$work/cargo-home" PATH="$work/bin:$PATH" CHANGED_FILES="$work/touched" MOON="$moon" \
        "${vars[@]}" bash scripts/ci/moon-ci.sh "$@" >&2 || exit 1
    [[ -s .moon/cache/moon-ci/report.json ]] || exit 0
    python3 - .moon/cache/moon-ci/report.json <<'PY'
import json, sys
for a in json.load(open(sys.argv[1]))["actions"]:
    if a["node"]["action"] == "run-task":
        print(a["node"]["params"]["target"])
PY
  )
}

# In the everything mode the stubbed run is told so too, and runs every task.
all=()
[[ "$mode" == affected ]] || all=("MOON_CI_ALL=${mode#everything: }")
if ! main="$(planned "${all[@]}" --)"; then
  emit true true "everything: planning failed" "$fallback"
fi
if [[ "$mode" == affected ]]; then
  if ! iso="$(planned MOON_CI_IGNORE_CI_CHECKS=1 -- conductor/deploy:isolation)"; then
    emit true true "everything: planning failed" "$fallback"
  fi
else
  iso=conductor/deploy:isolation
fi
echo "planned:" $main >&2

heavy=false
grep -qvx -e 'root:fmt' -e 'infra/argocd:coverage' -e 'infra/argocd:helm-vendored' -e '' <<< "$main" && heavy=true
isolation=false
grep -qx 'conductor/deploy:isolation' <<< "$iso" && isolation=true
shards='[]'
if [[ "$heavy" == true ]] && ! shards="$(python3 scripts/ci/shards.py assign <<< "$main")"; then
  shards="$fallback"
fi
emit "$heavy" "$isolation" "$mode" "$shards"
