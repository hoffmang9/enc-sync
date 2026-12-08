#!/usr/bin/env bash
# Build the release binary for one target:
#
#   scripts/build-binary.sh <target>
#
# <target> is a Rust target triple, or universal-apple-darwin for one macOS
# binary for both aarch64 and x86_64 (both Rust targets must be installed).
# Leaves the binary in target/<target>/dist/ (enc-sync, or enc-sync.exe).
#
# The macOS binary is signed with the Developer ID identity in
# MACOS_SIGN_IDENTITY when it is set (scripts/macos-import-certificate.sh
# sets it in CI), with the hardened runtime and a secure timestamp, as
# notarization requires. Otherwise it is signed ad hoc. CI signs the Windows
# binary in a later step. armv7 (32-bit Raspberry Pi OS) is cross-compiled
# with cargo-zigbuild, which needs Zig.
set -euo pipefail

cd "$(dirname "$0")/.."
# shellcheck source=scripts/lib.sh
source scripts/lib.sh

target=${1:?"usage: $0 <target>"}
cargo_build=(cargo build --locked --profile dist)

case $target in
  universal-apple-darwin)
    "${cargo_build[@]}" --target aarch64-apple-darwin --target x86_64-apple-darwin
    bin=$(binary_path "$target")
    mkdir -p "$(dirname "$bin")"
    lipo -create -output "$bin" \
      target/aarch64-apple-darwin/dist/enc-sync target/x86_64-apple-darwin/dist/enc-sync
    # lipo leaves the combined file unsigned (only the arm64 slice keeps its
    # linker signature), and macOS asks for Documents access on every run of
    # an unsigned binary, so it must be signed one way or the other.
    if [[ -n ${MACOS_SIGN_IDENTITY:-} ]]; then
      codesign --force --sign "$MACOS_SIGN_IDENTITY" --identifier "$macos_identifier" \
        --options runtime --timestamp "$bin"
    else
      echo "MACOS_SIGN_IDENTITY is not set: signing ad hoc"
      codesign --force --sign - --identifier "$macos_identifier" "$bin"
    fi
    codesign --verify --strict --verbose=2 "$bin"
    ;;
  armv7-unknown-linux-musleabihf)
    cargo zigbuild --locked --profile dist --target "$target"
    ;;
  *-windows-msvc)
    # Link the C runtime statically, so the .exe needs no Visual C++ runtime.
    RUSTFLAGS="-C target-feature=+crt-static" "${cargo_build[@]}" --target "$target"
    ;;
  *)
    "${cargo_build[@]}" --target "$target"
    ;;
esac

echo "Built $(binary_path "$target")"
