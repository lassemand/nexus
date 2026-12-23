#!/usr/bin/env bash
#
# Makes the two GitHub App keys review-isolation-test.sh needs, owned and
# readable the way the chart's Secret volumes are in the pod: root:<gid>, 0440.
# Fresh throwaway keys, never real ones. Run as root:
#
#   sudo conductor/deploy/review-isolation-keys-test.sh <empty dir> <agent gid>
set -euo pipefail

[[ $# -eq 2 && -d "$1" && "$2" =~ ^[0-9]+$ ]] || { echo "usage: $0 <empty dir> <agent gid>" >&2; exit 2; }
[[ "$(id -u)" == "0" ]] || { echo "run as root" >&2; exit 2; }
[[ -z "$(ls -A "$1")" ]] || { echo "$1 is not empty" >&2; exit 2; }

chown root:"$2" "$1"
chmod 0755 "$1"
for app in github-app review-app; do
  install -d -o root -g "$2" -m 0755 "$1/${app}"
  openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out "$1/${app}/private-key.pem" 2>/dev/null
  chown root:"$2" "$1/${app}/private-key.pem"
  chmod 0440 "$1/${app}/private-key.pem"
done
