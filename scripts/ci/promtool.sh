#!/usr/bin/env bash
# Installs promtool from the Prometheus release tarball, once per version, and
# prints its path. Used by the moon task infra/charts/nexus/prometheus:rules
# (infra/charts/nexus/prometheus/test-rules.sh); docs/guides/metrics.md,
# "Alert tests".
#
#   scripts/ci/promtool.sh <version>      e.g. 3.15.0
#
# The tarball is checked against the SHA-256 pinned below before promtool is
# taken out of it; a version or platform without a pinned sum fails. promtool
# is kept in $PROMTOOL_CACHE (default ${XDG_CACHE_HOME:-~/.cache}/nexus/promtool)
# as <version>/promtool, so only the first run downloads (CI restores that
# directory with actions/cache). The download time goes to stderr.
#
# A new version: add its four sums from the release's sha256sums.txt
# (https://github.com/prometheus/prometheus/releases/download/v<version>/sha256sums.txt).
set -euo pipefail

version="${1:?usage: scripts/ci/promtool.sh <version>}"

pinned_sum() {
  case "$1" in
    3.15.0/linux-amd64) echo 2a542df32eac02ee17b9d844fb2aa1de00dafa5476579ba8a3ba862e9d572ea0 ;;
    3.15.0/linux-arm64) echo f1f90ec08e849d494ca66c611470afc50192f0355f1a61c33f2cbde02d067823 ;;
    3.15.0/darwin-amd64) echo 2d79e744c2d7e505db936fbc898e05abc74fcb6e437c25befd26e9c9f00aa58b ;;
    3.15.0/darwin-arm64) echo 920df4d17e78b3b0175af144eb318b0c74d1cf7b1d1251b326966f0e81977260 ;;
    *) return 1 ;;
  esac
}

case "$(uname -s)" in
  Linux) os=linux ;;
  Darwin) os=darwin ;;
  *) echo "promtool.sh: unsupported OS $(uname -s)" >&2; exit 1 ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch=amd64 ;;
  aarch64 | arm64) arch=arm64 ;;
  *) echo "promtool.sh: unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac

sum="$(pinned_sum "$version/$os-$arch")" || {
  echo "promtool.sh: no SHA-256 pinned for prometheus $version $os-$arch; add it to $0" >&2
  exit 1
}

dir="${PROMTOOL_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/nexus/promtool}/$version"
bin="$dir/promtool"
if [[ -x "$bin" ]]; then
  echo "$bin"
  exit 0
fi

mkdir -p "$dir"
tmp="$(mktemp -d "$dir/.download.XXXXXX")"
trap 'rm -rf "$tmp"' EXIT

name="prometheus-$version.$os-$arch"
url="https://github.com/prometheus/prometheus/releases/download/v$version/$name.tar.gz"
start=$SECONDS
curl -fsSL --retry 3 --retry-delay 2 -o "$tmp/$name.tar.gz" "$url"

if command -v sha256sum >/dev/null; then
  got="$(sha256sum "$tmp/$name.tar.gz" | cut -d' ' -f1)"
else
  got="$(shasum -a 256 "$tmp/$name.tar.gz" | cut -d' ' -f1)"
fi
if [[ "$got" != "$sum" ]]; then
  echo "promtool.sh: SHA-256 mismatch for $url: got $got, pinned $sum" >&2
  exit 1
fi

tar -xzf "$tmp/$name.tar.gz" -C "$tmp" "$name/promtool"
chmod 0755 "$tmp/$name/promtool"
mv -f "$tmp/$name/promtool" "$bin"
echo "promtool.sh: installed promtool $version ($os-$arch) in $((SECONDS - start)) s" >&2
echo "$bin"
