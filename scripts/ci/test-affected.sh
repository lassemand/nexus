#!/usr/bin/env bash
# Proves which tasks moon selects for a set of touched files.
#
# For each case it runs scripts/ci/moon-ci.sh (the command CI runs) with a
# fixed list of touched files (CHANGED_FILES, given to `moon ci --stdin`), then
# reads the tasks moon actually ran from its report (kept by moon-ci.sh in
# .moon/cache/moon-ci/report.json) and compares
# them with the exact expected set. Nothing is committed, nothing is built: it
# works in the scratch copy of scripts/ci/stub-workspace.sh, where the moon
# configuration, every Cargo.toml and Cargo.lock are real, every other file is
# empty, and cargo, docker and shellcheck are stubs that succeed.
#
# Usage: scripts/ci/test-affected.sh   (needs moon at the version in .prototools)
set -euo pipefail

repo="$(git rev-parse --show-toplevel)"
moon="${MOON:-moon}"

want_version="$(sed -n 's/^moon *= *"\(.*\)"/\1/p' "$repo/.prototools")"
have_version="$("$moon" --version | awk '{print $2}')"
if [[ "$have_version" != "$want_version" ]]; then
  echo "moon $have_version found, .prototools pins $want_version" >&2
  exit 1
fi

work="$(mktemp -d)"
[[ -n "${KEEP:-}" ]] || trap 'rm -rf "$work"' EXIT; echo "work: $work" >&2
copy="$work/repo"
bash "$repo/scripts/ci/stub-workspace.sh" "$work"

export CARGO_HOME="$work/cargo-home"
export PATH="$work/bin:$PATH"
export MOON_COLOR=0 NO_COLOR=1
unset MOON_BASE MOON_HEAD MOON_CI_ALL MOON_CI_DECIDE_ONLY GITHUB_BASE_REF GITHUB_HEAD_REF

failures=0

# ran <touched file>... : the sorted targets moon ci ran.
ran() {
  printf '%s\n' "$@" > "$work/changed"
  rm -f "$copy/.moon/cache/moon-ci/report.json"
  if ! (cd "$copy" && CHANGED_FILES="$work/changed" MOON="$moon" bash scripts/ci/moon-ci.sh) > "$work/out" 2>&1; then
    echo "moon-ci.sh failed for: $*" >&2
    cat "$work/out" >&2
    return 1
  fi
  report_targets
}

report_targets() {
  python3 - "$copy/.moon/cache/moon-ci/report.json" <<'PY'
import json, sys
report = json.load(open(sys.argv[1]))
targets = sorted(
    a["node"]["params"]["target"]
    for a in report["actions"]
    if a["node"]["action"] == "run-task" and a["status"] not in ("skipped", "invalid")
)
print("\n".join(targets))
PY
}

# check <name> <expected targets, space separated> -- <touched files>...
check() {
  local name="$1" expected="$2" got want
  shift 3
  want="$(tr ' ' '\n' <<< "$expected" | grep . | sort)"
  got="$(ran "$@")" || { failures=$((failures + 1)); return; }
  if [[ "$got" == "$want" ]]; then
    echo "ok   $name"
  else
    echo "FAIL $name"
    diff <(echo "$want") <(echo "$got") | sed -n 's/^</  missing:/p; s/^>/  extra:  /p'
    failures=$((failures + 1))
  fi
  in_one_shard "$name" "$got"
}

# Every target moon runs lands in exactly one CI shard (scripts/ci/shards.json):
# the shards' targets together are the planned ones, none twice, and none in
# the default shard only because its project is in no shard.
in_one_shard() {
  local name="$1" got="$2" sharded
  [[ -n "$got" ]] || return 0
  if ! sharded="$(python3 "$repo/scripts/ci/shards.py" assign --strict <<< "$got" | python3 -c '
import json, sys
for shard in json.load(sys.stdin):
    for target in shard["targets"].split():
        print(target)
' | sort)"; then
    echo "FAIL $name: a target is in no shard"
    failures=$((failures + 1))
  elif [[ "$sharded" != "$(sort <<< "$got")" ]]; then
    echo "FAIL $name: the shards do not hold each target exactly once"
    diff <(sort <<< "$got") <(echo "$sharded") | sed -n 's/^</  missing:/p; s/^>/  twice:  /p'
    failures=$((failures + 1))
  fi
}

# lint, test and, for a crate with a library target, doctest.
crate() {
  local c
  for c in "$@"; do
    case "$c" in
      signal | insight | cli) printf '%s:lint %s ' "$c" "$(tests "$c")" ;;
      *) printf '%s:lint %s %s:doctest ' "$c" "$(tests "$c")" "$c" ;;
    esac
  done
  return 0
}

# The test tasks CI runs for a crate: analyst's `test` is runInCI: false and
# runs as three parts (analyst/moon.yml, the shards analyst, analyst-2, analyst-3).
tests() {
  local c
  for c in "$@"; do
    case "$c" in
      analyst) printf 'analyst:test-part-1 analyst:test-part-2 analyst:test-part-3 ' ;;
      *) printf '%s:test ' "$c" ;;
    esac
  done
}

fmt="root:fmt"
bench="verdict/bench:fmt verdict/bench:lint verdict/bench:lint-wasm verdict/bench:build verdict/bench:build-wasm verdict/bench:test"
template="verdict/template:fmt verdict/template:lint verdict/template:test verdict/template:build-wasm"
telemetry_extra="telemetry:test-kafka telemetry:test-collector-down"
wasm="verdict/kernels/sample:wasm verdict/kernels/test-kernel:wasm"
deploy="conductor/deploy:shellcheck conductor/deploy:test"
prep="verdict/prep:syntax verdict/prep:test"
promtool="infra/charts/nexus/prometheus:rules"
argocd="infra/argocd:coverage"
rust_crates="model alpha chronicle signal insight cli conductor telemetry analyst verdict/sdk verdict/kernels/sample verdict/kernels/test-kernel"

# verdict/bench depends on model only through analyst: deep dependents.
check "model: model and every crate above it" \
  "$fmt $(crate model alpha chronicle signal cli analyst) $bench" -- model/src/lib.rs

check "chronicle: chronicle and its dependents only" \
  "$fmt $(crate chronicle)" -- chronicle/src/nordic/live.rs

check "signal migration: signal, and analyst's, chronicle's and insight's tests" \
  "$fmt $(crate signal) $(tests analyst chronicle insight)" -- signal/migrations/20990101000000_x.sql

check "recorded e2e events: chronicle and signal" \
  "$fmt $(crate chronicle signal)" -- chronicle/tests/fixtures/mfn/e2e/x.pb

check "docs: only fmt" "$fmt" -- docs/guides/x.md

check "nextest configuration: every crate's tests" \
  "$fmt $(tests $rust_crates) $telemetry_extra verdict/bench:test verdict/template:test" \
  -- .config/nextest.toml

# A shard (MOON_CI_EXACT=1 with targets) runs exactly its targets: with model
# affected, its targets must not bring the crates above model, which other
# shards run.
shard_exact() {
  local name="$1" mode_env="$2" got want
  want="$(printf '%s\n' alpha:test model:lint model:test)"
  printf '%s\n' model/src/lib.rs > "$work/changed"
  rm -f "$copy/.moon/cache/moon-ci/report.json"
  if ! (cd "$copy" && env $mode_env CHANGED_FILES="$work/changed" MOON="$moon" MOON_CI_EXACT=1 \
    bash scripts/ci/moon-ci.sh model:lint model:test alpha:test) > "$work/out" 2>&1; then
    echo "FAIL $name: moon-ci.sh failed"
    cat "$work/out" >&2
    failures=$((failures + 1))
    return
  fi
  got="$(report_targets)"
  if [[ "$got" == "$want" ]]; then
    echo "ok   $name"
  else
    echo "FAIL $name"
    diff <(echo "$want") <(echo "$got") | sed -n 's/^</  missing:/p; s/^>/  extra:  /p'
    failures=$((failures + 1))
  fi
}
shard_exact "shard, affected: exactly its targets" ""
shard_exact "shard, everything: exactly its targets" "MOON_CI_ALL=test"

check "Cargo.lock: every Rust task" \
  "$fmt $(crate $rust_crates) $telemetry_extra $bench $template $wasm verdict/prep:test" -- Cargo.lock

for global in Cargo.toml rust-toolchain.toml .cargo/config.toml .moon/workspace.yml; do
  check "$global: every Rust task" \
    "$fmt $(crate $rust_crates) $telemetry_extra $bench $template $wasm verdict/prep:test" -- "$global"
done

check "alert rules: promtool and the ArgoCD chart coverage" "$fmt $promtool $argocd" -- infra/charts/nexus/prometheus/rules/nexus.rules.yml

check "kube-prometheus-stack bump: promtool and the ArgoCD chart coverage" "$fmt $promtool $argocd" -- infra/charts/nexus/prometheus/Chart.lock

check "promtool installer: only the alert rule tests" "$fmt $promtool" -- scripts/ci/promtool.sh

check "chart values: only the ArgoCD chart coverage" "$fmt $argocd" -- infra/charts/signal/signal/values.yaml

check "ApplicationSet: only the ArgoCD chart coverage" "$fmt $argocd" -- infra/argocd/apps/nexus-appset.yaml

check "coverage check script: only the ArgoCD chart coverage" "$fmt $argocd" -- scripts/ci/check-argocd-chart-coverage.py

check "conductor/deploy script: deploy tasks, not conductor's Rust tests" \
  "$fmt $deploy" -- conductor/deploy/entrypoint.sh

check "conductor/deploy file read by conductor's tests" \
  "$fmt $deploy conductor:test" -- conductor/deploy/reviewer-settings.json

check "verdict-sdk: sdk, sample and test kernels, WASM, bench, template, prep and the crates above it" \
  "$fmt $(crate verdict/sdk verdict/kernels/sample verdict/kernels/test-kernel analyst) $wasm $bench $template verdict/prep:test" -- verdict/sdk/src/lib.rs

check "verdict template: template and prep" "$fmt $template verdict/prep:test" -- verdict/template/src/lib.rs

check "telemetry: every crate above it, deep" \
  "$fmt $(crate telemetry chronicle signal insight conductor analyst) $telemetry_extra $bench" -- telemetry/src/lib.rs

# The git path, without CHANGED_FILES: a branch that touches docs only.
git -C "$copy" checkout -q -b docs-change
mkdir -p "$copy/docs/guides"
echo change > "$copy/docs/guides/x.md"
git -C "$copy" add -A
git -C "$copy" -c user.name=test -c user.email=test@example.invalid commit -q -m docs
# check_git <name> <dir> <expected targets> [env assignments...]
check_git() {
  local name="$1" dir="$2" expected="$3" got want
  shift 3
  rm -f "$dir/.moon/cache/moon-ci/report.json"
  if ! (cd "$dir" && env "$@" MOON="$moon" bash scripts/ci/moon-ci.sh) > "$work/out" 2>&1; then
    echo "FAIL $name: moon-ci.sh failed"
    cat "$work/out"
    failures=$((failures + 1))
    return
  fi
  want="$(tr ' ' '\n' <<< "$expected" | grep . | sort)"
  got="$(copy="$dir" report_targets)"
  if [[ "$got" == "$want" ]]; then
    echo "ok   $name"
  else
    echo "FAIL $name"
    diff <(echo "$want") <(echo "$got") | sed -n 's/^</  missing:/p; s/^>/  extra:  /p'
    failures=$((failures + 1))
  fi
}

check_git "git diff against main: only fmt" "$copy" "$fmt" MOON_BASE=main
check_git "git diff against main, on GitHub Actions: only fmt" "$copy" "$fmt" \
  MOON_BASE=main CI=true GITHUB_ACTIONS=true GITHUB_EVENT_NAME=pull_request GITHUB_BASE_REF=main GITHUB_HEAD_REF=docs-change

# When in doubt, everything (`moon ci --force`), never nothing.
all="$fmt $(crate $rust_crates) $telemetry_extra $bench $template $wasm $deploy $prep $promtool $argocd"

check ".github/workflows/ci.yml: every task" "$all" -- .github/workflows/ci.yml

check_git "unknown base: every task" "$copy" "$all" MOON_BASE=does-not-exist

check_git "empty diff: every task" "$copy" "$all" MOON_BASE=docs-change

# A shallow clone of the branch with a shallow fetch of main, as on a CI
# runner: no merge base.
git clone -q --depth 1 --branch docs-change "file://$copy" "$work/shallow"
git -C "$work/shallow" fetch -q --depth 1 origin main:refs/remotes/origin/main
# The pull request event as GitHub Actions gives it: moon reads its base from
# it, and in a shallow clone a diff against that base fails.
cat > "$work/event.json" <<'JSON'
{"pull_request": {"number": 1, "base": {"ref": "main"}, "head": {"ref": "docs-change"}}}
JSON
check_git "shallow clone without a merge base: every task" "$work/shallow" "$all" \
  CI=true GITHUB_ACTIONS=true GITHUB_EVENT_NAME=pull_request GITHUB_EVENT_PATH="$work/event.json" \
  GITHUB_BASE_REF=main GITHUB_HEAD_REF=docs-change GITHUB_REF=refs/pull/1/merge \
  GITHUB_SHA="$(git -C "$work/shallow" rev-parse HEAD)" GITHUB_REPOSITORY=lassemand/nexus

# Main's review isolation job: every task with the runInCI: false ones
# included (moon exec, which must run without --affected), in the same
# shallow GitHub environment.
rm -f "$work/shallow/.moon/cache/moon-ci/report.json"
if (cd "$work/shallow" && env CI=true GITHUB_ACTIONS=true GITHUB_EVENT_NAME=pull_request \
  GITHUB_EVENT_PATH="$work/event.json" GITHUB_BASE_REF=main GITHUB_HEAD_REF=docs-change \
  GITHUB_REF=refs/pull/1/merge GITHUB_SHA="$(git -C "$work/shallow" rev-parse HEAD)" \
  MOON_CI_ALL="push to main" MOON_CI_IGNORE_CI_CHECKS=1 MOON="$moon" \
  bash scripts/ci/moon-ci.sh conductor/deploy:isolation) > "$work/out" 2>&1 &&
  [[ "$(copy="$work/shallow" report_targets)" == "conductor/deploy:isolation" ]]; then
  echo "ok   main's isolation job: conductor/deploy:isolation runs"
else
  echo "FAIL main's isolation job: conductor/deploy:isolation did not run"
  cat "$work/out"
  failures=$((failures + 1))
fi

# A push to main (scripts/ci/ci-range.py): the base is the commit of the last
# successful main CI run, from a canned Actions API answer, never the push's
# own `before`. Commits on a branch of the copy, one per push, left again
# afterwards for the release cases.
git -C "$copy" checkout -q -b pushes main
# push_commit <file>...: commits a change (a comment line, valid in TOML and
# YAML) to the files, prints the sha.
push_commit() {
  local f
  for f in "$@"; do mkdir -p "$copy/$(dirname "$f")"; echo "# change" >> "$copy/$f"; done
  git -C "$copy" add -A
  git -C "$copy" -c user.name=test -c user.email=test@example.invalid commit -q -m push
  git -C "$copy" rev-parse HEAD
}
# check_push <name> <green sha> <before sha> <expected targets>: ci-range.py
# for a push of main's HEAD whose last green run was on <green sha>, then
# moon-ci.sh with what it chose, as the workflow runs them.
check_push() {
  local name="$1" green="$2" before="$3" expected="$4" head chosen vars
  head="$(git -C "$copy" rev-parse HEAD)"
  printf '{"workflow_runs":[{"id":1,"run_number":1,"event":"push","conclusion":"success","head_branch":"main","head_sha":"%s","head_repository":{"full_name":"lassemand/nexus"}}]}' "$green" > "$work/runs.json"
  printf '{"before":"%s"}' "$before" > "$work/push-event.json"
  if ! chosen="$(cd "$copy" && env -u GITHUB_ENV -u GITHUB_OUTPUT -u GITHUB_STEP_SUMMARY \
    GITHUB_EVENT_NAME=push GITHUB_REF=refs/heads/main GITHUB_SHA="$head" GITHUB_REPOSITORY=lassemand/nexus \
    GITHUB_RUN_ID=2 GITHUB_EVENT_PATH="$work/push-event.json" CI_RANGE_RUNS_FILE="$work/runs.json" \
    python3 scripts/ci/ci-range.py 2> "$work/out")"; then
    echo "FAIL $name: ci-range.py failed"
    cat "$work/out"
    failures=$((failures + 1))
    return
  fi
  mapfile -t vars <<< "$chosen"
  check_git "$name" "$copy" "$expected" "${vars[@]}" \
    CI=true GITHUB_ACTIONS=true GITHUB_EVENT_NAME=push GITHUB_REF=refs/heads/main GITHUB_SHA="$head"
}

green="$(git -C "$copy" rev-parse HEAD)"
push_commit chronicle/src/nordic/live.rs > /dev/null
check_push "push to main touching chronicle: chronicle and its dependents only" "$green" "$green" \
  "$fmt $(crate chronicle)"

green="$(git -C "$copy" rev-parse HEAD)"
push_commit infra/charts/conductor/conductor/values.yaml > /dev/null
check_push "push to main, Image Updater values.yaml: only the light chart checks" "$green" "$green" \
  "$fmt $argocd"

# Two pushes after the last green run, the first one's run dropped (or red):
# the second covers both, although its `before` is the first.
green="$(git -C "$copy" rev-parse HEAD)"
dropped="$(push_commit model/src/lib.rs)"
push_commit infra/charts/signal/signal/values.yaml > /dev/null
check_push "push to main after a dropped run: the dropped run's commits too" "$green" "$dropped" \
  "$fmt $(crate model alpha chronicle signal cli analyst) $bench $argocd"

green="$(git -C "$copy" rev-parse HEAD)"
push_commit Cargo.lock > /dev/null
check_push "push to main touching Cargo.lock: every task" "$green" "$green" "$all"

green="$(git -C "$copy" rev-parse HEAD)"
push_commit .prototools > /dev/null
check_push "push to main touching .prototools: every task" "$green" "$green" "$all"

# A pull request with the same file: ci-range.py, then moon-ci.sh.
git -C "$copy" update-ref refs/remotes/origin/main "$green"
mapfile -t pr_vars < <(cd "$copy" && env -u GITHUB_ENV -u GITHUB_OUTPUT -u GITHUB_STEP_SUMMARY -u GITHUB_SHA \
  GITHUB_EVENT_NAME=pull_request GITHUB_BASE_REF=main python3 scripts/ci/ci-range.py)
check_git "pull request touching .prototools: every task" "$copy" "$all" "${pr_vars[@]}"
git -C "$copy" update-ref -d refs/remotes/origin/main

push_commit docs/guides/y.md > /dev/null
check_push "push to main without a green run in its history: every task" "$(printf 'f%.0s' {1..40})" "$green" "$all"
git -C "$copy" checkout -q docs-change

# Release selection (docs/guides/releases.md): which images a list of touched
# files releases, through `scripts/release/release.py affected`, the function
# the release plan uses. Each image is asked alone, as the plan does (each has
# its own base).
images="nexus conductor analyst-prep"
# check_release <name> <expected images, space separated> -- <touched files>...
check_release() {
  local name="$1" expected="$2" image got="" want answer
  shift 3
  printf '%s\n' "$@" > "$work/changed"
  for image in $images; do
    if ! answer="$(cd "$copy" && MOON="$moon" python3 scripts/release/release.py affected --image "$image" --files-from "$work/changed" 2> "$work/out")"; then
      echo "FAIL release, $name: release.py failed for $image"
      cat "$work/out"
      failures=$((failures + 1))
      return
    fi
    if [[ "$answer" == "yes" ]]; then got="$got $image"; fi
  done
  want="$(tr ' ' '\n' <<< "$expected" | sort | xargs)"
  got="$(tr ' ' '\n' <<< "$got" | sort | xargs)"
  if [[ "$got" == "$want" ]]; then
    echo "ok   release, $name: ${want:-nothing}"
  else
    echo "FAIL release, $name: expected '${want:-nothing}', got '${got:-nothing}'"
    failures=$((failures + 1))
  fi
}

check_release "chronicle/src" "nexus" -- chronicle/src/nordic/live.rs
check_release "chronicle migration (copied into the image)" "nexus" -- chronicle/migrations/20990101000000_x.sql
check_release "signal migration (embedded)" "nexus" -- signal/migrations/20990101000000_x.sql
check_release "conductor/src" "conductor" -- conductor/src/main.rs
check_release "conductor migration" "conductor" -- conductor/migrations/20990101000000_x.sql
check_release "conductor/deploy/entrypoint.sh" "conductor" -- conductor/deploy/entrypoint.sh
check_release "conductor/deploy test script only" "" -- conductor/deploy/entrypoint-test.sh conductor/deploy/review-isolation-test.sh
# analyst depends on verdict-sdk ([dependencies] of analyst/Cargo.toml), so
# the SDK is in the nexus image too.
check_release "verdict/sdk/src" "analyst-prep nexus" -- verdict/sdk/src/lib.rs
check_release "verdict/sdk tests only" "" -- verdict/sdk/tests/wasm_abi.rs
check_release "verdict/template" "analyst-prep" -- verdict/template/src/lib.rs
check_release "verdict/prep prompt" "analyst-prep" -- verdict/prep/PROMPT.md
check_release "verdict/prep README and test" "" -- verdict/prep/README.md verdict/prep/test_entrypoint.sh
check_release "sample kernel and bench (not in an image)" "" -- verdict/kernels/sample/src/lib.rs verdict/bench/src/lib.rs
check_release "model/src: every image above model" "nexus" -- model/src/lib.rs
check_release "model proto" "nexus" -- model/proto/x.proto
check_release "telemetry/src: nexus and conductor" "conductor nexus" -- telemetry/src/lib.rs
check_release "cli/src (not in an image)" "" -- cli/src/main.rs
check_release "Cargo.lock: every Rust workspace image" "conductor nexus" -- Cargo.lock
check_release "root Cargo.toml" "conductor nexus" -- Cargo.toml
check_release "rust-toolchain.toml: every image" "analyst-prep conductor nexus" -- rust-toolchain.toml
check_release "chronicle/README.md" "" -- chronicle/README.md
check_release "docs only" "" -- docs/guides/x.md CLAUDE.md
check_release "crate tests only" "" -- chronicle/tests/smoke_test.rs conductor/tests/x.rs
check_release "infra/charts only" "" -- infra/charts/signal/signal/values.yaml infra/charts/conductor/conductor/values.yaml
check_release "infra/agents/backend.md" "" -- infra/agents/backend.md
check_release "infra/agents/architect.md" "" -- infra/agents/architect.md
check_release "infra/agents/analyst.md" "analyst-prep" -- infra/agents/analyst.md
check_release "CI and moon configuration" "" -- .github/workflows/ci.yml .github/workflows/release.yml .moon/tasks/rust.yml .moon/workspace.yml
check_release "release scripts" "" -- scripts/release/release.py
check_release "Dockerfile" "nexus" -- infra/Dockerfile
check_release "conductor Dockerfile" "conductor" -- infra/Dockerfile.conductor
check_release "analyst-prep Dockerfile" "analyst-prep" -- infra/Dockerfile.analyst-prep

if [[ $failures -ne 0 ]]; then
  echo "$failures case(s) failed" >&2
  exit 1
fi
echo "all cases passed"
