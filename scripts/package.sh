#!/usr/bin/env bash
# Package the binary scripts/build-binary.sh made, in target/packages/:
#
#   scripts/package.sh <target> <kind>...
#
# Each <kind> makes one file, named enc-sync-<version>-<target>.<ext>:
#
#   tar   .tar.gz with a folder enc-sync-<target>/ holding the files below
#   zip   .zip with the files at its root (Windows)
#   dmg   .dmg disk image (macOS) with enc-sync.app, which holds the binary
#         and the chart_reload_pi plugin and runs enc-sync setup when opened,
#         and the documents; signed when MACOS_SIGN_IDENTITY is set, and
#         then ready to notarize
#   msi   .msi installer (Windows, WiX Toolset 3): installs into
#         Program Files\enc-sync and adds that folder to PATH
#   deb   .deb package (Debian, Ubuntu, Raspberry Pi OS; needs dpkg-deb):
#         /usr/bin/enc-sync, the documents in /usr/share/doc/enc-sync, and
#         the systemd user units in packaging/linux/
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

# make_app DIR: enc-sync.app in DIR, signed like the binary.
make_app() {
  local app=$1/enc-sync.app downloads=target/downloads
  local tarball=chart_reload_pi-${plugin_version}_darwin-wx32-11-arm64-x86_64.tar.gz
  mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$downloads"
  [[ -f $downloads/$tarball ]] ||
    curl -fsSL -o "$downloads/$tarball" \
      "https://github.com/hoffmang9/chart_reload_pi/releases/download/v$plugin_version/$tarball"
  echo "$plugin_macos_sha256  $downloads/$tarball" | shasum -a 256 -c --quiet ||
    fail "$downloads/$tarball does not match its SHA-256 in lib.sh"
  cp "$bin" "$app/Contents/MacOS/"
  cp packaging/macos/enc-sync.icns "$downloads/$tarball" "$app/Contents/Resources/"
  sed "s/@VERSION@/${version%%-*}/" packaging/macos/Info.plist > "$app/Contents/Info.plist"
  if [[ -n ${MACOS_SIGN_IDENTITY:-} ]]; then
    codesign --force --sign "$MACOS_SIGN_IDENTITY" --options runtime --timestamp "$app"
  else
    codesign --force --sign - "$app"
  fi
  codesign --verify --strict --verbose=2 "$app"
}

package_dmg() {
  local folder=target/stage/dmg dmg=$out/$name.dmg rw=target/stage/dmg.dmg volume attempt
  rm -rf "$folder"
  mkdir -p "$folder"
  cp "${docs[@]}" "$folder/"
  make_app "$folder"
  ln -s /Applications "$folder/Applications"
  cp packaging/macos/enc-sync.icns "$folder/.VolumeIcon.icns"
  rm -f "$dmg"
  # hdiutil now and then fails with "Resource busy" on CI machines.
  for attempt in 1 2 3; do
    if hdiutil create -quiet -volname enc-sync -srcfolder "$folder" -format UDRW \
        -ov "$rw"; then
      break
    fi
    [[ $attempt -lt 3 ]] || fail "hdiutil could not create $dmg"
    sleep 5
  done
  # The volume shows .VolumeIcon.icns only with its custom icon flag set,
  # which hdiutil create cannot set.
  volume=$(hdiutil attach -nobrowse "$rw" | awk -F'\t' '/\/Volumes\// {print $NF}')
  SetFile -a C "$volume"
  hdiutil detach -quiet "$volume"
  hdiutil convert -quiet "$rw" -format UDZO -o "$dmg"
  rm -f "$rw"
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

package_deb() {
  local root=target/stage/deb doc=usr/share/doc/enc-sync arch
  case $target in
    x86_64-*) arch=amd64 ;;
    aarch64-*) arch=arm64 ;;
    armv7-*) arch=armhf ;;
    *) fail "no Debian architecture for $target" ;;
  esac
  rm -rf "$root"
  mkdir -p "$root/DEBIAN" "$root/usr/bin" "$root/$doc" "$root/usr/lib/systemd/user"
  cp "$bin" "$root/usr/bin/enc-sync"
  cp README.md CHANGELOG.md enc-sync.example.toml "$root/$doc/"
  cp LICENSE "$root/$doc/copyright"
  cp packaging/linux/enc-sync.service packaging/linux/enc-sync.timer \
    "$root/usr/lib/systemd/user/"
  chmod -R u=rwX,go=rX "$root"
  chmod 755 "$root/usr/bin/enc-sync"
  # Debian sorts ~ before anything, so 1.0.0~rc8 comes before 1.0.0.
  cat > "$root/DEBIAN/control" <<EOF
Package: enc-sync
Version: ${version//-/\~}-1
Architecture: $arch
Maintainer: Gene Hoffman <30377676+hoffmang9@users.noreply.github.com>
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Section: utils
Priority: optional
Homepage: https://github.com/hoffmang9/enc-sync
Description: download updated NOAA ENC charts for OpenCPN
 enc-sync downloads new and updated US NOAA and US Army Corps ENC charts
 into OpenCPN's Chart Downloader folders, then makes a running OpenCPN load
 them. It is one static binary with no dependencies.
EOF
  dpkg-deb --root-owner-group -Zxz --build "$root" "$out/$name.deb" > /dev/null
  echo "$out/$name.deb"
}

for kind in "$@"; do
  case $kind in
    tar | zip | dmg | msi | deb) "package_$kind" ;;
    *) fail "unknown package kind $kind (tar, zip, dmg, msi or deb)" ;;
  esac
done
