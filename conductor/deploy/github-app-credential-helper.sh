#!/usr/bin/env bash
#
# Git credential helper that mints a GitHub App installation token on demand.
#
# Why a helper rather than a token in the environment: an App installation
# token lives for one hour. A token minted at container start would work for
# the first agent run and then fail every push for the rest of the pod's life —
# the silent-expiry failure this whole deployment keeps trying to design out.
# Git invokes a credential helper for each authenticated operation, so the
# helper can always hand over something currently valid.
#
# This helper does no caching of its own. The entrypoint chains git's built-in
# `credential-cache` in front of it, which holds the token in a daemon's
# memory rather than on disk — so a live credential never lands on the
# PersistentVolume, which an earlier disk-cache version of this script did.
# Minting per call is cheap enough that the only real gains are latency and
# fewer network calls to fail on, and the daemon provides both.
#
# Installed by the entrypoint as:
#   git config --global credential.https://github.com.helper <this script>
#
# Git protocol: read key=value lines on stdin until a blank line, then print
# the credentials as key=value lines. Only `get` returns anything; `store` and
# `erase` exit quietly, because this helper holds no state — the chained
# `credential-cache` owns both, and git sends `erase` to it on rejection.
#
# No `set -x`, ever: the private key and the minted token both pass through here.
set -euo pipefail

APP_ID="${GITHUB_APP_ID:-}"
INSTALLATION_ID="${GITHUB_APP_INSTALLATION_ID:-}"
KEY_PATH="${GITHUB_APP_PRIVATE_KEY_PATH:-}"
API="${GITHUB_API_URL:-https://api.github.com}"

# `token` mints an installation token and prints GitHub's whole answer
# (`token`, `expires_at`, `permissions`) as JSON, so conductor can check what
# the token may do before it hands the token on. `GITHUB_APP_PERMISSIONS`, a
# JSON object, limits any minted token to that subset of the app's permissions.
#
# `app-slug` prints the app's slug (`GET /app`), from which its bot login
# `<slug>[bot]` follows; the entrypoint uses it for the reviewer app.
# Otherwise only `get` produces output. `store` and `erase` are stateless
# no-ops here: the chained credential-cache holds the token, and git sends
# `erase` to it when a credential is rejected.
mode="${1:-}"
[[ "$mode" == "get" || "$mode" == "app-slug" || "$mode" == "token" ]] || exit 0

if [[ "$mode" == "get" ]]; then
  # Drain stdin. Git will wait on us otherwise, and the host it is asking
  # about is worth checking: this helper must only ever answer for github.com.
  host=""
  while IFS= read -r line; do
    [[ -z "$line" ]] && break
    case "$line" in
      host=*) host="${line#host=}" ;;
    esac
  done

  # Declining by printing nothing is the correct protocol response, and keeps
  # the token from being handed to some other host if a remote is ever changed.
  [[ "$host" == "github.com" ]] || exit 0
fi

for required in APP_ID INSTALLATION_ID; do
  if [[ -z "${!required}" ]]; then
    echo "github-app-credential-helper: ${required} is not set" >&2
    exit 1
  fi
done
if [[ -z "$KEY_PATH" ]]; then
  echo "github-app-credential-helper: GITHUB_APP_PRIVATE_KEY_PATH is not set" >&2
  exit 1
fi
if [[ ! -r "$KEY_PATH" ]]; then
  echo "github-app-credential-helper: cannot read ${KEY_PATH}" >&2
  exit 1
fi

b64url() { openssl base64 -A | tr '+/' '-_' | tr -d '='; }

now="$(date +%s)"
# iat backdated 60s to tolerate clock skew between the pod and GitHub; exp well
# inside the 10 minute maximum GitHub accepts for an App JWT.
header="$(printf '{"alg":"RS256","typ":"JWT"}' | b64url)"
payload="$(printf '{"iat":%d,"exp":%d,"iss":"%s"}' "$((now - 60))" "$((now + 540))" "$APP_ID" | b64url)"
signature="$(printf '%s.%s' "$header" "$payload" | openssl dgst -sha256 -sign "$KEY_PATH" | b64url)"
jwt="${header}.${payload}.${signature}"

if [[ "$mode" == "app-slug" ]]; then
  app="$(curl -fsS \
    -H "Authorization: Bearer ${jwt}" \
    -H "Accept: application/vnd.github+json" \
    "${API}/app" 2>/dev/null)" || {
      echo "github-app-credential-helper: reading the app failed" >&2
      exit 1
    }
  slug="$(printf '%s' "$app" | jq -r '.slug // empty')"
  [[ -n "$slug" ]] || { echo "github-app-credential-helper: the app has no slug" >&2; exit 1; }
  printf '%s\n' "$slug"
  exit 0
fi

body='{}'
if [[ -n "${GITHUB_APP_PERMISSIONS:-}" ]]; then
  body="$(jq -cn --argjson permissions "$GITHUB_APP_PERMISSIONS" '{permissions: $permissions}')" || {
    echo "github-app-credential-helper: GITHUB_APP_PERMISSIONS is not a JSON object" >&2
    exit 1
  }
fi

response="$(curl -fsS -X POST \
  -H "Authorization: Bearer ${jwt}" \
  -H "Accept: application/vnd.github+json" \
  -H "Content-Type: application/json" \
  -d "$body" \
  "${API}/app/installations/${INSTALLATION_ID}/access_tokens" 2>&1)" || {
    # Deliberately not echoing $response: it is an API error body, but this
    # path is one typo away from carrying a credential into the log.
    echo "github-app-credential-helper: minting an installation token failed" >&2
    exit 1
  }

token="$(printf '%s' "$response" | jq -r '.token // empty')"
if [[ -z "$token" ]]; then
  echo "github-app-credential-helper: response contained no token" >&2
  exit 1
fi

if [[ "$mode" == "token" ]]; then
  printf '%s\n' "$response" | jq -c '{token, expires_at, permissions}'
  exit 0
fi

# x-access-token is the username GitHub expects for an installation token.
printf 'username=x-access-token\n'
printf 'password=%s\n' "$token"
