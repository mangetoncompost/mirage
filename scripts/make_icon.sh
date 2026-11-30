#!/bin/bash
# Rebuild the app icon from its vector source: assets/icon.svg ->
# assets/Mirage.png (1024 px) and assets/Mirage.icns (16 to 1024 px, Retina
# sizes included), each size rendered from the vector, not scaled down.
#
# Needs rsvg-convert (brew install librsvg) and macOS's iconutil.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SVG="$ROOT/assets/icon.svg"
ICONSET="$(mktemp -d)/Mirage.iconset"
mkdir -p "$ICONSET"

for size in 16 32 128 256 512; do
  rsvg-convert -w "$size" -h "$size" "$SVG" -o "$ICONSET/icon_${size}x${size}.png"
  rsvg-convert -w $((size * 2)) -h $((size * 2)) "$SVG" -o "$ICONSET/icon_${size}x${size}@2x.png"
done
iconutil -c icns "$ICONSET" -o "$ROOT/assets/Mirage.icns"
rsvg-convert -w 1024 -h 1024 "$SVG" -o "$ROOT/assets/Mirage.png"
echo "Done: assets/Mirage.icns, assets/Mirage.png"
