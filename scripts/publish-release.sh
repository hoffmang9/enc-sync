#!/usr/bin/env bash
# Publish the GitHub Release for a tag, with the files CI built in a directory.
#
#   scripts/publish-release.sh <tag> <package-dir>
#
# package.sh has already checked the tag against Cargo.toml and named the
# files after it; every file in the list below must be there. The tag's
# commit must be on main, and CHANGELOG.md must have a "## [<tag>] - <date>"
# section. The release is titled
# "<tag> - <date>" and its notes are that section. A version with a suffix
# (1.0.0-rc4) is published as a pre-release. The notes end with a link to
# the code signing policy in README.md.
set -euo pipefail

tag=${1:?"usage: $0 <tag> <package-dir>"}
dir=${2:?"usage: $0 <tag> <package-dir>"}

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

# Every file CI makes for a release (see the build job in ci.yml).
expected=(
  x86_64-unknown-linux-musl.tar.gz
  aarch64-unknown-linux-musl.tar.gz
  universal-apple-darwin.dmg
  universal-apple-darwin.tar.gz
  x86_64-pc-windows-msvc.msi
  x86_64-pc-windows-msvc.zip
)
files=()
for suffix in "${expected[@]}"; do
  file=$dir/enc-sync-$tag-$suffix
  if [[ ! -f $file ]]; then
    echo "missing $file" >&2
    exit 1
  fi
  files+=("$file")
done

# The SignPath Foundation asks for the code signing policy on download pages.
notes+=$'\n\n'"Code signing policy: https://github.com/$repo#code-signing-policy"

flags=(--verify-tag --title "$tag - $date" --notes "$notes")
if [[ $tag == *-* ]]; then
  flags+=(--prerelease)
fi

gh release create "$tag" "${flags[@]}" "${files[@]}"
