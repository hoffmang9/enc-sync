#!/usr/bin/env bash
# Make the macOS and Windows icons from packaging/icon.svg (on macOS), then
# commit them:
#
#   scripts/make-icons.sh
#
# packaging/macos/enc-sync.icns is the .dmg's volume icon (package.sh).
# packaging/windows/enc-sync.ico is enc-sync.exe's icon (build.rs) and the
# installer's icon in Settings > Apps (enc-sync.wxs).
set -euo pipefail

cd "$(dirname "$0")/.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

png() { sips -s format png -z "$1" "$1" packaging/icon.svg --out "$2" > /dev/null; }

mkdir "$tmp/enc-sync.iconset"
for size in 16 32 128 256 512; do
  png "$size" "$tmp/enc-sync.iconset/icon_${size}x${size}.png"
  png $((size * 2)) "$tmp/enc-sync.iconset/icon_${size}x${size}@2x.png"
done
iconutil -c icns -o packaging/macos/enc-sync.icns "$tmp/enc-sync.iconset"

# An .ico of PNG images, which Windows reads since Vista.
sizes=(16 24 32 48 64 256)
for size in "${sizes[@]}"; do png "$size" "$tmp/$size.png"; done
python3 - "$tmp" packaging/windows/enc-sync.ico "${sizes[@]}" <<'PY'
import struct, sys
folder, out, sizes = sys.argv[1], sys.argv[2], [int(s) for s in sys.argv[3:]]
images = [open(f"{folder}/{size}.png", "rb").read() for size in sizes]
offset = 6 + 16 * len(images)
entries = b""
for size, image in zip(sizes, images):
    # Width and height 0 mean 256.
    entries += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(image), offset)
    offset += len(image)
with open(out, "wb") as f:
    f.write(struct.pack("<HHH", 0, 1, len(images)) + entries + b"".join(images))
PY
