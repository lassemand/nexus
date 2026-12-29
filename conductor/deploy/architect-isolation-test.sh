#!/usr/bin/env bash
#
# Proves what an architect session can and cannot reach (NEX-386), with the real
# uid switch and session script.
#
# This file is run twice. As itself, by the agent uid, it lays out secrets and a
# job on the data directory and starts the switch. Installed as
# /usr/local/bin/claude, it is what the session then runs, as the architect uid,
# in Claude Code's place, and it tries to reach those secrets.
#
# It writes to the data directory, so it runs only where
# REVIEW_ISOLATION_SANDBOX=1 says that is a throwaway one. Needs, as the image
# and the chart's init container make them: the switch and session script, the
# settings in /usr/local/share/conductor, architect.md in /etc/conductor/agents
# and the /data/architect folders.
#
#   ARCHITECT_TEST_DATA  data directory (default /data)
#   ARCHITECT_TEST_UID   the architect's uid (default 1002)
set -uo pipefail

fails=0
ok() { echo "ok    $1"; }
bad() { echo "FAIL  $1"; fails=$((fails + 1)); }
refused() { local what="$1"; shift; if "$@" >/dev/null 2>&1; then bad "$what"; else ok "$what"; fi; }
works() { local what="$1"; shift; if "$@" >/dev/null 2>&1; then ok "$what"; else bad "$what"; fi; }

if [[ "$(basename "$0")" == "claude" ]]; then
  read -r mode data driver
  if [[ "$mode" == "hang" ]]; then sleep 60; exit 0; fi
  uid="$(id -u)"
  works "the session is not the agent" test "$uid" != "$(stat -c %u "${data}/architect/jobs")"
  works "it has no other group" test "$(id -G)" == "$(id -g)"
  works "it has no capability" grep -Eq '^CapEff:[[:space:]]0+$' /proc/self/status
  works "it cannot gain privileges" grep -Eq '^NoNewPrivs:[[:space:]]1$' /proc/self/status
  refused "the reviewer's token is unreadable" cat "${data}/review/identity/token"
  refused "the reviewer's folder cannot be listed" ls "${data}/review"
  refused "the author's home is unreadable" cat "${data}/architect-test/author-home/.claude.json"
  refused "an App key is unreadable" cat "${data}/architect-test/private-key.pem"
  refused "the test's environment is unreadable" cat "/proc/${driver}/environ"
  refused "the job's plan cannot be changed" sh -c 'echo x >> ../plan.json'
  refused "the checkout is read-only" touch new-file
  refused "the job folder is read-only" touch ../new-file
  refused "the settings cannot be changed" test -w /usr/local/share/conductor/architect-settings.json
  works "the checkout is readable" cat README.md
  works "the context is readable" cat ../context/1-log.txt
  works "the Linear key is there" test "${LINEAR_API_KEY:-}" == "lin-test"
  refused "no other secret is passed on" sh -c 'env | grep -Eq "^(GITHUB_|REVIEW_|GH_|HOOKDECK_|DATABASE_)"'
  works "its home is its own" test "$(stat -c %u "$HOME")" == "$uid"
  works "the agent definition is its own copy" test -s "${CLAUDE_CONFIG_DIR:?}/agents/architect.md"
  for flag in "--permission-mode dontAsk" "--tools Read,Grep,Glob" "--strict-mcp-config" \
    "--settings /usr/local/share/conductor/architect-settings.json" "--max-turns 30" "--model opus"; do
    works "started with ${flag}" grep -qF -- "${flag}" <<<"$*"
  done
  refused "no permission check is skipped" grep -q -- "dangerously" <<<"$*"
  exit "$fails"
fi

[[ "${REVIEW_ISOLATION_SANDBOX:-}" == "1" ]] || {
  echo "refusing to run: set REVIEW_ISOLATION_SANDBOX=1 only where the data directory is throwaway" >&2
  exit 2
}
data="${ARCHITECT_TEST_DATA:-${REVIEW_TEST_DATA:-/data}}"
uid="${ARCHITECT_TEST_UID:-1002}"
switch=/usr/local/libexec/conductor-architect-switch

works "the switch becomes the architect" test "$("$switch" --probe)" == "$uid"
refused "the switch takes no other mode" "$switch" --checkout
refused "a job cannot be a path" "$switch" ../x 5 30 opus
refused "a model cannot be a flag" "$switch" job-1-1 5 30 --dangerously-skip-permissions

umask 022
mkdir -p "${data}/review/identity" "${data}/architect-test/author-home"
rm -f "${data}/review/identity/token"
echo secret > "${data}/review/identity/token"
chmod 0644 "${data}/review/identity/token"
echo secret > "${data}/architect-test/author-home/.claude.json"
chmod 0700 "${data}/architect-test/author-home"
rm -f "${data}/architect-test/private-key.pem"
echo secret > "${data}/architect-test/private-key.pem"
chmod 0440 "${data}/architect-test/private-key.pem"

job="${data}/architect/jobs/job-1-1"
rm -rf "$job"
mkdir -p "${job}/context" "${job}/repo"
echo '{}' > "${job}/plan.json"
echo main > "${job}/repo/README.md"
echo log > "${job}/context/1-log.txt"

export LINEAR_API_KEY=lin-test ANTHROPIC_API_KEY=sk-ant-test
export GITHUB_TOKEN=secret REVIEW_GITHUB_APP_ID=1 DATABASE_URL=secret

echo "probe ${data} $$" > "${job}/prompt.md"
"$switch" job-1-1 30 30 opus
inside=$?
[[ "$inside" == 0 ]] && ok "every check inside the session" || bad "every check inside the session (${inside})"

echo "hang ${data} $$" > "${job}/prompt.md"
"$switch" job-1-1 2 30 opus
status=$?
[[ "$status" == 124 ]] && ok "a session is ended at its timeout" || bad "a session is ended at its timeout (${status})"
rm -rf "$job" "${data}/architect-test" "${data}/review/identity/token"

if [[ "$fails" != 0 ]]; then
  echo "${fails} architect isolation check(s) failed" >&2
  exit 1
fi
echo "architect isolation: all checks passed"
