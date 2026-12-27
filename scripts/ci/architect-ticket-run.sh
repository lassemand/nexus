#!/usr/bin/env bash
# Runs the architect agent on the prompt `architect-ticket.py prepare` wrote
# (.github/workflows/architect-ticket.yml). Its exit status goes to the output
# `status`, and `architect-ticket.py verify` judges the run by the ticket in Linear.
#
# Environment: WORK_DIR, CLAUDE_CODE_OAUTH_TOKEN; `claude` in RUNNER_TEMP/bin or PATH.
set -uo pipefail

export PATH="${RUNNER_TEMP:-/nonexistent}/bin:$PATH"
export CLAUDE_CONFIG_DIR="$WORK_DIR/claude"
export DISABLE_AUTOUPDATER=1
mkdir -p "$CLAUDE_CONFIG_DIR/agents"
cp infra/agents/architect.md "$CLAUDE_CONFIG_DIR/agents/architect.md"

timeout --kill-after=30s 14m claude -p \
  --agent architect \
  --model "${ARCHITECT_MODEL:-opus}" \
  --max-turns 30 \
  --output-format json \
  --setting-sources user \
  --settings "$WORK_DIR/settings.json" \
  --mcp-config "$WORK_DIR/mcp.json" --strict-mcp-config \
  --tools Read,Grep,Glob \
  --permission-prompts none \
  --no-session-persistence \
  < "$WORK_DIR/prompt.md" > "$WORK_DIR/result.json"
status=$?
rm -f "$WORK_DIR/mcp.json"
echo "Claude Code ended with exit $status."
echo "status=$status" >> "${GITHUB_OUTPUT:-/dev/null}"
