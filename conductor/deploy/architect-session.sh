#!/usr/bin/env bash
#
# One architect session (NEX-386). Runs as the architect uid (1002), started by
# conductor-architect-switch with a clean environment:
#
#   conductor-architect-session <job> <timeout-secs> <max-turns> <model>
#
# conductor made the job folder (plan.json, prompt.md, context/, repo/), which
# this uid can read and not change. Claude Code runs once, without a shell or
# any write tool, and every tool call passes `conductor architect guard`. Its
# stream-json output is what conductor reads. The timeout is enforced here
# because conductor's uid cannot signal this one.
#
# No `set -x`, ever.
set -euo pipefail

if [[ "${1:-}" == "--probe" ]]; then
  id -u
  exit 0
fi

die() { echo "architect-session: $1" >&2; exit 1; }

[[ $# -eq 4 ]] || die "want <job> <timeout-secs> <max-turns> <model>"
job="$1" timeout_secs="$2" max_turns="$3" model="$4"
[[ "$job" =~ ^[a-z0-9][a-z0-9-]{0,62}$ && "$timeout_secs" =~ ^[0-9]+$ && "$max_turns" =~ ^[0-9]+$ ]] \
  || die "bad arguments"
[[ "$(id -u)" != "0" ]] || die "refusing to run as root"

dir="${CONDUCTOR_ARCHITECT_JOBS:?}/${job}"
[[ -d "${dir}/repo" && -d "${dir}/context" && -f "${dir}/plan.json" && -f "${dir}/prompt.md" ]] \
  || die "${dir} is not a job folder"

share="${CONDUCTOR_ARCHITECT_SHARE:-/usr/local/share/conductor}"
agent="${CONDUCTOR_AGENT_DIR:-/etc/conductor/agents}/architect.md"
[[ -r "$agent" ]] || die "${agent} cannot be read"

umask 077
find "${HOME:?}" -mindepth 1 -maxdepth 1 -name 'run.*' -mtime +0 -exec rm -rf {} + 2>/dev/null || true
run="$(mktemp -d "${HOME}/run.XXXXXX")"
trap 'rm -rf "$run"' EXIT
mkdir "${run}/agents" "${run}/state"
cp "$agent" "${run}/agents/architect.md"
export CLAUDE_CONFIG_DIR="$run"
export CONDUCTOR_ARCHITECT_JOB_DIR="$dir"
export CONDUCTOR_ARCHITECT_STATE_DIR="${run}/state"

args=(-p --agent architect --max-turns "$max_turns"
  --output-format stream-json --verbose
  --setting-sources user
  --settings "${share}/architect-settings.json"
  --mcp-config "${share}/architect-mcp.json" --strict-mcp-config
  --tools "Read,Grep,Glob"
  --add-dir "${dir}/context"
  --permission-mode dontAsk
  --permission-prompts none
  --no-session-persistence)
[[ -z "$model" ]] || args+=(--model "$model")

cd "${dir}/repo"
status=0
timeout --kill-after=30s "${timeout_secs}s" claude "${args[@]}" < "${dir}/prompt.md" || status=$?
exit "$status"
