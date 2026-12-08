#!/usr/bin/env bash
# Move Windows release files to and from SignPath, in CI:
#
#   scripts/windows-signing.sh gather <target>       # into target/unsigned/
#   scripts/windows-signing.sh use-signed <target>   # from target/signed/
#
# gather copies the unsigned enc-sync.exe and .msi that build-binary.sh and
# package.sh made into target/unsigned/, which CI uploads for SignPath.
# use-signed puts the signed copies SignPath returned in target/signed/ back
# in their places, after checking that Windows accepts their signatures, so
# package.sh zip and the upload use them.
set -euo pipefail

cd "$(dirname "$0")/.."
# shellcheck source=scripts/lib.sh
source scripts/lib.sh

action=${1:?"usage: $0 gather|use-signed <target>"}
target=${2:?"usage: $0 gather|use-signed <target>"}
version=$(package_version)
bin=$(binary_path "$target")
msi=enc-sync-$version-$target.msi

# check_signature FILE: fail unless FILE has a valid Authenticode signature.
check_signature() {
  local status
  status=$(powershell.exe -NoProfile -Command \
    "(Get-AuthenticodeSignature -LiteralPath '$(cygpath -w "$1")').Status" | tr -d '\r')
  [[ $status == Valid ]] || fail "$1: signature status $status"
  echo "$1: signed"
}

case $action in
  gather)
    rm -rf target/unsigned
    mkdir -p target/unsigned
    cp "$bin" "target/packages/$msi" target/unsigned/
    ls -l target/unsigned
    ;;
  use-signed)
    for file in enc-sync.exe "$msi"; do
      [[ -f target/signed/$file ]] || fail "SignPath returned no $file"
      check_signature "target/signed/$file"
    done
    cp target/signed/enc-sync.exe "$bin"
    cp "target/signed/$msi" "target/packages/$msi"
    ;;
  *)
    fail "usage: $0 gather|use-signed <target>"
    ;;
esac
