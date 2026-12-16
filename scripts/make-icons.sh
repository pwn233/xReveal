#!/usr/bin/env bash
# Regenerates xReveal's app icons from assets/icon/xreveal.svg (#130): packaging/macos/AppIcon.icns
# and packaging/windows/xreveal.ico, plus the accent runtime icons (#305): assets/icons/<accent>.ico
# and <accent>.png, for the Look tab's Accent tinting the app icon while xReveal runs. Run on a Mac
# (AppKit renders the SVG, iconutil packs the .icns); the generated files are committed, so builds
# and CI never need this.
set -euo pipefail
cd "$(dirname "$0")/.."

work="$(mktemp -d)"
trap 'rm -r "$work"' EXIT
xcrun swiftc -O -module-cache-path "$work/mc" -o "$work/render-svg" scripts/render-svg.swift
render() { "$work/render-svg" "$3" "$2" "$1"; }

base="assets/icon/xreveal.svg"

# macOS: every size iconutil expects, 1x and 2x.
set_dir="$work/AppIcon.iconset"
mkdir -p "$set_dir"
for size in 16 32 128 256 512; do
  render "$size" "$set_dir/icon_${size}x${size}.png" "$base"
  render "$((size * 2))" "$set_dir/icon_${size}x${size}@2x.png" "$base"
done
iconutil -c icns "$set_dir" -o packaging/macos/AppIcon.icns

# Windows: one .ico holding PNG images (Windows Vista and later read PNG inside .ico).
sizes=(16 24 32 48 64 128 256)
for size in "${sizes[@]}"; do render "$size" "$work/ico-$size.png" "$base"; done
pack_ico() { /usr/bin/python3 -I - "$work" "$1" "$2" "${sizes[@]}" <<'PY'
import struct, sys
work, out, prefix = sys.argv[1], sys.argv[2], sys.argv[3]
sizes = [int(s) for s in sys.argv[4:]]
images = [open(f"{work}/{prefix}-{s}.png", "rb").read() for s in sizes]
header = struct.pack("<HHH", 0, 1, len(images))
offset = 6 + 16 * len(images)
entries, data = b"", b""
for size, png in zip(sizes, images):
    side = 0 if size >= 256 else size  # 0 means 256 in an .ico directory entry
    entries += struct.pack("<BBBBHHII", side, side, 0, 0, 1, 32, len(png), offset + len(data))
    data += png
open(out, "wb").write(header + entries + data)
PY
}
pack_ico packaging/windows/xreveal.ico ico

# The five accents and the violet runtime image (#305): assets/icons/<accent>.ico for Windows's
# WM_SETICON, <accent>.png for the macOS Dock. The accent SVG sources are committed, generated
# by scripts/make-accent-icons.py from the recipe in #301. The shipped icons above stay violet
# and byte-identical; the runtime violet .png is rendered from the original SVG.
mkdir -p assets/icons
render 512 assets/icons/violet.png "$base"
for accent in blue teal green amber pink; do
  svg="assets/icon/xreveal-$accent.svg"
  for size in "${sizes[@]}"; do render "$size" "$work/ico-$accent-$size.png" "$svg"; done
  pack_ico "assets/icons/$accent.ico" "ico-$accent"
  render 512 "assets/icons/$accent.png" "$svg"
done
echo "make-icons: wrote packaging/macos/AppIcon.icns, packaging/windows/xreveal.ico and assets/icons/"
