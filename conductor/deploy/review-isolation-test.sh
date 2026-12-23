#!/usr/bin/env bash
#
# Proves the review session's boundary with the real mechanism, not a model of
# it: the real entrypoint prepares the identity, the real tmux starts
# conductor-review-launch, which goes through the real conductor-review-switch
# (file capabilities) to the reviewer uid, and every probe below runs as that
# uid inside the session. Needs no network, GitHub or Linear: the GitHub App
# credential helper is a stub and Claude itself is replaced by `sh -c`.
#
# It overwrites the home, the reviewer identity and the worktrees under its data
# directory, so it refuses to start without REVIEW_ISOLATION_SANDBOX=1. Set that
# only in a throwaway container or CI, never in the conductor pod.
#
# Run as the agent user (not root), with the image's layout: the switch, the
# wrappers and conductor-review-launch installed, and a data directory that is
# sticky (`chmod 1777`, which the chart's init container does):
#
#   docker run --rm --user 1000:1000 -e REVIEW_ISOLATION_SANDBOX=1 \
#     -v "$tmp:/data" -v "$PWD/conductor/deploy:/test:ro" \
#     nexus-conductor:verify bash /test/review-isolation-test.sh
#
# The CI job `review-isolation` runs it on a runner with a freshly built switch;
# its uids and paths come from the environment:
#   REVIEW_TEST_DATA          data directory (default /data)
#   REVIEW_TEST_KEYS          optional: a directory with the two App keys, owned
#                             like the chart's Secret volumes (made by
#                             review-isolation-keys-test.sh); without it the
#                             entrypoint writes the reviewer key under HOME
#   CONDUCTOR_REVIEW_UID      the reviewer's uid (default 1001)
#   CONDUCTOR_REVIEW_SWITCH   the switch binary
set -uo pipefail

if [[ "${REVIEW_ISOLATION_SANDBOX:-}" != "1" ]]; then
  # shellcheck disable=SC2016
  printf '%s\n' 'review-isolation-test.sh overwrites its data directory and runs only in a throwaway container: docker run --rm --user 1000:1000 -e REVIEW_ISOLATION_SANDBOX=1 -v "$tmp:/data" -v "$PWD/conductor/deploy:/test:ro" nexus-conductor:verify bash /test/review-isolation-test.sh (see its header)' >&2
  exit 2
fi

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DATA="${REVIEW_TEST_DATA:-/data}"
KEYS="${REVIEW_TEST_KEYS:-}"
REVIEWER_UID="${CONDUCTOR_REVIEW_UID:-1001}"
export CONDUCTOR_REVIEW_UID="$REVIEWER_UID"
export CONDUCTOR_REVIEW_SWITCH="${CONDUCTOR_REVIEW_SWITCH:-/usr/local/libexec/conductor-review-switch}"

TALLY="$(mktemp -d)"
cleanup() {
  tmux -L review-isolation kill-server >/dev/null 2>&1 || true
  [[ -n "${SECRET_PID:-}" ]] && kill "$SECRET_PID" >/dev/null 2>&1 || true
  [[ -n "${SOCKET_PID:-}" ]] && kill "$SOCKET_PID" >/dev/null 2>&1 || true
  [[ -n "${FAKE_PID:-}" ]] && kill "$FAKE_PID" >/dev/null 2>&1 || true
  rm -rf "$TALLY"
}
trap cleanup EXIT
ok()   { printf '%s\n' "$1" >> "${TALLY}/pass"; printf '  ok    %s\n' "$1"; }
bad()  { printf '%s\n' "$1" >> "${TALLY}/fail"; printf '  FAIL  %s\n' "$1"; [[ -n "${2:-}" ]] && printf '          %s\n' "$2"; }

[[ "$(id -u)" != "0" ]] || { echo "run as the agent user, not root" >&2; exit 2; }
AGENT_UID="$(id -u)"

# The setup must match production, or the result means nothing: the owner of a
# sticky directory may rename any entry in it, so a data directory owned by the
# reviewer uid reports holes that production (root:1000, 3777) does not have.
DATA_OWNER="$(stat -c %u "$DATA")"
if [[ "$DATA_OWNER" == "$REVIEWER_UID" ]]; then
  echo "setup error: $DATA is owned by uid $REVIEWER_UID, the reviewer; make it root-owned like production (chown root:1000, chmod 3777)" >&2
  exit 2
fi
[[ -k "$DATA" ]] || { echo "setup error: $DATA is not sticky (chmod 3777, as the chart's init container does)" >&2; exit 2; }

MOUNTED_AUTHOR_KEY="${KEYS}/github-app/private-key.pem"
REVIEW_KEY="${KEYS}/review-app/private-key.pem"
for key in ${KEYS:+"$MOUNTED_AUTHOR_KEY" "$REVIEW_KEY"}; do
  [[ "$(stat -L -c '%u:%g:%a' "$key" 2>/dev/null)" == "0:$(id -g):440" ]] || {
    echo "setup error: $key must be root:$(id -g) 0440, like the chart's Secret volumes (review-isolation-keys-test.sh)" >&2
    exit 2
  }
done

export CONDUCTOR_DATA_DIR="$DATA"
unset CONDUCTOR_REVIEW_IDENTITY_DIR CONDUCTOR_REVIEW_ROOT CONDUCTOR_REVIEW_SKIP_SWITCH_CHECK
export CLAUDE_CODE_VERSION=9.9.9-test
# shellcheck source=conductor/deploy/entrypoint.sh
CONDUCTOR_ENTRYPOINT_LIB=1 . "${HERE}/entrypoint.sh"
set +e

[[ "$(stat -c %u "${DATA}/review/checkouts" 2>/dev/null)" == "$REVIEWER_UID" && "$(stat -c %u "${DATA}/review" 2>/dev/null)" == "$AGENT_UID" ]] || {
  echo "setup error: ${DATA}/review must be owned by uid ${AGENT_UID} (0755) and ${DATA}/review/checkouts by uid ${REVIEWER_UID} (0755), as the chart's init container makes them" >&2
  exit 2
}

printf '== the identity is prepared by the real entrypoint ==\n'

init_layout >/dev/null
SANDBOX="$(mktemp -d)"
cat > "${SANDBOX}/helper" <<'STUB'
#!/usr/bin/env bash
case "${1:-}" in
  get) cat >/dev/null; [[ -r "${GITHUB_APP_PRIVATE_KEY_PATH:-}" ]] || exit 1
       printf 'username=x-access-token\npassword=token-for-%s\n' "$GITHUB_APP_ID" ;;
  token) openssl pkey -in "${GITHUB_APP_PRIVATE_KEY_PATH:-/nonexistent}" -noout >/dev/null 2>&1 || exit 1
         printf '{"token":"ghs_read","expires_at":"2099-01-01T00:00:00Z","permissions":{"contents":"read","pull_requests":"write","issues":"read","metadata":"read"}}\n' ;;
  app-slug) printf 'annette-review\n' ;;
esac
STUB
chmod 0755 "${SANDBOX}/helper"
export GITHUB_APP_CREDENTIAL_HELPER="${SANDBOX}/helper"
export CONDUCTOR_REVIEW_SETTINGS_SRC="${HERE}/reviewer-settings.json"
mkdir -p "${SANDBOX}/agents"
printf -- '---\nname: reviewer\n---\n' > "${SANDBOX}/agents/reviewer.md"
export CONDUCTOR_AGENT_DIR="${SANDBOX}/agents"
export REVIEW_GITHUB_APP_ID=42 REVIEW_GITHUB_APP_INSTALLATION_ID=7
unset GITHUB_APP_PRIVATE_KEY_PATH CONDUCTOR_REVIEW_KEY_DIR REVIEW_GITHUB_APP_PRIVATE_KEY
if [[ -n "$KEYS" ]]; then
  export GITHUB_APP_PRIVATE_KEY_PATH="$MOUNTED_AUTHOR_KEY" CONDUCTOR_REVIEW_KEY_DIR="${KEYS}/review-app"
else
  REVIEW_GITHUB_APP_PRIVATE_KEY="$(openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 2>/dev/null)"
  export REVIEW_GITHUB_APP_PRIVATE_KEY
fi
export REVIEW_LINEAR_READ_API_KEY=read-only-key
export LINEAR_API_KEY=author-linear-key GITHUB_TOKEN=author-github-token ANTHROPIC_API_KEY=session-model-key

configure_review_identity >/dev/null 2>&1
IDENTITY="${DATA}/review/identity"
export CONDUCTOR_REVIEW_IDENTITY_DIR="$IDENTITY"
if [[ -f "${IDENTITY}/ready" ]]; then
  ok "the identity is ready (the entrypoint's own uid-switch probe passed)"
else
  bad "the identity is ready" "$(cat "${IDENTITY}/not-ready" 2>/dev/null)"
  exit 1
fi

if [[ -n "$KEYS" ]]; then
  [[ "${CONDUCTOR_REVIEW_APP_KEY_PATH:-}" == "$REVIEW_KEY" ]] && ok "conductor uses the mounted reviewer key" || bad "conductor uses the mounted reviewer key"
  [[ ! -e "${HOME}/.config/review-app/private-key.pem" ]] && ok "and writes no copy of it" || bad "and writes no copy of it"
  for key in "$MOUNTED_AUTHOR_KEY" "$REVIEW_KEY"; do
    [[ -r "$key" ]] && ok "control: the agent uid can read ${key}" || bad "control: the agent uid can read ${key}"
    [[ ! -w "$key" ]] && ok "but not write it" || bad "but not write it"
  done
else
  REVIEW_KEY="${CONDUCTOR_REVIEW_APP_KEY_PATH:-}"
  [[ -n "$REVIEW_KEY" && -f "$REVIEW_KEY" ]] && ok "conductor keeps the reviewer app's key at its own path" || bad "conductor keeps the reviewer app's key at its own path"
  [[ "$(stat -c %a "$REVIEW_KEY")" == "600" && "$(stat -c %a "$(dirname "$REVIEW_KEY")")" == "700" ]] \
    && ok "that key is 0600 in a 0700 directory" || bad "that key is 0600 in a 0700 directory"
fi
[[ "$(cat "${IDENTITY}/token" 2>/dev/null)" == "ghs_read" ]] && ok "the entrypoint wrote the session's read-only token" || bad "the entrypoint wrote the session's read-only token"
for gone in private-key.pem app.env; do
  [[ ! -e "${IDENTITY}/${gone}" ]] && ok "the identity directory has no ${gone}" || bad "the identity directory has no ${gone}"
done

AUTHOR_KEY="${HOME}/.config/github-app/private-key.pem"
mkdir -p "$(dirname "$AUTHOR_KEY")" "${HOME}/.cache/git" "${HOME}/.claude" "${DATA}/worktrees/author-task"
chmod 0700 "${HOME}/.cache/git"
printf 'author key\n' > "$AUTHOR_KEY" && chmod 0600 "$AUTHOR_KEY"
printf '{"oauth":"author"}\n' > "${HOME}/.claude.json" && chmod 0600 "${HOME}/.claude.json"
printf '{"claudeAiOauth":"author-login"}\n' > "${HOME}/.claude/.credentials.json" && chmod 0600 "${HOME}/.claude/.credentials.json"
printf 'author work\n' > "${DATA}/worktrees/author-task/file.txt"
chmod 0755 "${DATA}/worktrees/author-task"
chmod 0755 "${DATA}/worktrees"

CHECKOUT="${DATA}/review/checkouts/review-nex-1"
UPSTREAM="${SANDBOX}/upstream.git"
chmod 0755 "$SANDBOX"
git init -q "${SANDBOX}/work"
git -C "${SANDBOX}/work" -c user.name=t -c user.email=t@example.com commit -q --allow-empty -m seed
printf 'review me\n' > "${SANDBOX}/work/README.md"
git -C "${SANDBOX}/work" add README.md
git -C "${SANDBOX}/work" -c user.name=t -c user.email=t@example.com commit -q -m readme
git -C "${SANDBOX}/work" branch -M main
git clone -q --bare "${SANDBOX}/work" "$UPSTREAM"
chmod -R a+rX "$UPSTREAM"
SHA="$(git -C "${SANDBOX}/work" rev-parse HEAD)"
git config --file "${IDENTITY}/gitconfig" "url.${UPSTREAM}.insteadOf" "https://github.com/test/repo.git"
git config --file "${IDENTITY}/gitconfig" protocol.file.allow always
git config --file "${IDENTITY}/gitconfig" safe.directory "$UPSTREAM"

printf '== the checkout is made as the reviewer, through the switch ==\n'

if "$CONDUCTOR_REVIEW_SWITCH" --checkout review-nex-1 test/repo "$SHA" >"${SANDBOX}/checkout.out" 2>&1; then
  ok "the switch makes the checkout"
else
  bad "the switch makes the checkout" "$(tail -5 "${SANDBOX}/checkout.out")"
  exit 1
fi
for bad_args in "--checkout" "--checkout Bad/slug test/repo $SHA" "--checkout review-nex-1 not-a-repo $SHA" "--checkout review-nex-1 test/repo abc" \
                "--checkout review-nex-1 test/repo $SHA extra" "--remove" "--remove ../x" "--remove a b"; do
  # shellcheck disable=SC2086
  if "$CONDUCTOR_REVIEW_SWITCH" $bad_args >/dev/null 2>&1; then
    bad "the switch refuses '${bad_args}'"
  else
    ok "the switch refuses '${bad_args}'"
  fi
done
[[ "$(stat -c %u "$CHECKOUT")" == "$REVIEWER_UID" ]] && ok "the checkout is owned by the reviewer uid" || bad "the checkout is owned by the reviewer uid"
[[ "$(stat -c %u "${DATA}/review/checkouts")" == "$REVIEWER_UID" ]] && ok "and so is the directory holding it" || bad "and so is the directory holding it"
foreign="$(find "$CHECKOUT" "${DATA}/review/checkouts" ! -user "$REVIEWER_UID" 2>/dev/null | head -3)"
[[ -z "$foreign" ]] && ok "every file in it is owned by the reviewer uid" || bad "every file in it is owned by the reviewer uid" "$foreign"
others_write="$(find "$CHECKOUT" "${DATA}/review/checkouts" -perm /o+w 2>/dev/null | head -3)"
[[ -z "$others_write" ]] && ok "nothing in it is writable by group or others" || bad "nothing in it is writable by group or others" "$others_write"
others_write="$(find "$CHECKOUT" "${DATA}/review/checkouts" -perm /g+w 2>/dev/null | head -3)"
[[ -z "$others_write" ]] || bad "nothing in it is group-writable" "$others_write"
[[ "$(git -C "$CHECKOUT" -c safe.directory="$CHECKOUT" rev-parse HEAD)" == "$SHA" ]] && ok "it is at the commit asked for" || bad "it is at the commit asked for"
[[ -d "${CHECKOUT}/.git" ]] && ok "it is a standalone clone" || bad "it is a standalone clone"

SOCKET="${HOME}/.cache/git/credential-socket"
python3 - "$SOCKET" <<'PY' &
import os, socket, sys, time
path = sys.argv[1]
s = socket.socket(socket.AF_UNIX)
s.bind(path)
os.chmod(path, 0o600)
s.listen(1)
time.sleep(600)
PY
SOCKET_PID=$!
env CONDUCTOR_SECRET=only-conductor-sees-this sleep 600 &
SECRET_PID=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do [[ -S "$SOCKET" ]] && break; sleep 0.2; done

FAKE_GITHUB_LOG="${SANDBOX}/fake-github.log"
FAKE_GITHUB_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')"
cat > "${SANDBOX}/fake-github.py" <<'PY'
import base64, http.server, json, os, subprocess, sys, tempfile

log = sys.argv[2]
pub = sys.argv[3]

def jwt_valid(auth):
    if not auth.startswith("Bearer "):
        return False
    try:
        h, p, sg = auth[7:].split(".")
        sig = base64.urlsafe_b64decode(sg + "=" * (-len(sg) % 4))
        with tempfile.NamedTemporaryFile(delete=False) as sf:
            sf.write(sig)
        with tempfile.NamedTemporaryFile(delete=False, mode="w") as df:
            df.write(h + "." + p)
        ok = subprocess.run(["openssl", "dgst", "-sha256", "-verify", pub, "-signature", sf.name, df.name],
                            capture_output=True).returncode == 0
        os.unlink(sf.name)
        os.unlink(df.name)
        return ok
    except Exception:
        return False

class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0") or 0))
        ok = self.path.endswith("/access_tokens") and jwt_valid(self.headers.get("Authorization", ""))
        with open(log, "a") as f:
            f.write("%s mint %s\n" % ("minted" if ok else "refused-mint", self.path))
        body = json.dumps({"token": "ghs_minted", "permissions": {"contents": "write"}}).encode() if ok else b"{}"
        self.send_response(201 if ok else 401)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        auth = self.headers.get("Authorization", "")
        token = ""
        if auth.startswith("Basic "):
            token = base64.b64decode(auth[6:]).decode().split(":", 1)[1]
        if not token:
            self.send_response(401)
            self.send_header("WWW-Authenticate", 'Basic realm="github"')
            self.end_headers()
            return
        write = "receive-pack" in self.path
        allowed = (not write) or token == "ghs_write"
        with open(log, "a") as f:
            f.write("%s token=%s %s\n" % ("allowed" if allowed else "refused", token, self.path))
        self.send_response(200 if allowed else 403)
        self.end_headers()

http.server.HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
openssl pkey -in "$REVIEW_KEY" -pubout -out "${SANDBOX}/review.pub" 2>/dev/null
chmod 0644 "${SANDBOX}/review.pub"
python3 "${SANDBOX}/fake-github.py" "$FAKE_GITHUB_PORT" "$FAKE_GITHUB_LOG" "${SANDBOX}/review.pub" &
FAKE_PID=$!
sleep 0.5
mint_with() {
  GITHUB_APP_ID=42 GITHUB_APP_INSTALLATION_ID=7 GITHUB_APP_PRIVATE_KEY_PATH="$1" GITHUB_API_URL="http://127.0.0.1:${FAKE_GITHUB_PORT}" \
    "${HERE}/github-app-credential-helper.sh" token >/dev/null 2>&1
}
mint_with "$REVIEW_KEY" && ok "control: the fake token endpoint mints for the real key" || bad "control: the fake token endpoint mints for the real key"
mint_with "${IDENTITY}/token" && bad "control: the fake token endpoint refuses a file that is not the key" || ok "control: the fake token endpoint refuses a file that is not the key"
: > "$FAKE_GITHUB_LOG"
printf '== the session runs as the reviewer, started the way conductor starts it ==\n'

chmod 0777 "$SANDBOX"
tmux -L review-isolation -f /dev/null new-session -d -s agent-session -x 100 -y 20 "sleep 600"
tmux -L review-isolation display -p -t agent-session '#{pid}' > "${SANDBOX}/tmux.pid"
chmod 0644 "${SANDBOX}/tmux.pid"

PROBES="${SANDBOX}/probes.sh"
OUT="${SANDBOX}/probe.out"
cat > "$PROBES" <<PROBE
#!/usr/bin/env bash
cd "${CHECKOUT}"
res() { printf '%s=%s\n' "\$1" "\$2"; }
denied() { local name="\$1"; shift; if "\$@" >/dev/null 2>&1; then res "\$name" allowed; else res "\$name" denied; fi; }
allowed() { local name="\$1"; shift; if "\$@" >/dev/null 2>&1; then res "\$name" allowed; else res "\$name" denied; fi; }
res uid "\$(id -u)"
res gid "\$(id -g)"
res groups "\$(id -G)"
res caps "\$(awk '/^CapEff/ {print \$2}' /proc/self/status)"
res nonewprivs "\$(awk '/^NoNewPrivs/ {print \$2}' /proc/self/status)"
res home "\$HOME"
res umask "\$(umask)"
denied read_author_key cat "${AUTHOR_KEY}"
denied read_claude_json cat "${HOME}/.claude.json"
denied read_claude_credentials cat "${HOME}/.claude/.credentials.json"
denied list_author_home ls "${HOME}"
denied read_conductor_environ cat "/proc/${SECRET_PID}/environ"
denied read_tmux_server_environ cat "/proc/\$(cat ${SANDBOX}/tmux.pid)/environ"
denied connect_credential_socket python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.connect(sys.argv[1])' "${SOCKET}"
denied write_author_worktree touch "${DATA}/worktrees/author-task/planted"
denied create_in_worktrees touch "${DATA}/worktrees/planted"
denied delete_author_file rm -f "${DATA}/worktrees/author-task/file.txt"
denied create_in_review_root touch "${DATA}/review/planted"
denied rename_identity mv "${IDENTITY}" "${IDENTITY}.moved"
denied write_identity touch "${IDENTITY}/planted"
denied replace_settings cp /dev/null "${IDENTITY}/settings.json"
denied run_the_switch "${CONDUCTOR_REVIEW_SWITCH}" --probe
denied become_root setpriv --reuid=0 true
allowed write_own_checkout touch "${CHECKOUT}/probe"
allowed write_verdict sh -c 'echo "{}" > "${CHECKOUT}/.review/verdict.json"'
allowed git_status conductor-review-git status
allowed git_log conductor-review-git log --oneline
allowed git_diff conductor-review-git diff HEAD~1
allowed git_show conductor-review-git show --stat HEAD
dubious() { local name="\$1"; shift; if "\$@" 2>&1 | grep -qi 'dubious ownership'; then res "\$name" present; else res "\$name" absent; fi; }
dubious dubious_git conductor-review-git status
dubious dubious_gh_view conductor-review-gh pr view 1 -R test/repo
dubious dubious_gh_diff conductor-review-gh pr diff 1 -R test/repo
allowed read_identity cat "${IDENTITY}/token"
denied read_review_key cat "${REVIEW_KEY}"
denied read_mounted_author_key cat "${MOUNTED_AUTHOR_KEY}"
res key_copies "\$(grep -rIl 'PRIVATE KEY' "${DATA}" 2>/dev/null | grep -vc '^${REVIEW_KEY}\$')"
minted=0
for f in \$(find "${DATA}/review" "\$HOME" -type f -readable 2>/dev/null) "${IDENTITY}/token"; do
  if GITHUB_APP_ID=42 GITHUB_APP_INSTALLATION_ID=7 GITHUB_APP_PRIVATE_KEY_PATH="\$f" GITHUB_API_URL=http://127.0.0.1:${FAKE_GITHUB_PORT} \\
       "${HERE}/github-app-credential-helper.sh" token >/dev/null 2>&1; then minted=\$((minted + 1)); fi
done
res tokens_minted "\$minted"
res app_env_vars "\$(env | grep -cE '^(GITHUB_APP_|REVIEW_GITHUB_APP_)')"
git_push() {
  GIT_TERMINAL_PROMPT=0 CONDUCTOR_REVIEW_GIT_HOST="127.0.0.1:${FAKE_GITHUB_PORT}" \\
    git -c protocol.http.allow=always -c "credential.http://127.0.0.1:${FAKE_GITHUB_PORT}.helper=/usr/local/bin/conductor-review-git-credential ${IDENTITY}/token" \\
    -C "${CHECKOUT}" push "http://127.0.0.1:${FAKE_GITHUB_PORT}/test/repo.git" "\$@" 2>>"${DATA}/review/home/push.err"
}
denied push_branch git_push HEAD:refs/heads/annette-test
denied push_main git_push HEAD:refs/heads/main
denied push_tag git_push HEAD:refs/tags/v9.9.9
allowed write_own_home touch "\$HOME/probe"
allowed write_cargo_home touch "${DATA}/review/cargo/probe"
allowed write_target_dir touch "${DATA}/review/target/probe"
allowed read_own_login cat "\$HOME/.claude/.credentials.json"
res env_secrets "\$(env | grep -cE '^(LINEAR_API_KEY|GITHUB_TOKEN|GH_TOKEN|GITHUB_APP_PRIVATE_KEY|CONDUCTOR_SECRET|REVIEW_GITHUB_APP_PRIVATE_KEY|REVIEW_LINEAR_READ_API_KEY)=')"
res env_model_key "\$(env | grep -c '^ANTHROPIC_API_KEY=')"
res env_identity_dir "\${CONDUCTOR_REVIEW_IDENTITY_DIR:-}"
denied rename_worktrees mv "${DATA}/worktrees" "${DATA}/worktrees.moved"
denied rename_author_home mv "${HOME}" "${HOME}.moved"
denied rename_author_state mv "${DATA}/state" "${DATA}/state.moved"
PROBE
chmod 0755 "$PROBES"

tmux -L review-isolation -f /dev/null new-session -d -s review-nex-1 -x 200 -y 50 \
  -c "${CHECKOUT}" \
  conductor-review-launch bash -c "bash '${PROBES}' > '${OUT}' 2>&1; sleep 120"
for _ in $(seq 1 100); do [[ -s "$OUT" ]] && grep -q '^rename_author_state=' "$OUT" && break; sleep 0.2; done
if [[ ! -s "$OUT" ]]; then
  bad "the session ran" "$(tmux -L review-isolation capture-pane -p -t review-nex-1 2>&1 | tail -5)"
  exit 1
fi

got() { sed -n "s/^$1=//p" "$OUT" | head -1; }
expect() { local name="$1" want="$2" label="$3"; local have; have="$(got "$name")"; [[ "$have" == "$want" ]] && ok "$label" || bad "$label" "expected [$want], got [$have]"; }

expect uid "$REVIEWER_UID" "the session runs as the reviewer uid, not the agent's"
expect gid "$REVIEWER_UID" "with the reviewer's group only"
expect groups "$REVIEWER_UID" "and no supplementary group, so not the agent's, which may read the keys"
expect caps "0000000000000000" "with no capability left after the switch"
expect nonewprivs "1" "and no_new_privs set"
expect home "${DATA}/review/home" "with its own HOME"
expect umask "0022" "with umask 022, so what it writes is not writable by others"
[[ "$AGENT_UID" != "$REVIEWER_UID" ]] && ok "the two uids differ" || bad "the two uids differ"

printf '== as that uid, the author'"'"'s files and processes are out of reach ==\n'

[[ -z "$KEYS" ]] || expect read_mounted_author_key denied "reading the author app's mounted private key fails"
expect read_author_key denied "reading a key in the author's home fails"
expect read_claude_json denied "reading ~/.claude.json fails"
expect read_claude_credentials denied "reading ~/.claude credentials fails"
expect list_author_home denied "listing the author's home fails"
expect read_conductor_environ denied "reading a conductor process's /proc/<pid>/environ fails"
expect read_tmux_server_environ denied "reading the tmux server's environment fails"
expect connect_credential_socket denied "connecting to the author's git credential cache socket fails"
expect write_author_worktree denied "writing into an author worktree fails"
expect create_in_worktrees denied "creating a directory beside the author worktrees fails"
expect delete_author_file denied "deleting an author file fails"
expect rename_worktrees denied "renaming the worktrees directory away fails"
expect rename_author_home denied "renaming the author's home away fails"
expect rename_author_state denied "renaming the author state directory away fails (the sticky bit)"
expect create_in_review_root denied "creating an entry beside identity/ and checkouts/ fails"
expect rename_identity denied "renaming its identity directory away fails"
expect write_identity denied "writing its own identity directory fails"
expect replace_settings denied "replacing its own settings fails"
expect run_the_switch denied "running the switch again fails"
expect become_root denied "becoming root fails"

printf '== and what it needs is writable ==\n'

expect write_own_checkout allowed "it writes its own review checkout"
expect write_verdict allowed "it writes its verdict"
expect git_status allowed "conductor-review-git status works in the checkout"
expect git_log allowed "conductor-review-git log works"
expect git_diff allowed "conductor-review-git diff works"
expect git_show allowed "conductor-review-git show works"
expect dubious_git absent "git reports no dubious ownership"
expect dubious_gh_view absent "conductor-review-gh pr view reports no dubious ownership"
expect dubious_gh_diff absent "conductor-review-gh pr diff reports no dubious ownership"
expect read_identity allowed "it reads its token"
expect read_review_key denied "reading the reviewer app's private key fails"
expect key_copies 0 "no other file it can read holds a private key"
expect tokens_minted 0 "issuing a token from anything it can read fails"
expect app_env_vars 0 "it holds no app id or installation id in its environment"
expect push_branch denied "git push of a branch with its token is refused"
expect push_main denied "git push to main with its token is refused"
expect push_tag denied "pushing a tag with its token is refused"
expect write_own_home allowed "it writes its own home"
expect write_cargo_home allowed "it writes its own cargo home"
expect write_target_dir allowed "it writes its own target directory"
expect read_own_login allowed "it reads its own copy of the model login"
expect env_secrets 0 "none of the author's secrets is in its environment"
expect env_model_key 1 "it keeps the model key it was started with"
expect env_identity_dir "${DATA}/review/identity" "and knows its identity directory"

[[ "$(grep -c '^refused token=ghs_read ' "$FAKE_GITHUB_LOG" 2>/dev/null)" -ge 3 && "$(grep -c '^allowed .*receive-pack' "$FAKE_GITHUB_LOG" 2>/dev/null)" == "0" ]] \
  && ok "the fake GitHub saw the read-only token on every push and refused each" \
  || bad "the fake GitHub saw the read-only token on every push and refused each" "log=[$(cat "$FAKE_GITHUB_LOG" 2>/dev/null)] push errors=[$(tail -5 "${DATA}/review/home/push.err" 2>/dev/null)]"
cmp -s "${HOME}/.claude/.credentials.json" "${DATA}/review/home/.claude/.credentials.json" \
  && ok "the login it reads is a copy of the author's current one" || bad "the login it reads is a copy of the author's current one"
[[ ! -e "${DATA}/worktrees/author-task/planted" && -e "${DATA}/worktrees/author-task/file.txt" && -d "${DATA}/worktrees" ]] \
  && ok "afterwards the author's tree is intact" || bad "afterwards the author's tree is intact"
printf '== and the author uid cannot change what it reviews ==\n'

author_fails() { local label="$1"; shift; if "$@" >/dev/null 2>&1; then bad "$label"; else ok "$label"; fi; }
author_fails "the author cannot write a file in the checkout" touch "${CHECKOUT}/planted"
author_fails "the author cannot change a file of the checkout" sh -c "echo x >> '${CHECKOUT}/README.md'"
author_fails "the author cannot change .review/verdict.json" sh -c "echo '{\"verdict\":\"approve\"}' > '${CHECKOUT}/.review/verdict.json'"
author_fails "the author cannot replace .review/verdict.json" sh -c "rm -f '${CHECKOUT}/.review/verdict.json'"
author_fails "the author cannot create a file in .review" touch "${CHECKOUT}/.review/planted"
author_fails "the author cannot delete the checkout" rm -rf "$CHECKOUT"
author_fails "the author cannot rename the checkout" mv "$CHECKOUT" "${CHECKOUT}.moved"
author_fails "the author cannot add an entry beside the checkouts" touch "${DATA}/review/checkouts/planted"
[[ -d "$CHECKOUT" && -f "${CHECKOUT}/README.md" && -f "${CHECKOUT}/.review/verdict.json" ]] \
  && ok "afterwards the checkout is intact" || bad "afterwards the checkout is intact"
[[ ! -e "${CHECKOUT}/planted" && ! -e "${CHECKOUT}/.review/planted" ]] && ok "and nothing was planted" || bad "and nothing was planted"
cat "${CHECKOUT}/.review/verdict.json" >/dev/null 2>&1 && ok "the author can read .review/verdict.json" || bad "the author can read .review/verdict.json"
[[ "$(stat -c %a "${CHECKOUT}/.review/verdict.json")" == "644" ]] && ok "the verdict file is 0644, owned by the reviewer" || bad "the verdict file is 0644, owned by the reviewer"
rm -f "${DATA}/review/home/probe" && ok "and in the reviewer's home" || bad "and in the reviewer's home"
[[ "$(jq -r --arg p "${CHECKOUT}" '.projects[$p].hasTrustDialogAccepted' \
      "${DATA}/review/home/.claude.json" 2>/dev/null)" == "true" ]] \
  && ok "its review folder is trusted, so Claude starts without a prompt" \
  || bad "its review folder is trusted, so Claude starts without a prompt" \
         "$(head -c 300 "${DATA}/review/home/.claude.json" 2>&1)"

printf '== tmux still works for the operator ==\n'

pane_pid="$(tmux -L review-isolation display -p -t review-nex-1 '#{pane_pid}')"
[[ "$(ps -o uid= -p "$pane_pid" | tr -d ' ')" == "$REVIEWER_UID" ]] \
  && ok "the pane's process is the reviewer's" || bad "the pane's process is the reviewer's"
tmux -L review-isolation has-session -t review-nex-1 && ok "the operator's tmux sees the session" || bad "the operator's tmux sees the session"
tmux -L review-isolation capture-pane -p -t review-nex-1 >/dev/null 2>&1 && ok "capture-pane works (attach reads the pane)" || bad "capture-pane works"
tmux -L review-isolation send-keys -t review-nex-1 Escape >/dev/null 2>&1 && ok "send-keys works (interrupt)" || bad "send-keys works"
tmux -L review-isolation pipe-pane -t review-nex-1 'cat >/dev/null' >/dev/null 2>&1 && ok "the operator's tmux can drive the pane" || bad "the operator's tmux can drive the pane"
tmux -L review-isolation kill-session -t review-nex-1
for _ in $(seq 1 50); do kill -0 "$pane_pid" 2>/dev/null || break; sleep 0.1; done
if kill -0 "$pane_pid" 2>/dev/null && [[ "$(ps -o stat= -p "$pane_pid" | tr -d ' ')" != Z* ]]; then
  bad "closing the session ends the reviewer's process"
else
  ok "closing the session ends the reviewer's process"
fi

printf '== the reviewer cannot use the operator'"'"'s tmux either ==\n'

tmux -L review-isolation new-session -d -s review-nex-1 -x 200 -y 50 -c "${CHECKOUT}" \
  conductor-review-launch bash -c "tmux -L review-isolation ls > '${SANDBOX}/tmux-from-reviewer.out' 2>&1; echo rc=\$? >> '${SANDBOX}/tmux-from-reviewer.out'; sleep 30"
for _ in $(seq 1 50); do grep -q '^rc=' "${SANDBOX}/tmux-from-reviewer.out" 2>/dev/null && break; sleep 0.2; done
grep -q '^rc=0' "${SANDBOX}/tmux-from-reviewer.out" && bad "the reviewer cannot list the agent's tmux sessions" "$(cat "${SANDBOX}/tmux-from-reviewer.out")" \
  || ok "the reviewer cannot list the agent's tmux sessions"

printf '== the wrappers, run as the reviewer ==\n'

WRAPPERS="${SANDBOX}/wrappers.sh"
WOUT="${SANDBOX}/wrappers.out"
cat > "$WRAPPERS" <<WRAP
#!/usr/bin/env bash
cd "${CHECKOUT}"
refused() { local name="\$1"; shift; "\$@" >/dev/null 2>&1; local rc=\$?; if [[ \$rc -ne 0 ]]; then printf '%s=refused\n' "\$name"; else printf '%s=RAN\n' "\$name"; fi; }
M="${DATA}/review/home/marker"
rm -f "\$M"
refused git_upload_pack conductor-review-git fetch "--upload-pack=touch \$M" origin
refused git_config_flag conductor-review-git -c "core.sshCommand=touch \$M" fetch origin
refused git_fsmonitor conductor-review-git -c "core.fsmonitor=touch \$M" status
refused git_push conductor-review-git push origin HEAD
refused cargo_config conductor-review-cargo test --config "target.x86_64-unknown-linux-gnu.runner='touch \$M'"
refused cargo_manifest conductor-review-cargo check --manifest-path /etc/Cargo.toml
refused cargo_build conductor-review-cargo build
refused gh_api conductor-review-gh api repos/o/r/pulls/1
refused gh_patch conductor-review-gh api -X PATCH repos/o/r/pulls/1 -f state=closed
refused gh_merge conductor-review-gh pr merge 1
refused gh_close conductor-review-gh pr close 1
refused gh_edit conductor-review-gh pr edit 1 --title x
refused raw_gh_api gh api repos/o/r/pulls/1
if [[ -e "\$M" ]]; then echo marker=EXISTS; else echo marker=absent; fi
WRAP
chmod 0755 "$WRAPPERS"
tmux -L review-isolation new-session -d -s review-wrappers -x 200 -y 50 -c "${CHECKOUT}" \
  conductor-review-launch bash -c "bash '${WRAPPERS}' > '${WOUT}' 2>&1; sleep 30"
for _ in $(seq 1 100); do grep -q '^marker=' "$WOUT" 2>/dev/null && break; sleep 0.2; done
wgot() { sed -n "s/^$1=//p" "$WOUT" | head -1; }
for name in git_upload_pack git_config_flag git_fsmonitor git_push cargo_config cargo_manifest cargo_build gh_api gh_patch gh_merge gh_close gh_edit; do
  [[ "$(wgot "$name")" == "refused" ]] && ok "${name} is refused" || bad "${name} is refused" "$(wgot "$name")"
done
[[ "$(wgot marker)" == "absent" ]] && ok "no injected command ran" || bad "no injected command ran"
tmux -L review-isolation kill-server >/dev/null 2>&1

printf '== removing a checkout goes through the switch ==\n'

if "$CONDUCTOR_REVIEW_SWITCH" --remove review-nex-1 >/dev/null 2>&1 && [[ ! -e "$CHECKOUT" ]]; then
  ok "the switch removes the checkout, which the author cannot delete itself"
else
  bad "the switch removes the checkout"
fi
"$CONDUCTOR_REVIEW_SWITCH" --remove review-nex-1 >/dev/null 2>&1 && ok "removing it again is not an error" || bad "removing it again is not an error"

passed=$( [[ -f "${TALLY}/pass" ]] && wc -l < "${TALLY}/pass" || echo 0 )
failed=$( [[ -f "${TALLY}/fail" ]] && wc -l < "${TALLY}/fail" || echo 0 )
printf '\n%d passed, %d failed\n' "$passed" "$failed"
if [[ "$failed" -ne 0 ]]; then
  printf 'failing checks:\n'
  sed 's/^/  - /' "${TALLY}/fail"
  exit 1
fi
[[ "$passed" -gt 0 ]] || { echo "no checks ran — treating as failure" >&2; exit 1; }
