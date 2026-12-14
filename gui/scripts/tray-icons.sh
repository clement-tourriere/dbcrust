#!/usr/bin/env bash
# Regenerate the tray icons of the desktop app (commit the PNGs):
#   dbcrust-tray-template-{18,36}.png   macOS menu bar, from the glyph
#   dbcrust-tray-color-{16,20,24,32,48}.png   elsewhere, from the app icon
# Needs one SVG renderer: rsvg-convert (librsvg), resvg, or Node's npx.
set -euo pipefail

cd "$(dirname "$0")/../assets/brand"

render() { # <svg> <size> <png>
    if command -v rsvg-convert >/dev/null 2>&1; then
        rsvg-convert --width "$2" --height "$2" --output "$3" "$1"
    elif command -v resvg >/dev/null 2>&1; then
        resvg --width "$2" --height "$2" "$1" "$3"
    else
        npx --yes @resvg/resvg-js-cli@2.6.2-beta.1 --fit-width "$2" "$1" "$3" >/dev/null
    fi
}

for size in 18 36; do
    render dbcrust-tray-template.svg "$size" "dbcrust-tray-template-$size.png"
done
for size in 16 20 24 32 48; do
    render dbcrust-icon.svg "$size" "dbcrust-tray-color-$size.png"
done
