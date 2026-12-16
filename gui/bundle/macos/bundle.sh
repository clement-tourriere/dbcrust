#!/usr/bin/env bash
# Build DBCrust.app (macOS) from the optimised desktop build.
#   mise run gui:bundle                 this Mac's architecture
#   mise run gui:bundle -- --universal  Apple Silicon + Intel in one binary
#   bash gui/bundle/macos/bundle.sh --slices BIN [BIN...]  package prebuilt slices
#   →  gui/target/gui-release/bundle/DBCrust.app
#
# The app gets an ad-hoc signature: enough to run where it was built. The
# signed, notarized download is made from it by `release.sh` (see README.md).
set -euo pipefail

caller_pwd="$PWD"
universal=0
prebuilt_slices=()

case "${1:-}" in
    "") ;;
    --universal)
        if [ $# -ne 1 ]; then
            echo "usage: bundle.sh [--universal | --slices BIN [BIN...]]" >&2
            exit 2
        fi
        universal=1
        ;;
    --slices)
        shift
        if [ $# -eq 0 ]; then
            echo "usage: bundle.sh [--universal | --slices BIN [BIN...]]" >&2
            exit 2
        fi
        for raw in "$@"; do
            case "$raw" in
                /*) resolved="$raw" ;;
                *) resolved="$caller_pwd/$raw" ;;
            esac
            if [ ! -f "$resolved" ]; then
                echo "error: slice not found: $raw" >&2
                exit 2
            fi
            prebuilt_slices+=("$resolved")
        done
        ;;
    *)
        echo "usage: bundle.sh [--universal | --slices BIN [BIN...]]" >&2
        exit 2
        ;;
esac

cd "$(dirname "$0")/../../.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' gui/Cargo.toml | head -1)
target="${CARGO_TARGET_DIR:-gui/target}"
# The oldest macOS the app runs on, for the Rust code, the C dependencies
# (SQLite, ring) and Info.plist alike. Rune's precompiled Metal shaders need 13.
export MACOSX_DEPLOYMENT_TARGET=13.0

if [ "${#prebuilt_slices[@]}" -gt 0 ]; then
    slices=("${prebuilt_slices[@]}")
else
    build=(cargo build --locked --manifest-path gui/Cargo.toml -p dbcrust-gui --profile gui-release)
    if [ "$universal" -eq 1 ]; then
        slices=()
        for triple in aarch64-apple-darwin x86_64-apple-darwin; do
            "${build[@]}" --target "$triple"
            slices+=("$target/$triple/gui-release/dbcrust-gui")
        done
    else
        "${build[@]}"
        slices=("$target/gui-release/dbcrust-gui")
    fi
fi

app="$target/gui-release/bundle/DBCrust.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
lipo -create "${slices[@]}" -output "$app/Contents/MacOS/DBCrust"
cp gui/bundle/macos/DBCrust.icns "$app/Contents/Resources/DBCrust.icns"
# Apple wants plain numbers: a pre-release (1.2.0-rc.1) is 1.2.0 in the plist
sed -e "s/__VERSION__/${version%%-*}/g" -e "s/__MIN_MACOS__/$MACOSX_DEPLOYMENT_TARGET/g" \
    gui/bundle/macos/Info.plist > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist" >/dev/null

codesign --force --sign - "$app"

echo "Built $app ($version, $(lipo -archs "$app/Contents/MacOS/DBCrust"))"
