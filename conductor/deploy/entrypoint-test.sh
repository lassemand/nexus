#!/usr/bin/env bash
#
# Tests the parts of the entrypoint that need no credentials.
#
# Sources entrypoint.sh as a library and drives its functions against throwaway
# directories. That covers the pieces most likely to be wrong and least likely
# to be noticed: environment validation, the JSON seeding, its idempotency, and
# recovery from a torn .claude.json.
#
# What it cannot cover, because all of it needs real secrets: `gh auth status`,
# `claude mcp add` / `mcp list` connectivity, and the `claude --print` smoke
# check. Those are run by hand against the built image.
#
# Needs only bash, git and jq, so it runs on a laptop as well as in CI.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# Tallied through files, not variables. Each case runs in a subshell for
# isolation, so counters incremented inside one never reach the parent — which
# silently made this suite incapable of failing, however many checks broke.
TALLY="$(mktemp -d)"
trap 'rm -rf "$TALLY"' EXIT

ok()   { printf '%s\n' "$1" >> "${TALLY}/pass"; printf '  ok    %s\n' "$1"; }
bad()  { printf '%s\n' "$1" >> "${TALLY}/fail"; printf '  FAIL  %s\n' "$1"; [[ -n "${2:-}" ]] && printf '          %s\n' "$2"; }
check(){ if [[ "$2" == "$3" ]]; then ok "$1"; else bad "$1" "expected [$3], got [$2]"; fi; }

# A clean /data and a clean HOME per case, so nothing leaks between tests.
#
# Sets SANDBOX rather than printing it: called through command substitution the
# exports would land in a subshell and init_layout would fall back to the real
# /data, which is exactly what happened the first time this was written.
new_sandbox() {
  SANDBOX="$(mktemp -d)"
  export CONDUCTOR_DATA_DIR="$SANDBOX"
  # Never reach the network or a real credential by accident.
  unset GITHUB_TOKEN LINEAR_API_KEY ANTHROPIC_API_KEY CLAUDE_CODE_OAUTH_TOKEN
  unset GITHUB_APP_PRIVATE_KEY_PATH CONDUCTOR_REVIEW_KEY_DIR
  export CLAUDE_CODE_VERSION="9.9.9-test"
}

# shellcheck source=conductor/deploy/entrypoint.sh
CONDUCTOR_ENTRYPOINT_LIB=1 . "${HERE}/entrypoint.sh"

# entrypoint.sh sets `set -e`, which is right for the real thing and fatal
# here: half these cases assert that a function *fails*, and errexit would end
# the test run at the first one.
set +e

printf '== environment validation ==\n'

(
  new_sandbox; init_layout >/dev/null
  out="$(check_env 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "nothing set is rejected" || bad "nothing set is rejected" "rc=$rc"
  # One message naming everything, not one variable per restart.
  grep -q "GITHUB_TOKEN" <<<"$out"   && ok "names GITHUB_TOKEN"   || bad "names GITHUB_TOKEN" "$out"
  grep -q "LINEAR_API_KEY" <<<"$out" && ok "names LINEAR_API_KEY" || bad "names LINEAR_API_KEY" "$out"
  grep -q "ANTHROPIC_API_KEY" <<<"$out" \
    && ok "names the model credential" || bad "names the model credential" "$out"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export GITHUB_TOKEN=x LINEAR_API_KEY=y ANTHROPIC_API_KEY=a CLAUDE_CODE_OAUTH_TOKEN=b
  out="$(check_env 2>&1)"; rc=$?
  # Ambiguous on purpose: guessing wrong silently bills per-token.
  [[ $rc -ne 0 ]] && ok "both credentials without a mode is rejected" \
    || bad "both credentials without a mode is rejected" "rc=$rc"
  grep -q "CONDUCTOR_AUTH_MODE" <<<"$out" && ok "points at CONDUCTOR_AUTH_MODE" \
    || bad "points at CONDUCTOR_AUTH_MODE" "$out"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  out="$(check_env 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "no model credential at all is rejected" || bad "no model credential at all is rejected"
  grep -q "CLAUDE_CODE_CREDENTIALS_JSON" <<<"$out" && ok "recommends the renewing option first" \
    || bad "recommends the renewing option first" "$out"
  rm -rf "$SANDBOX"
)

printf '== auth mode ==\n'

(
  new_sandbox; init_layout >/dev/null
  export GITHUB_TOKEN=x LINEAR_API_KEY=y ANTHROPIC_API_KEY=a CLAUDE_CODE_OAUTH_TOKEN=b
  export CONDUCTOR_AUTH_MODE=subscription
  check_env >/dev/null 2>&1 && ok "explicit subscription mode is accepted" || bad "explicit subscription mode is accepted"
  # The whole point: the API key must not be left where Claude Code can find it.
  check "ANTHROPIC_API_KEY is removed" "${ANTHROPIC_API_KEY:-unset}" "unset"
  check "mode is reported" "${AUTH_MODE:-}" "subscription"
  unset CONDUCTOR_AUTH_MODE
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export GITHUB_TOKEN=x LINEAR_API_KEY=y ANTHROPIC_API_KEY=a CLAUDE_CODE_OAUTH_TOKEN=b
  export CONDUCTOR_AUTH_MODE=api_key
  check_env >/dev/null 2>&1 && ok "explicit api_key mode is accepted" || bad "explicit api_key mode is accepted"
  check "the subscription token is removed" "${CLAUDE_CODE_OAUTH_TOKEN:-unset}" "unset"
  unset CONDUCTOR_AUTH_MODE
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export GITHUB_TOKEN=x LINEAR_API_KEY=y ANTHROPIC_API_KEY=a
  export CONDUCTOR_AUTH_MODE=nonsense
  out="$(check_env 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "an unknown mode is rejected" || bad "an unknown mode is rejected"
  grep -q "nonsense" <<<"$out" && ok "echoes the bad value" || bad "echoes the bad value" "$out"
  unset CONDUCTOR_AUTH_MODE
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export GITHUB_TOKEN=x LINEAR_API_KEY=y CLAUDE_CODE_CREDENTIALS_JSON='{"claudeAiOauth":{}}'
  check_env >/dev/null 2>&1 && ok "a credentials blob alone infers subscription" || bad "a credentials blob alone infers subscription"
  check "inferred mode" "${AUTH_MODE:-}" "subscription"
  rm -rf "$SANDBOX"
)

printf '== github mode ==\n'

(
  new_sandbox; init_layout >/dev/null
  export GITHUB_TOKEN=x LINEAR_API_KEY=y ANTHROPIC_API_KEY=a
  check_env >/dev/null 2>&1
  check "a token alone infers token mode" "${GITHUB_MODE:-}" "token"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export LINEAR_API_KEY=y ANTHROPIC_API_KEY=a
  export GITHUB_APP_ID=1 GITHUB_APP_INSTALLATION_ID=2 GITHUB_APP_PRIVATE_KEY=pem
  check_env >/dev/null 2>&1 && ok "app credentials alone are accepted" || bad "app credentials alone are accepted"
  check "and infer app mode" "${GITHUB_MODE:-}" "app"
  unset GITHUB_APP_ID GITHUB_APP_INSTALLATION_ID GITHUB_APP_PRIVATE_KEY
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export LINEAR_API_KEY=y ANTHROPIC_API_KEY=a
  export GITHUB_TOKEN=x GITHUB_APP_ID=1 GITHUB_APP_INSTALLATION_ID=2 GITHUB_APP_PRIVATE_KEY=pem
  check_env >/dev/null 2>&1
  # Unlike the model credential, there is no cost difference here — the App is
  # simply better, so preferring it silently is safe rather than presumptuous.
  check "the app wins when both are present" "${GITHUB_MODE:-}" "app"
  unset GITHUB_APP_ID GITHUB_APP_INSTALLATION_ID GITHUB_APP_PRIVATE_KEY
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export LINEAR_API_KEY=y ANTHROPIC_API_KEY=a
  out="$(check_env 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "no github credentials at all is rejected" || bad "no github credentials at all is rejected"
  grep -q "GITHUB_APP_ID" <<<"$out" && ok "names the app option first" || bad "names the app option first" "$out"
  grep -q "GITHUB_TOKEN" <<<"$out" && ok "and the token option" || bad "and the token option" "$out"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export LINEAR_API_KEY=y ANTHROPIC_API_KEY=a GITHUB_TOKEN=x
  export CONDUCTOR_GITHUB_MODE=app
  out="$(check_env 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "app mode without app credentials is rejected" || bad "app mode without app credentials is rejected"
  unset CONDUCTOR_GITHUB_MODE
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export LINEAR_API_KEY=y ANTHROPIC_API_KEY=a GITHUB_TOKEN=x
  export CONDUCTOR_GITHUB_MODE=sideways
  out="$(check_env 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "an unknown github mode is rejected" || bad "an unknown github mode is rejected"
  grep -q "sideways" <<<"$out" && ok "echoing the bad value" || bad "echoing the bad value" "$out"
  unset CONDUCTOR_GITHUB_MODE
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  GITHUB_MODE=app
  export GITHUB_APP_ID=1 GITHUB_APP_INSTALLATION_ID=2
  export GITHUB_APP_PRIVATE_KEY="not a private key at all"
  out="$(configure_gh 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "a malformed private key is rejected" || bad "a malformed private key is rejected" "$out"
  unset GITHUB_APP_ID GITHUB_APP_INSTALLATION_ID GITHUB_APP_PRIVATE_KEY
  rm -rf "$SANDBOX"
)

printf '== a mounted author key ==\n'

mounted_author_sandbox() {
  new_sandbox; init_layout >/dev/null
  GITHUB_MODE=app
  export GITHUB_APP_ID=1 GITHUB_APP_INSTALLATION_ID=2
  unset GITHUB_APP_PRIVATE_KEY
  mkdir -p "${SANDBOX}/mount/github-app" "$HOME/.config/github-app"
  export GITHUB_APP_PRIVATE_KEY_PATH="${SANDBOX}/mount/github-app/private-key.pem"
  openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$GITHUB_APP_PRIVATE_KEY_PATH" 2>/dev/null
  chmod 0444 "$GITHUB_APP_PRIVATE_KEY_PATH"
  printf 'old copy\n' > "$HOME/.config/github-app/private-key.pem"
  cat > "${SANDBOX}/helper" <<STUB
#!/usr/bin/env bash
cat >/dev/null
printf '%s\n' "\$GITHUB_APP_PRIVATE_KEY_PATH" > "${SANDBOX}/key-used"
openssl pkey -in "\$GITHUB_APP_PRIVATE_KEY_PATH" -noout
STUB
  chmod 0755 "${SANDBOX}/helper"
  export GITHUB_APP_CREDENTIAL_HELPER="${SANDBOX}/helper"
}
key_state() { stat -L -c '%a %Y %i' "$1"; sha256sum "$1"; }

(
  mounted_author_sandbox
  mounted="$GITHUB_APP_PRIVATE_KEY_PATH"
  touch -d '2020-01-01 00:00:00' "$mounted"
  before="$(key_state "$mounted")"
  export LINEAR_API_KEY=y ANTHROPIC_API_KEY=a
  unset GITHUB_MODE
  check_env >/dev/null 2>&1
  check "a mounted key counts as app credentials without the variable" "${GITHUB_MODE:-}" "app"
  configure_gh >/dev/null 2>&1
  check "configure_gh accepts it" "$?" "0"
  check "the mounted author key is not modified" "$(key_state "$mounted")" "$before"
  check "the path is unchanged" "$GITHUB_APP_PRIVATE_KEY_PATH" "$mounted"
  check "the credential helper signs with it" "$(cat "${SANDBOX}/key-used" 2>/dev/null)" "$mounted"
  [[ ! -e "$HOME/.config/github-app/private-key.pem" ]] && ok "the old copy of the author key is deleted" || bad "the old copy of the author key is deleted"
  rm -rf "$SANDBOX"
)

(
  mounted_author_sandbox
  chmod 0644 "$GITHUB_APP_PRIVATE_KEY_PATH"
  printf 'not a key\n' > "$GITHUB_APP_PRIVATE_KEY_PATH"
  out="$(configure_gh 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && grep -q "FATAL: .*not a usable private key" <<<"$out" \
    && ok "an unusable mounted author key is fatal" || bad "an unusable mounted author key is fatal" "rc=$rc $out"
  rm -rf "$SANDBOX"
)

(
  mounted_author_sandbox
  GITHUB_APP_PRIVATE_KEY="$(cat "$GITHUB_APP_PRIVATE_KEY_PATH")"
  export GITHUB_APP_PRIVATE_KEY
  unset GITHUB_APP_PRIVATE_KEY_PATH
  configure_gh >/dev/null 2>&1
  check "without a mounted key it is written under HOME" "${GITHUB_APP_PRIVATE_KEY_PATH:-}" "$HOME/.config/github-app/private-key.pem"
  check "with mode 0600" "$(stat -c %a "$HOME/.config/github-app/private-key.pem")" "600"
  check "and holds the variable's key" "$(cat "$HOME/.config/github-app/private-key.pem")" "$GITHUB_APP_PRIVATE_KEY"
  rm -rf "$SANDBOX"
)

(
  mounted_author_sandbox
  own="$HOME/.config/github-app/private-key.pem"
  mv -f "$GITHUB_APP_PRIVATE_KEY_PATH" "$own"
  export GITHUB_APP_PRIVATE_KEY_PATH="$own"
  configure_gh >/dev/null 2>&1
  [[ -f "$own" ]] && ok "a key path that is the old path itself is kept" || bad "a key path that is the old path itself is kept"
  rm -rf "$SANDBOX"
)

printf '== subscription credentials ==\n'

# Helper: a credentials file whose refresh token expires in N days.
creds_json() {
  python3 -c "
import json, time
ms = int((time.time() + $1 * 86400) * 1000)
print(json.dumps({'claudeAiOauth': {'accessToken': 'a', 'refreshToken': 'r',
                                    'expiresAt': ms, 'refreshTokenExpiresAt': ms}}))"
}

(
  new_sandbox; init_layout >/dev/null
  CLAUDE_CODE_CREDENTIALS_JSON="$(creds_json 21)"
  export CLAUDE_CODE_CREDENTIALS_JSON
  seed_claude_credentials >/dev/null 2>&1
  f="$HOME/.claude/.credentials.json"
  [[ -f "$f" ]] && ok "seeds the credentials file" || bad "seeds the credentials file"
  # GNU form first: on Linux `stat -f` is --file-system and exits 0 with an
  # unrelated value, so the BSD-first order silently compared garbage and only
  # failed inside the container.
  perms="$(stat -c '%a' "$f" 2>/dev/null || stat -f '%Lp' "$f")"
  check "written 0600, not world-readable" "$perms" "600"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  f="$HOME/.claude/.credentials.json"
  mkdir -p "$(dirname "$f")"
  # Stands in for a credential Claude Code has already refreshed.
  printf '%s' "$(creds_json 20)" | python3 -c "
import json,sys
d=json.load(sys.stdin); d['claudeAiOauth']['accessToken']='REFRESHED'; print(json.dumps(d))" > "$f"
  CLAUDE_CODE_CREDENTIALS_JSON="$(creds_json 21)"
  export CLAUDE_CODE_CREDENTIALS_JSON
  seed_claude_credentials >/dev/null 2>&1
  # Overwriting would roll the credential back to the seed and undo renewal.
  check "an existing file is never overwritten" \
    "$(jq -r '.claudeAiOauth.accessToken' "$f")" "REFRESHED"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  CLAUDE_CODE_CREDENTIALS_JSON="$(creds_json -1)"
  export CLAUDE_CODE_CREDENTIALS_JSON
  out="$(seed_claude_credentials 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "an expired refresh token is fatal" || bad "an expired refresh token is fatal" "$out"
  grep -q "setup-token" <<<"$out" && ok "and says how to fix it" || bad "and says how to fix it" "$out"
  grep -qE "expired [0-9]+h ago" <<<"$out" && ok "and how long ago, in hours not days" \
    || bad "and how long ago, in hours not days" "$out"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  CLAUDE_CODE_CREDENTIALS_JSON="$(creds_json 2)"
  export CLAUDE_CODE_CREDENTIALS_JSON
  out="$(seed_claude_credentials 2>&1)"
  # The old assertion wanted a confident "expires in N days". That wording was
  # the bug: a revoked credential prints it happily. The message must now be
  # framed as a claim.
  grep -qE "claims .* day\(s\)" <<<"$out" && ok "reports the expiry as a claim" \
    || bad "reports the expiry as a claim" "$out"
  grep -q "not a check" <<<"$out" && ok "and says it is not a check" \
    || bad "and says it is not a check" "$out"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export CLAUDE_CODE_CREDENTIALS_JSON='not json at all'
  out="$(seed_claude_credentials 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "a malformed credentials blob is rejected" || bad "a malformed credentials blob is rejected"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  f="$HOME/.claude/.credentials.json"
  mkdir -p "$(dirname "$f")"
  printf '{"claudeAiOauth": {tr' > "$f"
  CLAUDE_CODE_CREDENTIALS_JSON="$(creds_json 21)"
  export CLAUDE_CODE_CREDENTIALS_JSON
  seed_claude_credentials >/dev/null 2>&1
  jq empty "$f" >/dev/null 2>&1 && ok "a torn credentials file is recovered from the seed" \
    || bad "a torn credentials file is recovered from the seed"
  n=$(find "$HOME/.claude" -maxdepth 1 -name '.credentials.json.corrupt-*' | wc -l | tr -d ' ')
  check "and the broken one is kept" "$n" "1"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export CLAUDE_CODE_OAUTH_TOKEN=static-token
  out="$(seed_claude_credentials 2>&1)"
  grep -q "cannot renew itself" <<<"$out" && ok "the static token path says it cannot renew" \
    || bad "the static token path says it cannot renew" "$out"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export GITHUB_TOKEN=x LINEAR_API_KEY=y ANTHROPIC_API_KEY=a
  check_env >/dev/null 2>&1 && ok "one model credential is accepted" || bad "one model credential is accepted"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export GITHUB_TOKEN=x LINEAR_API_KEY=y CLAUDE_CODE_OAUTH_TOKEN=b
  check_env >/dev/null 2>&1 && ok "the oauth token alone is accepted" || bad "the oauth token alone is accepted"
  rm -rf "$SANDBOX"
)

printf '== layout ==\n'

(
  new_sandbox
  init_layout >/dev/null
  for d in home repo worktrees state home/.claude/agents; do
    [[ -d "${SANDBOX}/${d}" ]] && ok "creates ${d}" || bad "creates ${d}"
  done
  check "HOME points at the volume" "$HOME" "${SANDBOX}/home"
  # Routine on every restart, so it must not care that the dirs exist.
  init_layout >/dev/null && ok "is idempotent" || bad "is idempotent"
  rm -rf "$SANDBOX"
)

printf '== claude configuration ==\n'

(
  new_sandbox; init_layout >/dev/null
  seed_claude_config >/dev/null
  check "onboarding suppressed" "$(jq -r '.hasCompletedOnboarding' "$CLAUDE_JSON")" "true"
  check "onboarding version recorded" "$(jq -r '.lastOnboardingVersion' "$CLAUDE_JSON")" "9.9.9-test"
  check "repo pre-trusted" \
    "$(jq -r --arg p "${SANDBOX}/repo" '.projects[$p].hasTrustDialogAccepted' "$CLAUDE_JSON")" "true"
  check "worktree root pre-trusted" \
    "$(jq -r --arg p "${SANDBOX}/worktrees" '.projects[$p].hasTrustDialogAccepted' "$CLAUDE_JSON")" "true"
  check "dangerous-mode prompt suppressed" \
    "$(jq -r '.skipDangerousModePermissionPrompt' "$SETTINGS_JSON")" "true"
  check "theme set so the picker never blocks" "$(jq -r '.theme' "$SETTINGS_JSON")" "dark"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  # The transcript bookkeeping in this file has to survive a restart, so the
  # seed must merge rather than overwrite.
  jq -n '{projects: {"/keep/me": {lastSessionId: "abc-123"}}, numStartups: 42}' > "$CLAUDE_JSON"
  jq -n '{theme: "light"}' > "$SETTINGS_JSON"
  seed_claude_config >/dev/null
  check "unrelated keys preserved" "$(jq -r '.numStartups' "$CLAUDE_JSON")" "42"
  check "existing project entries preserved" \
    "$(jq -r '.projects["/keep/me"].lastSessionId' "$CLAUDE_JSON")" "abc-123"
  check "an explicit theme is not overridden" "$(jq -r '.theme' "$SETTINGS_JSON")" "light"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  seed_claude_config >/dev/null
  first="$(jq -r '.firstStartTime' "$CLAUDE_JSON")"
  before="$(jq -S -c . "$CLAUDE_JSON")"
  seed_claude_config >/dev/null
  check "firstStartTime is not rewritten" "$(jq -r '.firstStartTime' "$CLAUDE_JSON")" "$first"
  check "second run changes nothing" "$(jq -S -c . "$CLAUDE_JSON")" "$before"
  rm -rf "$SANDBOX"
)

printf '== turn hooks and tmux config ==\n'

(
  new_sandbox; init_layout >/dev/null
  # Existing keys and an unrelated hook must survive; an old conductor entry
  # must not be duplicated.
  jq -n '{theme: "light", hooks: {Stop: [{hooks: [{type: "command", command: "echo mine"}]}], PreToolUse: [{hooks: [{type: "command", command: "echo keep"}]}]}}' > "$SETTINGS_JSON"
  seed_claude_config >/dev/null
  seed_claude_config >/dev/null
  cmd="/usr/local/bin/conductor hook"
  for ev in UserPromptSubmit Stop SessionStart SessionEnd; do
    check "exactly one conductor hook for $ev" \
      "$(jq -r --arg e "$ev" --arg c "$cmd" '[.hooks[$e][] | .hooks[] | select(.command == $c)] | length' "$SETTINGS_JSON")" "1"
  done
  check "hook timeout is 5s" "$(jq -r '.hooks.SessionEnd[0].hooks[0].timeout' "$SETTINGS_JSON")" "5"
  check "the user's own Stop hook is kept" \
    "$(jq -r '[.hooks.Stop[] | .hooks[] | select(.command == "echo mine")] | length' "$SETTINGS_JSON")" "1"
  check "no hooks are added for other events" \
    "$(jq -r '.hooks | keys | join(",")' "$SETTINGS_JSON")" "PreToolUse,SessionEnd,SessionStart,Stop,UserPromptSubmit"
  check "unrelated hooks untouched" \
    "$(jq -r '.hooks.PreToolUse | length' "$SETTINGS_JSON")" "1"
  check "other settings preserved" "$(jq -r '.theme' "$SETTINGS_JSON")" "light"
  check "dangerous-mode prompt still suppressed" \
    "$(jq -r '.skipDangerousModePermissionPrompt' "$SETTINGS_JSON")" "true"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  write_tmux_conf >/dev/null
  for line in "set -g prefix C-a" "set -sg escape-time 10" "set -g history-limit 100000" \
              "set -g mouse on" "set -g default-terminal tmux-256color" "set -g focus-events on" \
              "set -g remain-on-exit off" "set -g window-size latest"; do
    grep -qxF "$line" "$HOME/.tmux.conf" && ok "tmux.conf has: $line" || bad "tmux.conf has: $line"
  done
  before="$(cat "$HOME/.tmux.conf")"
  echo "junk" >> "$HOME/.tmux.conf"
  write_tmux_conf >/dev/null
  check "tmux.conf is overwritten, so a second run is a no-op" "$(cat "$HOME/.tmux.conf")" "$before"
  if command -v tmux >/dev/null; then
    tmux -L "test-$$" -f "$HOME/.tmux.conf" start-server \; show -g prefix >/dev/null 2>&1 \
      && ok "tmux accepts the config" || bad "tmux accepts the config"
    tmux -L "test-$$" kill-server >/dev/null 2>&1
  fi
  rm -rf "$SANDBOX"
)

printf '== static token precedence ==\n'

(
  new_sandbox; init_layout >/dev/null
  f="$HOME/.claude/.credentials.json"
  mkdir -p "$(dirname "$f")"
  # The exact situation on the volume today: a stale file the pod wrote from a
  # revoked Vault copy, which must not be allowed to shadow a working token.
  CLAUDE_CODE_CREDENTIALS_JSON="$(creds_json 14)"
  printf '%s' "$CLAUDE_CODE_CREDENTIALS_JSON" > "$f"
  unset CLAUDE_CODE_CREDENTIALS_JSON
  export CLAUDE_CODE_OAUTH_TOKEN=a-static-token

  out="$(seed_claude_credentials 2>&1)"
  [[ ! -f "$f" ]] && ok "an existing credentials file is moved aside" \
    || bad "an existing credentials file is moved aside" "$out"
  n=$(find "$HOME/.claude" -maxdepth 1 -name '.credentials.json.superseded-*' | wc -l | tr -d ' ')
  # Renamed rather than deleted: it is the only copy of that session.
  check "and kept, not deleted" "$n" "1"
  grep -q "takes precedence" <<<"$out" && ok "and says why" || bad "and says why" "$out"
  unset CLAUDE_CODE_OAUTH_TOKEN
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export CLAUDE_CODE_OAUTH_TOKEN=a-static-token
  CLAUDE_CODE_CREDENTIALS_JSON="$(creds_json 14)"
  export CLAUDE_CODE_CREDENTIALS_JSON
  out="$(seed_claude_credentials 2>&1)"
  # With both supplied, the static one wins and no file is written at all.
  [[ ! -f "$HOME/.claude/.credentials.json" ]] && ok "the static token beats a supplied credentials blob" \
    || bad "the static token beats a supplied credentials blob" "$out"
  unset CLAUDE_CODE_OAUTH_TOKEN CLAUDE_CODE_CREDENTIALS_JSON
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  # Using a rotating file at all now carries a warning, because nothing else
  # may hold a copy of it.
  CLAUDE_CODE_CREDENTIALS_JSON="$(creds_json 14)"
  export CLAUDE_CODE_CREDENTIALS_JSON
  out="$(seed_claude_credentials 2>&1)"
  grep -q "revoked" <<<"$out" && ok "the file path warns that copies get revoked" \
    || bad "the file path warns that copies get revoked" "$out"
  unset CLAUDE_CODE_CREDENTIALS_JSON
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  # Nothing at all must fail loudly, naming the preferred fix.
  out="$(seed_claude_credentials 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "no credential at all is fatal" || bad "no credential at all is fatal" "$out"
  grep -q "CLAUDE_CODE_OAUTH_TOKEN" <<<"$out" && ok "and names the preferred option" \
    || bad "and names the preferred option" "$out"
  rm -rf "$SANDBOX"
)

printf '== corruption recovery ==\n'

(
  new_sandbox; init_layout >/dev/null
  # What a torn concurrent write looks like.
  printf '{"hasCompletedOnboarding": tr' > "$CLAUDE_JSON"
  seed_claude_config >/dev/null 2>&1
  jq empty "$CLAUDE_JSON" >/dev/null 2>&1 && ok "unparseable file is replaced with valid JSON" \
    || bad "unparseable file is replaced with valid JSON"
  check "and reseeded" "$(jq -r '.hasCompletedOnboarding' "$CLAUDE_JSON")" "true"
  # Never discarded silently — it may be the only copy of the session map.
  count=$(find "$HOME" -maxdepth 1 -name '.claude.json.corrupt-*' | wc -l | tr -d ' ')
  check "the broken file is kept as a backup" "$count" "1"
  rm -rf "$SANDBOX"
)

printf '== github app credential helper ==\n'

# Exercises the helper end to end against a stand-in for GitHub's API: a
# throwaway RSA key signs the JWT, and the stub verifies that signature with
# the matching public key before returning a token. That covers the part most
# likely to be silently wrong — RS256 signing — without any real credential.
(
  new_sandbox
  HELPER="${HERE}/github-app-credential-helper.sh"
  port=$(( 20000 + RANDOM % 20000 ))
  openssl genrsa -out "$SANDBOX/k.pem" 2048 >/dev/null 2>&1
  openssl rsa -in "$SANDBOX/k.pem" -pubout -out "$SANDBOX/k.pub" >/dev/null 2>&1

  cat > "$SANDBOX/stub.py" <<'STUB'
import base64, http.server, json, os, subprocess, sys, tempfile, time
PUB = sys.argv[1]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", "0") or 0))
        asked = json.loads(raw or b"{}").get("permissions", {"contents": "write"})
        auth = self.headers.get("Authorization", "")
        ok = False
        if auth.startswith("Bearer "):
            try:
                h, p, sg = auth[7:].split(".")
                pad = lambda x: x + "=" * (-len(x) % 4)
                sig = base64.urlsafe_b64decode(pad(sg))
                sf = tempfile.NamedTemporaryFile(delete=False); sf.write(sig); sf.close()
                df = tempfile.NamedTemporaryFile(delete=False, mode="w"); df.write(f"{h}.{p}"); df.close()
                ok = subprocess.run(["openssl","dgst","-sha256","-verify",PUB,
                                     "-signature",sf.name,df.name],
                                    capture_output=True).returncode == 0
                os.unlink(sf.name); os.unlink(df.name)
            except Exception:
                ok = False
        if ok:
            open(os.environ["MINT_LOG"], "a").write("mint\n")
        exp = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 3600))
        body = json.dumps({"token": "ghs_STUB_TOKEN", "expires_at": exp, "permissions": asked}).encode() if ok else b'{"message":"bad jwt"}'
        self.send_response(201 if ok else 401)
        self.send_header("Content-Length", str(len(body))); self.end_headers()
        self.wfile.write(body)
http.server.HTTPServer(("127.0.0.1", int(sys.argv[2])), H).serve_forever()
STUB

  : > "$SANDBOX/mints"
  MINT_LOG="$SANDBOX/mints" python3 "$SANDBOX/stub.py" "$SANDBOX/k.pub" "$port" >/dev/null 2>&1 &
  stub_pid=$!
  # Wait for the port rather than sleeping blind.
  for _ in $(seq 1 50); do
    (exec 3<>/dev/tcp/127.0.0.1/$port) 2>/dev/null && break
    sleep 0.1
  done

  out="$(printf 'protocol=https\nhost=github.com\n\n' | \
    GITHUB_APP_ID=12345 \
    GITHUB_APP_INSTALLATION_ID=67890 \
    GITHUB_APP_PRIVATE_KEY_PATH="$SANDBOX/k.pem" \
    GITHUB_API_URL="http://127.0.0.1:${port}" \
    bash "$HELPER" get 2>&1)"

  grep -q "^username=x-access-token$" <<<"$out" \
    && ok "returns the installation-token username" || bad "returns the installation-token username" "$out"
  grep -q "^password=ghs_STUB_TOKEN$" <<<"$out" \
    && ok "mints a token with a correctly signed RS256 JWT" \
    || bad "mints a token with a correctly signed RS256 JWT" "$out"

  # `token` mode prints GitHub's whole answer so conductor can check what the
  # token may do, and GITHUB_APP_PERMISSIONS limits it to that subset.
  limited="$(GITHUB_APP_ID=12345 GITHUB_APP_INSTALLATION_ID=67890 \
    GITHUB_APP_PRIVATE_KEY_PATH="$SANDBOX/k.pem" GITHUB_API_URL="http://127.0.0.1:${port}" \
    GITHUB_APP_PERMISSIONS='{"contents":"read","pull_requests":"write"}' \
    bash "$HELPER" token 2>&1)"
  check "token mode prints the token" "$(jq -r .token <<<"$limited" 2>/dev/null)" "ghs_STUB_TOKEN"
  check "and asks GitHub for the limited permissions" "$(jq -cS .permissions <<<"$limited" 2>/dev/null)" '{"contents":"read","pull_requests":"write"}'
  full="$(GITHUB_APP_ID=12345 GITHUB_APP_INSTALLATION_ID=67890 \
    GITHUB_APP_PRIVATE_KEY_PATH="$SANDBOX/k.pem" GITHUB_API_URL="http://127.0.0.1:${port}" \
    bash "$HELPER" token 2>&1)"
  check "without a limit it asks for none" "$(jq -c .permissions <<<"$full" 2>/dev/null)" '{"contents":"write"}'
  bad_perm="$(GITHUB_APP_ID=12345 GITHUB_APP_INSTALLATION_ID=67890 \
    GITHUB_APP_PRIVATE_KEY_PATH="$SANDBOX/k.pem" GITHUB_API_URL="http://127.0.0.1:${port}" \
    GITHUB_APP_PERMISSIONS='not json' bash "$HELPER" token 2>&1)"; rc=$?
  [[ $rc -ne 0 ]] && ok "malformed permissions are refused" || bad "malformed permissions are refused" "$bad_perm"

  # Must never answer for a host other than github.com, or a changed remote
  # would be handed a GitHub credential.
  other="$(printf 'protocol=https\nhost=gitlab.example.com\n\n' | \
    GITHUB_APP_ID=12345 GITHUB_APP_INSTALLATION_ID=67890 \
    GITHUB_APP_PRIVATE_KEY_PATH="$SANDBOX/k.pem" \
    GITHUB_API_URL="http://127.0.0.1:${port}" bash "$HELPER" get 2>&1)"
  [[ -z "$other" ]] && ok "declines any host but github.com" || bad "declines any host but github.com" "$other"

  for verb in store erase; do
    o="$(printf 'protocol=https\nhost=github.com\n\n' | \
      GITHUB_APP_TOKEN_CACHE_DIR="$SANDBOX/cache" bash "$HELPER" "$verb" 2>&1)"
    [[ -z "$o" ]] && ok "$verb prints nothing" || bad "$verb prints nothing" "$o"
  done

  # ── the helper is stateless ──
  #
  # Caching moved to git's own credential-cache daemon, which keeps the token
  # in memory. The helper must therefore mint every time it is asked, so no
  # live credential is written to the volume.
  helper_get() {
    printf 'protocol=https\nhost=github.com\n\n' | \
      GITHUB_APP_ID=12345 \
      GITHUB_APP_INSTALLATION_ID=67890 \
      GITHUB_APP_PRIVATE_KEY_PATH="$SANDBOX/k.pem" \
      GITHUB_API_URL="http://127.0.0.1:${port}" \
      bash "$HELPER" get 2>&1
  }
  : > "$SANDBOX/mints"
  helper_get >/dev/null; helper_get >/dev/null
  mints="$(wc -l < "$SANDBOX/mints" | tr -d ' ')"
  check "two calls mint twice (no state of its own)" "$mints" "2"
  n="$(find "$SANDBOX" -name '*token*' -o -name '*.cache*' 2>/dev/null | wc -l | tr -d ' ')"
  check "and it writes no token to disk" "$n" "0"

  # ── chained behind git's credential-cache ──
  #
  # This is the arrangement the entrypoint configures, exercised through
  # `git credential fill` so the helper chain itself is under test rather than
  # the helper alone. The stub's token carries a nonce, so a cached answer is
  # distinguishable from a fresh mint.
  if command -v git >/dev/null 2>&1; then
    chain_home="$SANDBOX/chainhome"
    mkdir -p "$chain_home/.cache/git"
    chmod 0700 "$chain_home/.cache/git"
    sock="$chain_home/.cache/git/credential-socket"

    cat > "$SANDBOX/chain-helper.sh" <<CHAIN
#!/usr/bin/env bash
export GITHUB_APP_ID=12345 GITHUB_APP_INSTALLATION_ID=67890
export GITHUB_APP_PRIVATE_KEY_PATH="$SANDBOX/k.pem"
export GITHUB_API_URL="http://127.0.0.1:${port}"
exec bash "$HELPER" "\$@"
CHAIN
    chmod +x "$SANDBOX/chain-helper.sh"

    : > "$SANDBOX/mints"
    env HOME="$chain_home" GIT_CONFIG_NOSYSTEM=1 git config --global --replace-all \
      "credential.https://github.com.helper" "cache --timeout=3300 --socket $sock"
    env HOME="$chain_home" GIT_CONFIG_NOSYSTEM=1 git config --global --add \
      "credential.https://github.com.helper" "$SANDBOX/chain-helper.sh"

    first=""
    for i in 1 2 3; do
      pw="$(printf 'protocol=https\nhost=github.com\n\n' \
        | env HOME="$chain_home" GIT_CONFIG_NOSYSTEM=1 git credential fill 2>/dev/null \
        | grep '^password=' | cut -d= -f2)"
      [[ -z "$first" ]] && first="$pw"
      if [[ "$i" == 1 ]]; then
        printf 'protocol=https\nhost=github.com\nusername=x-access-token\npassword=%s\n\n' "$pw" \
          | env HOME="$chain_home" GIT_CONFIG_NOSYSTEM=1 git credential approve >/dev/null 2>&1 || true
      fi
    done
    chain_mints="$(wc -l < "$SANDBOX/mints" | tr -d ' ')"
    check "three git credential fills cost one mint" "$chain_mints" "1"
    [[ -n "$first" ]] && ok "and the chain returns a token" || bad "and the chain returns a token"
    [[ ! -f "$chain_home/.cache/git/credential-socket" ]] || ok "the cache is a socket, not a token file"
    env HOME="$chain_home" git credential-cache exit --socket "$sock" 2>/dev/null || true
  else
    bad "git is required to test the credential chain"
  fi

  # Reaped as well as killed, so bash's job-control notice does not land in
  # the middle of the test output.
  { kill "$stub_pid" && wait "$stub_pid"; } 2>/dev/null || true
  rm -rf "$SANDBOX"
)

printf '== git identity ==\n'

(
  new_sandbox; init_layout >/dev/null
  configure_git >/dev/null
  check "default name"  "$(git config --global user.name)"  "nexus-conductor"
  check "default email" "$(git config --global user.email)" "conductor@nexus.local"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export CONDUCTOR_GIT_NAME="Someone" CONDUCTOR_GIT_EMAIL="someone@example.com"
  configure_git >/dev/null
  check "name is overridable"  "$(git config --global user.name)"  "Someone"
  check "email is overridable" "$(git config --global user.email)" "someone@example.com"
  unset CONDUCTOR_GIT_NAME CONDUCTOR_GIT_EMAIL
  rm -rf "$SANDBOX"
)

printf '== agent definitions ==\n'

(
  new_sandbox; init_layout >/dev/null
  mkdir -p "${SANDBOX}/agents-src"
  printf 'backend agent\n' > "${SANDBOX}/agents-src/backend.md"
  export CONDUCTOR_AGENT_DIR="${SANDBOX}/agents-src"
  install_agents >/dev/null
  [[ -f "$HOME/.claude/agents/backend.md" ]] && ok "copies definitions in" || bad "copies definitions in"
  # The ConfigMap is the source of truth, so a local edit must be overwritten.
  printf 'stale\n' > "$HOME/.claude/agents/backend.md"
  install_agents >/dev/null
  check "overwrites on every start" "$(cat "$HOME/.claude/agents/backend.md")" "backend agent"
  rm -rf "$SANDBOX"
)

(
  new_sandbox; init_layout >/dev/null
  export CONDUCTOR_AGENT_DIR="${SANDBOX}/nonexistent"
  # A missing ConfigMap mount must not take the whole pod down.
  out="$(install_agents 2>&1)"
  [[ $? -eq 0 ]] && ok "a missing mount is not fatal" || bad "a missing mount is not fatal"
  grep -q "WARNING" <<<"$out" && ok "but it is reported" || bad "but it is reported" "$out"
  unset CONDUCTOR_AGENT_DIR
  rm -rf "$SANDBOX"
)

printf '== reviewer identity ==\n'

review_stub_helper() {
  local path="$1"
  cat > "$path" <<'STUB'
#!/usr/bin/env bash
case "${1:-}" in
  get) cat >/dev/null; [[ -r "${GITHUB_APP_PRIVATE_KEY_PATH:-}" ]] || exit 1
       printf 'username=x-access-token\npassword=token-for-%s\n' "$GITHUB_APP_ID" ;;
  token) [[ -r "${GITHUB_APP_PRIVATE_KEY_PATH:-}" ]] || exit 1
         printf '{"token":"ghs_stub","expires_at":"2099-01-01T00:00:00Z","permissions":%s}\n' \
           "${STUB_PERMISSIONS:-{\"contents\":\"read\",\"pull_requests\":\"write\",\"issues\":\"read\",\"metadata\":\"read\"\}}" ;;
  app-slug) printf 'annette-review\n' ;;
esac
STUB
  chmod 0755 "$path"
}

# A sandbox with everything the reviewer identity needs, ready to be broken one
# piece at a time.
review_sandbox() {
  new_sandbox; init_layout >/dev/null
  unset CONDUCTOR_REVIEW_IDENTITY_DIR CONDUCTOR_REVIEW_ROOT
  review_stub_helper "${SANDBOX}/helper"
  export GITHUB_APP_CREDENTIAL_HELPER="${SANDBOX}/helper"
  export CONDUCTOR_REVIEW_SETTINGS_SRC="${HERE}/reviewer-settings.json"
  export CONDUCTOR_REVIEW_SKIP_SWITCH_CHECK=1
  mkdir -p "${SANDBOX}/agents"
  printf -- '---\nname: reviewer\n---\n' > "${SANDBOX}/agents/reviewer.md"
  export CONDUCTOR_AGENT_DIR="${SANDBOX}/agents"
  export REVIEW_GITHUB_APP_ID=42 REVIEW_GITHUB_APP_INSTALLATION_ID=7 LINEAR_API_KEY=lin-key
  export REVIEW_LINEAR_READ_API_KEY=lin-read-key
  REVIEW_GITHUB_APP_PRIVATE_KEY="$(openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 2>/dev/null)"
  export REVIEW_GITHUB_APP_PRIVATE_KEY
  REVIEW_DIR="${SANDBOX}/review/identity"
}

not_ready_case() {
  local label="$1" reason="$2"
  local out
  out="$(configure_review_identity 2>&1)"
  [[ $? -eq 0 ]] && ok "${label}: not fatal" || bad "${label}: not fatal"
  [[ ! -e "${REVIEW_DIR}/ready" ]] && ok "${label}: nothing is ready" || bad "${label}: nothing is ready"
  grep -q "review identity NOT ready: .*${reason}" <<<"$out" \
    && ok "${label}: logged as NOT ready" || bad "${label}: logged as NOT ready" "$out"
  grep -q "${reason}" "${REVIEW_DIR}/not-ready" 2>/dev/null \
    && ok "${label}: the reason is kept for conductor" || bad "${label}: the reason is kept for conductor"
  grep -qi "run as the author" <<<"$out" && bad "${label}: no author fallback wording" || ok "${label}: no author fallback wording"
}

(
  review_sandbox
  unset REVIEW_GITHUB_APP_ID REVIEW_GITHUB_APP_INSTALLATION_ID REVIEW_GITHUB_APP_PRIVATE_KEY
  not_ready_case "no reviewer app" "REVIEW_GITHUB_APP_ID"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  export REVIEW_GITHUB_APP_ID=abc
  not_ready_case "an app id that is neither a number nor a client id" "App ID (a number) or its client ID"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  export REVIEW_GITHUB_APP_INSTALLATION_ID=Iv23liABCDEFGHIJ0123
  not_ready_case "a non-numeric installation id" "INSTALLATION_ID must be a number"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  export REVIEW_GITHUB_APP_ID=Iv23liABCDEFGHIJ0123
  configure_review_identity >/dev/null 2>&1
  [[ -f "${REVIEW_DIR}/ready" ]] && ok "a client id as the app id is ready" || bad "a client id as the app id is ready"
  [[ ! -e "${REVIEW_DIR}/app.env" ]] && ok "and no app id is passed on to the session" || bad "and no app id is passed on to the session"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  unset REVIEW_LINEAR_READ_API_KEY LINEAR_API_KEY
  not_ready_case "no Linear key at all" "neither REVIEW_LINEAR_READ_API_KEY nor LINEAR_API_KEY"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  unset REVIEW_LINEAR_READ_API_KEY
  configure_review_identity >/dev/null 2>&1
  [[ -f "${REVIEW_DIR}/ready" ]] && ok "LINEAR_API_KEY alone is enough" || bad "LINEAR_API_KEY alone is enough"
  check "linear in mcp.json then uses LINEAR_API_KEY" \
    "$(jq -r '.mcpServers.linear.headers.Authorization' "${REVIEW_DIR}/mcp.json")" "Bearer lin-key"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  export REVIEW_GITHUB_APP_PRIVATE_KEY="not a key"
  not_ready_case "a broken key" "not a usable private key"
  rm -rf "$SANDBOX"
)

mounted_review_sandbox() {
  review_sandbox
  mkdir -p "${SANDBOX}/mount/review-app" "$HOME/.config/review-app"
  export CONDUCTOR_REVIEW_KEY_DIR="${SANDBOX}/mount/review-app"
  MOUNTED="${CONDUCTOR_REVIEW_KEY_DIR}/private-key.pem"
  printf '%s\n' "$REVIEW_GITHUB_APP_PRIVATE_KEY" > "$MOUNTED"
  chmod 0444 "$MOUNTED"
  unset REVIEW_GITHUB_APP_PRIVATE_KEY
  printf 'old copy\n' > "$HOME/.config/review-app/private-key.pem"
}

(
  mounted_review_sandbox
  touch -d '2020-01-01 00:00:00' "$MOUNTED"
  chmod 0555 "$CONDUCTOR_REVIEW_KEY_DIR"
  before="$(key_state "$MOUNTED")"
  configure_review_identity >/dev/null 2>&1
  [[ -f "${REVIEW_DIR}/ready" ]] && ok "a mounted review key is ready" || bad "a mounted review key is ready" "$(cat "${REVIEW_DIR}/not-ready" 2>/dev/null)"
  check "the mounted review key is not modified" "$(key_state "$MOUNTED")" "$before"
  check "nor is its directory" "$(stat -c %a "$CONDUCTOR_REVIEW_KEY_DIR")" "555"
  check "conductor is given the mounted path" "${CONDUCTOR_REVIEW_APP_KEY_PATH:-}" "$MOUNTED"
  [[ ! -e "$HOME/.config/review-app/private-key.pem" ]] && ok "the old copy of the review key is deleted" || bad "the old copy of the review key is deleted"
  chmod 0755 "$CONDUCTOR_REVIEW_KEY_DIR"
  rm -rf "$SANDBOX"
)

(
  mounted_review_sandbox
  chmod 0644 "$MOUNTED"; printf 'not a key\n' > "$MOUNTED"
  not_ready_case "a broken mounted key" "not a usable private key"
  rm -rf "$SANDBOX"
)

(
  mounted_review_sandbox
  rm -f "$MOUNTED"
  not_ready_case "no key in the mount" "REVIEW_GITHUB_APP_PRIVATE_KEY"
  export REVIEW_GITHUB_APP_PRIVATE_KEY=from-the-environment
  not_ready_case "a key in the environment only" "missing or not readable"
  [[ ! -e "$MOUNTED" ]] && ok "and nothing is written to the mount" || bad "and nothing is written to the mount"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  export CONDUCTOR_REVIEW_SETTINGS_SRC="${SANDBOX}/missing.json"
  not_ready_case "missing settings" "missing.json is missing"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  rm -f "${SANDBOX}/agents/reviewer.md"
  not_ready_case "missing reviewer agent" "reviewer.md is missing"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  chmod 0777 "$SANDBOX"
  not_ready_case "a world-writable data directory" "sticky bit"
  chmod 1777 "$SANDBOX"
  configure_review_identity >/dev/null 2>&1
  [[ -f "${REVIEW_DIR}/ready" ]] && ok "the sticky bit makes it safe" || bad "the sticky bit makes it safe"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  unset CONDUCTOR_REVIEW_SKIP_SWITCH_CHECK
  export CONDUCTOR_REVIEW_SWITCH="${SANDBOX}/switch"
  printf '#!/bin/sh\necho 1000\n' > "${SANDBOX}/switch"; chmod 0755 "${SANDBOX}/switch"
  not_ready_case "a switch that does not switch" "cannot switch to uid 1001"
  REVIEW_UID="$(id -u)"
  printf '#!/bin/sh\necho %s\n' "$REVIEW_UID" > "${SANDBOX}/switch"
  not_ready_case "a missing checkouts directory" "checkouts is missing or not owned"
  mkdir -p "${SANDBOX}/review/checkouts"
  configure_review_identity >/dev/null 2>&1
  [[ -f "${REVIEW_DIR}/ready" ]] && ok "a switch that reaches the reviewer uid is accepted" || bad "a switch that reaches the reviewer uid is accepted"
  rm -rf "$SANDBOX"
)

(
  review_sandbox
  configure_review_identity >/dev/null 2>&1
  dir="$REVIEW_DIR"
  [[ -f "${dir}/ready" ]] && ok "a configured reviewer app is ready" || bad "a configured reviewer app is ready"
  [[ ! -e "${dir}/not-ready" ]] && ok "and has no not-ready reason" || bad "and has no not-ready reason"
  check "the bot login is read from the app" "$(cat "${dir}/bot-login" 2>/dev/null)" "annette-review[bot]"
  check "the identity directory is read-only for the reviewer" "$(stat -c %a "$dir")" "755"
  check "the review root is not writable by others" "$(stat -c %a "${SANDBOX}/review")" "755"
  check "the gitconfig does not widen safe.directory" "$(git config --file "${dir}/gitconfig" --get-all safe.directory | wc -l | tr -d ' ')" "0"
  check "the reviewer's home is writable by it" "$(stat -c %a "${SANDBOX}/review/home")" "777"
  check "the agent's home is private" "$(stat -c %a "$HOME")" "700"
  check "mcp starts through the token wrapper, not with app credentials" \
    "$(jq -r '.mcpServers.github | [.command] + .args | join(" ")' "${dir}/mcp.json")" \
    "/usr/local/bin/conductor-review-github-mcp ${dir}/token stdio --toolsets context,repos,pull_requests,issues"
  [[ ! -e "${dir}/private-key.pem" && ! -e "${dir}/app.env" ]] && ok "the identity holds no private key and no app.env" || bad "the identity holds no private key and no app.env"
  check "the key is conductor's own, 0600" "$(stat -c %a "$CONDUCTOR_REVIEW_APP_KEY_PATH")" "600"
  check "in a directory only conductor enters" "$(stat -c %a "$(dirname "$CONDUCTOR_REVIEW_APP_KEY_PATH")")" "700"
  [[ -z "$(grep -rl 'PRIVATE KEY' "${SANDBOX}/review" 2>/dev/null)" ]] && ok "no file under the review root holds a key" || bad "no file under the review root holds a key"
  check "the session's token file is written" "$(cat "${dir}/token")" "ghs_stub"
  check "linear in mcp.json prefers the optional read-only key" \
    "$(jq -r '.mcpServers.linear.headers.Authorization' "${dir}/mcp.json")" "Bearer lin-read-key"
  check "git reads the token file" \
    "$(git config --file "${dir}/gitconfig" --get-all credential.https://github.com.helper)" \
    "/usr/local/bin/conductor-review-git-credential ${dir}/token"
  jq -e '.permissions.deny | index("Bash(git:*)")' "${dir}/settings.json" >/dev/null \
    && ok "the settings deny raw git" || bad "the settings deny raw git"
  jq -e '.permissions.allow | map(select(startswith("Bash(gh api"))) | length == 0' "${dir}/settings.json" >/dev/null \
    && ok "the settings allow no gh api" || bad "the settings allow no gh api"
  for ev in UserPromptSubmit Stop SessionStart SessionEnd; do
    jq -e --arg ev "$ev" '.hooks[$ev][0].hooks[0].command == "/usr/local/bin/conductor hook"' "${dir}/settings.json" >/dev/null \
      && ok "the session reports ${ev}" || bad "the session reports ${ev}"
  done
  [[ -f "${SANDBOX}/review/home/.claude/agents/reviewer.md" ]] && ok "the reviewer agent is in its own home" || bad "the reviewer agent is in its own home"
  jq -e '.hasCompletedOnboarding == true' "${SANDBOX}/review/home/.claude.json" >/dev/null \
    && ok "the reviewer's Claude is onboarded" || bad "the reviewer's Claude is onboarded"

  out="$(HOME="${SANDBOX}/review/home" GITHUB_APP_PRIVATE_KEY=author-key GITHUB_APP_ID=1 GITHUB_TOKEN=author-token LINEAR_API_KEY=k \
          CONDUCTOR_REVIEW_IDENTITY_DIR="$dir" bash "${HERE}/review-session.sh" env)"
  grep -q '^GITHUB_APP_PRIVATE_KEY=' <<<"$out" && bad "the author key is dropped" || ok "the author key is dropped"
  grep -q '^GITHUB_TOKEN=' <<<"$out" && bad "the author token is dropped" || ok "the author token is dropped"
  grep -q '^LINEAR_API_KEY=' <<<"$out" && bad "the Linear key is dropped" || ok "the Linear key is dropped"
  grep -qE "^GITHUB_APP_(ID|INSTALLATION_ID|PRIVATE_KEY)" <<<"$out" && bad "no app credential is set for the session"  || ok "no app credential is set for the session"
  grep -q '^GH_TOKEN=' <<<"$out" && bad "no token sits in the session environment" || ok "no token sits in the session environment"
  grep -q "^GIT_CONFIG_GLOBAL=${dir}/gitconfig$" <<<"$out" && ok "git gets the reviewer config" || bad "git gets the reviewer config"
  check "the probe answers with the uid" "$(bash "${HERE}/review-session.sh" --probe)" "$(id -u)"

  mkdir -p "${SANDBOX}/review/identity" && printf 'stale' > "${dir}/private-key.pem" && printf 'x' > "${dir}/app.env"
  configure_review_identity >/dev/null 2>&1
  [[ ! -e "${dir}/private-key.pem" && ! -e "${dir}/app.env" ]] && ok "a key and app.env left by an older version are deleted at startup" || bad "a key and app.env left by an older version are deleted at startup"
  STUB_PERMISSIONS='{"contents":"write","pull_requests":"write"}' configure_review_identity >/dev/null 2>&1
  [[ ! -e "${dir}/ready" ]] && grep -q "more than Contents read" "${dir}/not-ready" \
    && ok "a token with contents write is not ready" || bad "a token with contents write is not ready"
  export REVIEW_GITHUB_APP_PRIVATE_KEY="not a key"
  configure_review_identity >/dev/null 2>&1
  [[ ! -e "${dir}/ready" ]] && ok "a broken key is not ready" || bad "a broken key is not ready"
  CONDUCTOR_REVIEW_IDENTITY_DIR="$dir" bash "${HERE}/review-session.sh" true 2>/dev/null \
    && bad "the session script refuses an unprepared identity" || ok "the session script refuses an unprepared identity"
  CONDUCTOR_REVIEW_IDENTITY_DIR="$dir" bash "${HERE}/review-launch.sh" true 2>/dev/null \
    && bad "the launcher refuses an unprepared identity" || ok "the launcher refuses an unprepared identity"
  rm -rf "$SANDBOX"
)

printf '== MCP connectivity check ==\n'

(
  new_sandbox; init_layout >/dev/null
  mkdir -p "$REPO_DIR" "${SANDBOX}/bin"
  # Like Claude Code 2.1.355: a stdio server is only started in a trusted folder.
  cat > "${SANDBOX}/bin/claude" <<STUB
#!/usr/bin/env bash
[[ "\$*" == "mcp list" ]] || exit 0
printf 'linear: https://mcp.linear.app/mcp (HTTP) - ✔ Connected\n'
if [[ "\$PWD" == "${REPO_DIR}" ]]; then
  printf 'github: github-mcp-server stdio - ✔ Connected\n'
else
  printf 'github: github-mcp-server stdio - - Not checked (folder not trusted; run claude here)\n'
fi
STUB
  chmod +x "${SANDBOX}/bin/claude"
  out="$(cd / && PATH="${SANDBOX}/bin:$PATH" check_mcp 2>&1)"; rc=$?
  [[ $rc -eq 0 ]] && ok "the MCP check runs claude from the trusted repo, not the working directory" \
    || bad "the MCP check runs claude from the trusted repo, not the working directory" "$out"
  rm -rf "$SANDBOX"
)

printf '== author app login ==\n'

(
  new_sandbox; init_layout >/dev/null
  review_stub_helper "${SANDBOX}/helper"
  export GITHUB_APP_CREDENTIAL_HELPER="${SANDBOX}/helper" GITHUB_MODE=app
  unset CONDUCTOR_AUTHOR_BOT_LOGIN
  read_author_bot_login >/dev/null 2>&1
  check "the author bot login comes from the app" "${CONDUCTOR_AUTHOR_BOT_LOGIN:-}" "annette-review[bot]"
  export CONDUCTOR_AUTHOR_BOT_LOGIN="override[bot]"
  read_author_bot_login >/dev/null 2>&1
  check "the override wins" "$CONDUCTOR_AUTHOR_BOT_LOGIN" "override[bot]"
  unset CONDUCTOR_AUTHOR_BOT_LOGIN
  export GITHUB_APP_CREDENTIAL_HELPER=/nonexistent
  out="$(read_author_bot_login 2>&1)"
  grep -q "CONDUCTOR_AUTHOR_BOT_LOGIN" <<<"$out" && ok "a failed read warns and names the override" || bad "a failed read warns and names the override" "$out"
  rm -rf "$SANDBOX"
)

printf '== the isolation test runs only in its sandbox ==\n'

(
  new_sandbox
  mkdir -p "${SANDBOX}/home/.config/github-app" "${SANDBOX}/data/review/identity" "${SANDBOX}/tmp"
  printf 'real key\n' > "${SANDBOX}/home/.config/github-app/private-key.pem"
  printf 'real settings\n' > "${SANDBOX}/home/.claude.json"
  printf 'real token\n' > "${SANDBOX}/data/review/identity/token"
  listing() { find "$SANDBOX" -printf '%p %y %m %s %T@\n' | sort; find "$SANDBOX" -type f -exec sha256sum {} + | sort; }
  before="$(listing)"
  for value in "" 0; do
    out="$(HOME="${SANDBOX}/home" TMPDIR="${SANDBOX}/tmp" CONDUCTOR_DATA_DIR="${SANDBOX}/data" REVIEW_TEST_DATA="${SANDBOX}/data" \
      REVIEW_ISOLATION_SANDBOX="$value" bash "${HERE}/review-isolation-test.sh" 2>&1)"; rc=$?
    check "REVIEW_ISOLATION_SANDBOX='${value}' exits 2" "$rc" "2"
    check "with one line" "$(wc -l <<<"$out" | tr -d ' ')" "1"
    grep -q "docker run .*REVIEW_ISOLATION_SANDBOX=1" <<<"$out" && ok "that names the docker command" || bad "that names the docker command" "$out"
    check "and nothing is created or changed" "$(listing)" "$before"
  done
  rm -rf "$SANDBOX"
)

passed=$( [[ -f "${TALLY}/pass" ]] && wc -l < "${TALLY}/pass" || echo 0 )
failed=$( [[ -f "${TALLY}/fail" ]] && wc -l < "${TALLY}/fail" || echo 0 )
printf '\n%d passed, %d failed\n' "$passed" "$failed"
if [[ "$failed" -ne 0 ]]; then
  printf 'failing checks:\n'
  sed 's/^/  - /' "${TALLY}/fail"
  exit 1
fi
# A suite that asserts nothing must not read as success.
if [[ "$passed" -eq 0 ]]; then
  printf 'no checks ran — treating as failure\n' >&2
  exit 1
fi
