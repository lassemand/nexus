#!/usr/bin/env bash
# Opens, updates or closes the GitHub issue that says an image's release failed
# (docs/guides/releases.md, "When a release fails").
#
#   failure-issue.sh open  <image> <version> <run url>
#       Opens `Release failed: <image> <version>`, or comments the run on it
#       when it is already open. With IMAGE_PUSHED=true (and TAG, SHA, TAGGED)
#       the text says the image is on Docker Hub and gives the commands that
#       finish the release by hand: tag and GitHub Release, or with
#       TAGGED=true only the GitHub Release.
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

# What is left to do by hand when the image was pushed and a later step failed.
unfinished() {
  [[ "${IMAGE_PUSHED:-}" == "true" ]] || return 0
  local latest=false state commands=""
  [[ "$image" == "nexus" ]] && latest=true
  if [[ "${TAGGED:-}" == "true" ]]; then
    state="The image is on Docker Hub and tagged \`$TAG\`, but the release did not finish. If \`$TAG\` has no GitHub Release, create it:"
  else
    state="**The image is on Docker Hub without a git tag.** Tag it and create its release by hand. Push the tag over SSH, or over HTTPS with a token that has the \`workflow\` scope (\`gh auth refresh -s workflow\`), else GitHub can refuse it:"
    commands="git fetch origin $SHA
git tag -a $TAG $SHA -m \"$image $version\"
git push origin refs/tags/$TAG
"
  fi
  commands+="gh release create $TAG --verify-tag --title \"$image $version\" --notes \"See $run_url\" --latest=$latest"
  printf '%s\n\n```bash\n%s\n```\n' "$state" "$commands"
  printf '\nThese commands do not close this issue; close it when they are done.\n'
  if [[ "$latest" == "true" ]]; then
    printf '\nUse `--latest=false` if a newer nexus release exists by then.\n'
  fi
}

case "$action" in
  open)
    title="${prefix}${version}"
    number="$(open_issues | awk -F'\t' -v t="$title" '$2 == t {print $1; exit}')"
    left="$(unfinished)"
    if [[ -n "$number" ]]; then
      gh issue comment "$number" --body "Failed again: $run_url${left:+$'\n\n'$left}"
      echo "commented on #$number"
    else
      if [[ -z "$left" ]]; then
        left="Nothing was tagged, so the next green CI run on \`main\` retries with every change since the last successful release."
      fi
      body="The automatic release of **$image** $version failed: $run_url

$left

See \`docs/guides/releases.md\`, \"When a release fails\". This issue is closed by the next successful release of $image."
      gh issue create --title "$title" --body "$body"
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
