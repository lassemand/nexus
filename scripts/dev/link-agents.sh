#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'USAGE'
Usage: scripts/dev/link-agents.sh [--force]

Links ~/.claude/agents/architect.md to infra/agents/architect.md of this
checkout, so a laptop uses the repository's definition. Run it from the
checkout you keep, not from a temporary worktree.

A regular file already there is moved to architect.md.bak-<timestamp>.
A symlink pointing elsewhere is replaced only with --force.
USAGE
}

die() {
    echo "link-agents: $*" >&2
    exit 1
}

force=0
for arg in "$@"; do
    case "$arg" in
        --force) force=1 ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            exit 2
            ;;
    esac
done

name="architect.md"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
src="$root/infra/agents/$name"
dir="$HOME/.claude/agents"
dest="$dir/$name"

[[ -f "$src" ]] || die "$src does not exist"
mkdir -p "$dir"

if [[ "$dest" -ef "$src" ]]; then
    echo "$dest already links to $src"
    exit 0
fi

if [[ -L "$dest" ]]; then
    target="$(readlink "$dest")"
    [[ $force -eq 1 ]] || die "$dest links to $target; use --force to replace it"
    rm "$dest"
    echo "replaced the link to $target"
elif [[ -f "$dest" ]]; then
    backup="$dest.bak-$(date +%Y%m%d%H%M%S)"
    [[ ! -e "$backup" ]] || die "$backup already exists"
    mv "$dest" "$backup"
    echo "moved the existing $dest to $backup"
elif [[ -e "$dest" ]]; then
    die "$dest is not a file or a symlink"
fi

ln -s "$src" "$dest"
echo "linked $dest to $src"
