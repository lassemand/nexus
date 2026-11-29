#!/usr/bin/env bash
# Whether an image tag exists on the registry, for the release workflows
# (docs/guides/releases.md).
#
#   image-exists.sh <image:tag> <called>
#
# Writes `exists=true|false` to $GITHUB_OUTPUT (stdout without it). When the
# image exists and <called> is `true` (the automatic release called the
# workflow), it fails: the plan picks a version above every image, so an
# existing one means a race, and an image is never overwritten. When it exists
# and the workflow was started by a tag, it says so and builds nothing: that
# tag was pushed after the image was built.
set -euo pipefail

image="${1:?usage: image-exists.sh <image:tag> <called>}"
called="${2:-false}"
out="${GITHUB_OUTPUT:-/dev/stdout}"

if docker buildx imagetools inspect "$image" > /dev/null 2>&1; then
  if [[ "$called" == "true" ]]; then
    echo "::error::$image already exists; a release never overwrites an image"
    exit 1
  fi
  echo "::notice::$image already exists; nothing to build"
  echo "exists=true" >> "$out"
else
  echo "exists=false" >> "$out"
fi
