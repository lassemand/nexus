#!/usr/bin/env bash
# Rewrites every External Secrets object in its CRD's storage version (an empty
# patch: `kubectl replace` would put server fields into the objects'
# last-applied-configuration and break the next client-side apply), then sets
# status.storedVersions to that version, so that a release which drops an old
# version can be applied. Run with ESO 0.16.2 healthy in the cluster.
#
# Usage: eso-storage-migrate.sh [--check | --apply]
#   --check (default)  print every ESO CRD's versions; changes nothing
#   --apply            migrate every CRD that lists another stored version
set -euo pipefail

usage="usage: $0 [--check | --apply]"
[ "$#" -le 1 ] || { echo "$usage" >&2; exit 2; }
mode="${1:---check}"
case "$mode" in
  --check | --apply) ;;
  *) echo "$usage" >&2; exit 2 ;;
esac

kube() { kubectl --context orbstack "$@"; }

rewrite() {
  local resource="$1" objects namespace name
  objects="$(kube get "$resource" --all-namespaces \
    -o jsonpath='{range .items[*]}{.metadata.namespace}{"/"}{.metadata.name}{"\n"}{end}')"
  while IFS=/ read -r namespace name; do
    [ -n "$name" ] || continue
    kube patch "$resource" "$name" ${namespace:+--namespace "$namespace"} --type=merge -p '{}' </dev/null
  done <<<"$objects"
}

crds="$(kube get crd -o jsonpath='{range .items[*]}{.metadata.name}{" "}{.spec.group}{"\n"}{end}' |
  awk '$2 == "external-secrets.io" || $2 == "generators.external-secrets.io" { print $1 }')"
[ -n "$crds" ] || { echo "no External Secrets CRDs found" >&2; exit 1; }

for crd in $crds; do
  storage="$(kube get crd "$crd" -o jsonpath='{.spec.versions[?(@.storage==true)].name}')"
  stored="$(kube get crd "$crd" -o jsonpath='{.status.storedVersions}')"
  echo "$crd storage=$storage storedVersions=$stored"
  if [ "$mode" = --check ] || [ "$stored" = "[\"$storage\"]" ]; then
    continue
  fi
  rewrite "${crd%%.*}.$storage.${crd#*.}"
  kube patch crd "$crd" --subresource=status --type=merge \
    -p "{\"status\":{\"storedVersions\":[\"$storage\"]}}"
done
