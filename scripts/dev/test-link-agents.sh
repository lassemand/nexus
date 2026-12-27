#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
script="$root/scripts/dev/link-agents.sh"
src="$root/infra/agents/architect.md"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

failures=0
output=""
rc=0

check() {
    local what="$1"
    shift
    if "$@"; then
        echo "ok: $what"
    else
        echo "FAILED: $what (exit $rc, output: $output)" >&2
        failures=$((failures + 1))
    fi
}

new_home() {
    HOME="$(mktemp -d "$tmp/home.XXXXXX")"
    export HOME
    agents="$HOME/.claude/agents"
    dest="$agents/architect.md"
}

run() {
    rc=0
    output="$("$script" "$@" 2>&1)" || rc=$?
}

exits() { [[ $rc -eq $1 ]]; }
says() { [[ "$output" == *"$1"* ]]; }
links_to() { [[ -L "$dest" && "$(readlink "$dest")" == "$1" ]]; }
holds() { [[ "$(cat "$1")" == "$2" ]]; }
entries() { [[ "$(ls -A "$agents" | wc -l)" -eq $1 ]]; }

new_home
run
check "fresh: exits 0" exits 0
check "fresh: links to the repo file" links_to "$src"
run
check "second run: exits 0" exits 0
check "second run: keeps the link" links_to "$src"
check "second run: adds nothing" entries 1

new_home
mkdir -p "$agents"
echo "mine" >"$dest"
run
check "regular file: exits 0" exits 0
check "regular file: links to the repo file" links_to "$src"
backup="$(ls -d "$dest".bak-* 2>/dev/null || true)"
check "regular file: one backup" test -f "$backup"
check "regular file: the backup keeps the content" holds "$backup" "mine"
check "regular file: says where it went" says "moved the existing $dest to $backup"
run
check "after a backup: a second run makes no other" entries 2

new_home
mkdir -p "$agents"
other="$HOME/other.md"
echo "other" >"$other"
ln -s "$other" "$dest"
run
check "foreign symlink: refused" exits 1
check "foreign symlink: names --force" says "--force"
check "foreign symlink: left unchanged" links_to "$other"
check "foreign symlink: no backup" entries 1
run --force
check "--force: exits 0" exits 0
check "--force: links to the repo file" links_to "$src"
check "--force: the old target is kept" holds "$other" "other"

new_home
mkdir -p "$agents"
ln -s "$HOME/missing.md" "$dest"
run
check "dangling symlink: refused" exits 1
check "dangling symlink: left unchanged" links_to "$HOME/missing.md"

new_home
mkdir -p "$HOME/.claude"
ln -s "$root/infra/agents" "$agents"
run
check "agents folder linked to the repo: exits 0" exits 0
check "agents folder linked to the repo: the repo file stays a file" test ! -L "$src"

if [[ $failures -ne 0 ]]; then
    echo "$failures check(s) failed" >&2
    exit 1
fi
echo "all checks passed"
