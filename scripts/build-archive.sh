#!/usr/bin/env bash
# Build one release archive in target/archive/.
#
#   scripts/build-archive.sh <target>
#
# <target> is a Rust target triple, or universal-apple-darwin for one macOS
# binary for both aarch64 and x86_64 (both Rust targets must be installed).
#
# The archive is enc-sync-<version>-<target>.tar.gz, holding a folder
# enc-sync-<target>/ with the binary, README.md, CHANGELOG.md and LICENSE. On
# Windows it is a .zip with those files at its root. <version> is Cargo.toml's
# version; on a tag build the tag must equal it, and other builds add
# -dev.<commit>.
set -euo pipefail

target=${1:?"usage: $0 <target>"}

version=$(awk -F'"' '/^\[package\]/ {p = 1; next} /^\[/ {p = 0} p && /^version *=/ {print $2; exit}' Cargo.toml)
if [[ ${GITHUB_REF_TYPE:-} == tag ]]; then
  if [[ $GITHUB_REF_NAME != "$version" ]]; then
    echo "tag $GITHUB_REF_NAME does not match Cargo.toml version $version" >&2
    exit 1
  fi
else
  commit=${COMMIT_SHA:-$(git rev-parse HEAD)}
  version="$version-dev.${commit:0:7}"
fi

cargo_build=(cargo build --locked --profile dist)
exe=enc-sync

case $target in
  universal-apple-darwin)
    "${cargo_build[@]}" --target aarch64-apple-darwin --target x86_64-apple-darwin
    mkdir -p "target/$target/dist"
    lipo -create -output "target/$target/dist/enc-sync" \
      target/aarch64-apple-darwin/dist/enc-sync target/x86_64-apple-darwin/dist/enc-sync
    # lipo leaves the combined file unsigned (only the arm64 slice keeps its
    # linker signature). Sign it ad hoc: macOS remembers a Documents-folder
    # grant only for a validly signed binary, and asks again on every run of
    # an unsigned one, which blocks a scheduled run until someone answers.
    codesign --force --sign - "target/$target/dist/enc-sync"
    codesign --verify --strict "target/$target/dist/enc-sync"
    ;;
  *-windows-msvc)
    # Link the C runtime statically, so the .exe needs no Visual C++ runtime.
    RUSTFLAGS="-C target-feature=+crt-static" "${cargo_build[@]}" --target "$target"
    exe=enc-sync.exe
    ;;
  *)
    "${cargo_build[@]}" --target "$target"
    ;;
esac

out=target/archive
folder=enc-sync-$target
rm -rf "$out"
mkdir -p "$out/$folder"
cp "target/$target/dist/$exe" README.md CHANGELOG.md LICENSE "$out/$folder/"

if [[ $exe == *.exe ]]; then
  archive=enc-sync-$version-$target.zip
  (cd "$out/$folder" && 7z a -tzip -bso0 "../$archive" "$exe" README.md CHANGELOG.md LICENSE)
else
  archive=enc-sync-$version-$target.tar.gz
  # COPYFILE_DISABLE keeps macOS tar from adding ._ metadata files.
  COPYFILE_DISABLE=1 tar -czf "$out/$archive" -C "$out" "$folder"
fi

echo "Built $out/$archive"
if [[ -n ${GITHUB_OUTPUT:-} ]]; then
  echo "name=$archive" >>"$GITHUB_OUTPUT"
  echo "path=$out/$archive" >>"$GITHUB_OUTPUT"
fi
