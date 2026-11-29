#!/usr/bin/env bash
#
# The second half of starting a review session. It runs as the reviewer uid
# (1001), started by conductor-review-switch with a clean environment, and
# execs the command it was given (Claude).
#
# The session therefore has none of the agent's credentials and cannot read
# them: the agent's home, its GitHub App key and credential cache, and the
# environment of conductor are all uid 1000's. What it has is the reviewer
# identity directory (app.env, private-key.pem, gitconfig, mcp.json,
# settings.json), and the reviewer app's token is minted by the wrappers per
# call, not kept in the environment. The reviewer app's Contents permission is
# read-only, so a push fails at GitHub even if one were attempted.
#
# No `set -x`, ever.
set -euo pipefail

# What the entrypoint runs through conductor-review-switch to prove the uid
# switch works, before the identity is declared ready.
if [[ "${1:-}" == "--probe" ]]; then
  id -u
  exit 0
fi

# The checkout is created and removed here, as the reviewer uid, so that the
# directory and everything in it belong to it and the agent uid can read but
# never change what is reviewed. conductor-review-switch validated the
# arguments (slug, owner/name, commit) before it got here; they are checked
# again because this file is also readable as a plain script.
checkouts="${CONDUCTOR_REVIEW_CHECKOUTS:-}"

# Removal needs neither the identity nor the app key, so closing a review set
# works while the identity is not ready.
if [[ "${1:-}" == "--remove" ]]; then
  [[ $# -eq 2 && "$2" =~ ^[a-z0-9][a-z0-9-]{0,62}$ ]] || { echo "review-session: bad --remove arguments" >&2; exit 1; }
  if [[ -d "$checkouts" ]]; then
    [[ -O "$checkouts" && ! -L "$checkouts" ]] || { echo "review-session: ${checkouts} is not owned by uid $(id -u)" >&2; exit 1; }
    rm -rf "${checkouts:?}/${2}" "${checkouts:?}/.${2}.staging"
  fi
  exit 0
fi

dir="${CONDUCTOR_REVIEW_IDENTITY_DIR:-}"
if [[ -z "$dir" || ! -f "${dir}/ready" ]]; then
  echo "review-session: the reviewer identity is not ready (${dir:-unset})" >&2
  exit 1
fi
[[ $# -gt 0 ]] || { echo "review-session: no command given" >&2; exit 1; }
[[ "$(id -u)" != "0" ]] || { echo "review-session: refusing to run as root" >&2; exit 1; }

# shellcheck source=/dev/null
. "${dir}/app.env"

unset GITHUB_APP_PRIVATE_KEY GITHUB_TOKEN GH_TOKEN \
  REVIEW_GITHUB_APP_PRIVATE_KEY REVIEW_LINEAR_CLIENT_ID REVIEW_LINEAR_CLIENT_SECRET \
  LINEAR_API_KEY GITHUB_WEBHOOK_SECRET HOOKDECK_API_KEY DATABASE_URL

export GITHUB_APP_ID="$REVIEW_APP_ID"
export GITHUB_APP_INSTALLATION_ID="$REVIEW_INSTALLATION_ID"
export GITHUB_APP_PRIVATE_KEY_PATH="${dir}/private-key.pem"
export GIT_CONFIG_GLOBAL="${dir}/gitconfig"
unset REVIEW_APP_ID REVIEW_INSTALLATION_ID

mkdir -p "${HOME}/.cache/git-review"
chmod 0700 "${HOME}/.cache/git-review"

checkout_root() {
  [[ -n "$checkouts" && "$checkouts" == /* ]] || { echo "review-session: CONDUCTOR_REVIEW_CHECKOUTS is not set" >&2; exit 1; }
  umask 022
  [[ -d "$checkouts" && -O "$checkouts" && ! -L "$checkouts" ]] \
    || { echo "review-session: ${checkouts} is missing or not owned by uid $(id -u) (the chart's init container creates it)" >&2; exit 1; }
}

if [[ "$1" == "--checkout" ]]; then
  [[ $# -eq 4 && "$2" =~ ^[a-z0-9][a-z0-9-]{0,62}$ && "$3" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ \
     && "$4" =~ ^([0-9a-f]{40}|[0-9a-f]{64})$ ]] || { echo "review-session: bad --checkout arguments" >&2; exit 1; }
  slug="$2" repo="$3" commit="$4"
  checkout_root
  dest="${checkouts}/${slug}"
  staging="${checkouts}/.${slug}.staging"
  rm -rf "$dest" "$staging"
  export GIT_CONFIG_NOSYSTEM=1 GIT_TERMINAL_PROMPT=0
  git=(/usr/bin/git -c core.hooksPath=/dev/null -c http.lowSpeedLimit=1000 -c http.lowSpeedTime=60)
  mkdir "$staging"
  cleanup() { rm -rf "$staging"; }
  trap cleanup EXIT
  cd "$staging"
  "${git[@]}" init --quiet
  "${git[@]}" remote add origin "https://github.com/${repo}.git"
  if ! timeout -k 5 120 "${git[@]}" fetch --quiet --no-tags origin "$commit" 2>/dev/null; then
    timeout -k 5 150 "${git[@]}" fetch --quiet --no-tags origin '+refs/heads/*:refs/remotes/origin/*' '+refs/pull/*/head:refs/remotes/origin/pull/*'
  fi
  "${git[@]}" checkout --quiet --detach "$commit"
  head="$("${git[@]}" rev-parse HEAD)"
  [[ "$head" == "$commit" ]] || { echo "review-session: the clone is at ${head} after checking out ${commit}" >&2; exit 1; }
  mkdir -m 0755 .review
  cd /
  mv "$staging" "$dest"
  trap - EXIT
  exit 0
fi

# Claude Code asks whether to trust each folder, and trust on /data/worktrees
# (set by the entrypoint) does not carry over to the review's own checkout. A
# review never answers the prompt, so its SessionStart never came and conductor
# killed it after 60 s. Trust the folder this session runs in.
claude_json="${HOME}/.claude.json"
if [[ ! -s "$claude_json" ]] || ! jq empty "$claude_json" >/dev/null 2>&1; then
  printf '{}\n' > "$claude_json"
fi
trust_tmp="$(mktemp "${HOME}/.claude.json.XXXXXX")"
if jq --arg p "$PWD" '.projects[$p] = ((.projects[$p] // {}) | .hasTrustDialogAccepted = true)' \
     "$claude_json" > "$trust_tmp"; then
  chmod 0666 "$trust_tmp"
  mv -f "$trust_tmp" "$claude_json"
else
  rm -f "$trust_tmp"
  echo "review-session: could not mark ${PWD} as trusted in ${claude_json}" >&2
fi

exec "$@"
