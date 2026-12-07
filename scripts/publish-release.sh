#!/usr/bin/env bash
# Publish the GitHub Release for a tag, with the archives in a directory.
#
#   scripts/publish-release.sh <tag> <archive-dir>
#
# build-archive.sh has already checked the tag against Cargo.toml and named
# the archives after it. The tag's commit must be on main, and CHANGELOG.md
# must have a "## [<tag>] - <date>" section. The release is titled
# "<tag> - <date>" and its notes are that section. A version with a suffix
# (1.0.0-rc4) is published as a pre-release.
set -euo pipefail

tag=${1:?"usage: $0 <tag> <archive-dir>"}
dir=${2:?"usage: $0 <tag> <archive-dir>"}

repo=${GITHUB_REPOSITORY:-$(gh repo view --json nameWithOwner --jq .nameWithOwner)}
commit=${GITHUB_SHA:-$(git rev-parse "$tag^{commit}")}
# "behind" or "identical": the commit is main or an ancestor of it.
status=$(gh api "repos/$repo/compare/main...$commit" --jq .status)
if [[ $status != behind && $status != identical ]]; then
  echo "tag $tag ($commit) is not on main (compared with main: $status)" >&2
  exit 1
fi

heading="## [$tag] - "
date=$(awk -v h="$heading" 'index($0, h) == 1 {print substr($0, length(h) + 1); exit}' CHANGELOG.md)
if [[ -z $date ]]; then
  echo "CHANGELOG.md has no \"$heading<date>\" section" >&2
  exit 1
fi
# The section's lines up to the next "## [" heading, without leading blank lines.
notes=$(awk -v h="$heading" 'index($0, h) == 1 {f = 1; next} /^## \[/ {f = 0} f' CHANGELOG.md | sed '/./,$!d')
if [[ -z $notes ]]; then
  echo "CHANGELOG.md section for $tag is empty" >&2
  exit 1
fi

archives=("$dir"/enc-sync-"$tag"-*)
if [[ ! -e ${archives[0]} ]]; then
  echo "no enc-sync-$tag-* archives in $dir" >&2
  exit 1
fi

flags=(--verify-tag --title "$tag - $date" --notes "$notes")
if [[ $tag == *-* ]]; then
  flags+=(--prerelease)
fi

gh release create "$tag" "${flags[@]}" "${archives[@]}"
