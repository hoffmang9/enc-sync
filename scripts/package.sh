#!/usr/bin/env bash
# Package the binary scripts/build-binary.sh made, in target/packages/:
#
#   scripts/package.sh <target> <kind>...
#
# Each <kind> makes one file, named enc-sync-<version>-<target>.<ext>:
#
#   tar   .tar.gz with a folder enc-sync-<target>/ holding the files below
#   zip   .zip with the files at its root (Windows)
#   dmg   .dmg disk image with the files (macOS); signed when
#         MACOS_SIGN_IDENTITY is set, and then ready to notarize
#   msi   .msi installer (Windows, WiX Toolset 3): installs into
#         Program Files\enc-sync and adds that folder to PATH
#
# The files are the binary, README.md, CHANGELOG.md, LICENSE and
# enc-sync.example.toml. <version> is Cargo.toml's version (see lib.sh).
set -euo pipefail

cd "$(dirname "$0")/.."
# shellcheck source=scripts/lib.sh
source scripts/lib.sh

target=${1:?"usage: $0 <target> <kind>..."}
shift
[[ $# -gt 0 ]] || fail "usage: $0 <target> <kind>..."
version=$(package_version)
bin=$(binary_path "$target")
[[ -f $bin ]] || fail "no binary at $bin; run scripts/build-binary.sh $target first"
docs=(README.md CHANGELOG.md LICENSE enc-sync.example.toml)
out=target/packages
name=enc-sync-$version-$target
mkdir -p "$out"

# stage DIR: copy the binary and the docs into DIR, emptied first.
stage() {
  rm -rf "$1"
  mkdir -p "$1"
  cp "$bin" "${docs[@]}" "$1/"
}

package_tar() {
  local folder=target/stage/enc-sync-$target
  stage "$folder"
  # COPYFILE_DISABLE keeps macOS tar from adding ._ metadata files.
  COPYFILE_DISABLE=1 tar -czf "$out/$name.tar.gz" -C target/stage "enc-sync-$target"
  echo "$out/$name.tar.gz"
}

package_zip() {
  local folder=target/stage/zip
  stage "$folder"
  rm -f "$out/$name.zip"
  (cd "$folder" && 7z a -tzip -bso0 "../../../$out/$name.zip" .)
  echo "$out/$name.zip"
}

package_dmg() {
  local folder=target/stage/dmg dmg=$out/$name.dmg attempt
  stage "$folder"
  rm -f "$dmg"
  # hdiutil now and then fails with "Resource busy" on CI machines.
  for attempt in 1 2 3; do
    if hdiutil create -quiet -volname enc-sync -srcfolder "$folder" -format UDZO \
        -ov "$dmg"; then
      break
    fi
    [[ $attempt -lt 3 ]] || fail "hdiutil could not create $dmg"
    sleep 5
  done
  if [[ -n ${MACOS_SIGN_IDENTITY:-} ]]; then
    codesign --force --sign "$MACOS_SIGN_IDENTITY" --timestamp "$dmg"
    codesign --verify --strict --verbose=2 "$dmg"
  else
    echo "MACOS_SIGN_IDENTITY is not set: $dmg is not signed"
  fi
  echo "$dmg"
}

package_msi() {
  local wix obj=target/stage/msi
  [[ -n ${WIX:-} ]] || fail "WiX Toolset 3 is not installed (WIX is not set)"
  wix=$(cygpath -u "$WIX")/bin
  rm -rf "$obj"
  mkdir -p "$obj"
  # An MSI version is numbers only: 1.0.0-rc8 installs as 1.0.0, and a later
  # release candidate of the same version replaces it (AllowSameVersionUpgrades).
  "$wix/candle.exe" -nologo -arch x64 -o "$obj/" \
    -dVersion="${version%%-*}" -dDisplayVersion="$version" \
    -dBinary="$bin" -dDocs=. packaging/windows/enc-sync.wxs
  # -spdb: no .wixpdb debug file next to the .msi.
  "$wix/light.exe" -nologo -spdb -o "$out/$name.msi" "$obj/enc-sync.wixobj"
  echo "$out/$name.msi"
}

for kind in "$@"; do
  case $kind in
    tar | zip | dmg | msi) "package_$kind" ;;
    *) fail "unknown package kind $kind (tar, zip, dmg or msi)" ;;
  esac
done
