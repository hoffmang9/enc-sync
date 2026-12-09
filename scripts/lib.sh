# shellcheck shell=bash
# Helpers shared by build-binary.sh and package.sh. Source it:
#
#   source "$(dirname "$0")/lib.sh"

# The macOS code signing identifier. With a Developer ID signature, macOS
# keys a Documents-folder grant to it and the team, so the grant carries over
# to new releases.
# shellcheck disable=SC2034  # used by the scripts that source this one
macos_identifier=io.github.hoffmang9.enc-sync

# The chart_reload_pi release in the macOS app, and its tarball's SHA-256.
# shellcheck disable=SC2034
plugin_version=0.1.1
# shellcheck disable=SC2034
plugin_macos_sha256=96bfaa1bd22b267957a28fcde889704c0cf8de7d8f82d8e7cd7692368f692cf3

fail() {
  echo "$*" >&2
  exit 1
}

# Cargo.toml's version. On a tag build the tag must equal it; other builds
# add -dev.<commit>.
package_version() {
  local version commit
  version=$(awk -F'"' '/^\[package\]/ {p = 1; next} /^\[/ {p = 0} p && /^version *=/ {print $2; exit}' Cargo.toml)
  [[ -n $version ]] || fail "cannot find the version in Cargo.toml"
  if [[ ${GITHUB_REF_TYPE:-} == tag ]]; then
    [[ $GITHUB_REF_NAME == "$version" ]] ||
      fail "tag $GITHUB_REF_NAME does not match Cargo.toml version $version"
  else
    commit=${COMMIT_SHA:-$(git rev-parse HEAD)}
    version="$version-dev.${commit:0:7}"
  fi
  echo "$version"
}

# The binary build-binary.sh made for a target.
binary_path() {
  local target=$1
  if [[ $target == *-windows-* ]]; then
    echo "target/$target/dist/enc-sync.exe"
  else
    echo "target/$target/dist/enc-sync"
  fi
}
