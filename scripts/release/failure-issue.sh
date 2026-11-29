#!/usr/bin/env bash
# Opens, updates or closes the GitHub issue that says an image's release failed
# (docs/guides/releases.md, "When a release fails").
#
#   failure-issue.sh open  <image> <version> <run url>
#       Opens `Release failed: <image> <version>`, or comments the run on it
#       when it is already open.
#   failure-issue.sh close <image> <version> <run url>
#       Closes every open `Release failed: <image> ...` issue, saying which
#       release succeeded.
#
# Needs gh with GH_TOKEN (issues: write) and GH_REPO or a checkout.
set -euo pipefail

action="${1:?usage: failure-issue.sh open|close <image> <version> <run url>}"
image="${2:?image}"
version="${3:?version}"
run_url="${4:?run url}"
prefix="Release failed: $image "

# Open issues whose title starts with the prefix ("nexus " never matches
# "nexus-conductor", and the image names are not prefixes of each other).
open_issues() {
  gh issue list --state open --limit 100 --search "\"Release failed: $image\" in:title" --json number,title |
    jq -r --arg p "$prefix" '.[] | select(.title | startswith($p)) | "\(.number)\t\(.title)"'
}

case "$action" in
  open)
    title="${prefix}${version}"
    number="$(open_issues | awk -F'\t' -v t="$title" '$2 == t {print $1; exit}')"
    if [[ -n "$number" ]]; then
      gh issue comment "$number" --body "Failed again: $run_url"
      echo "commented on #$number"
    else
      gh issue create --title "$title" --body "$(cat <<EOF
The automatic release of **$image** $version failed: $run_url

Nothing was tagged, so the next green CI run on \`main\` retries with every change since the last successful release. See \`docs/guides/releases.md\`, "When a release fails". This issue is closed by the next successful release of $image.
EOF
)"
    fi
    ;;
  close)
    open_issues | while IFS=$'\t' read -r number _; do
      gh issue close "$number" --reason completed --comment "Released $image $version: $run_url"
      echo "closed #$number"
    done
    ;;
  *)
    echo "unknown action: $action" >&2
    exit 2
    ;;
esac
