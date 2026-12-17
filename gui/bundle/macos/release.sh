#!/usr/bin/env bash
# Turn a built universal DBCrust.app into the DMGs people download (universal,
# Apple Silicon, and Intel): sign with Developer ID (hardened runtime),
# notarize, staple, package as ULMO DMGs, notarize each DMG, verify.
#
#   release.sh --adhoc [APP] [OUT_DIR]   package only: no certificate, no Apple
#   release.sh [APP] [OUT_DIR]           the real thing
#
# The real thing reads:
#   CODESIGN_IDENTITY   certificate name or SHA-1; default: the only
#                       "Developer ID Application" identity in the keychains
#   NOTARY_KEY_PATH, NOTARY_KEY_ID, NOTARY_ISSUER_ID   App Store Connect team key
#
# No entitlements on purpose: the app has no JIT, plug-ins, microphone or Apple
# events, so the hardened runtime needs no exception. Add one only for a crash
# that shows it is needed.
set -euo pipefail

cd "$(dirname "$0")/../../.."

adhoc=0
if [ "${1:-}" = "--adhoc" ]; then
    adhoc=1
    shift
fi
app="${1:-${CARGO_TARGET_DIR:-gui/target}/gui-release/bundle/DBCrust.app}"
out="${2:-${CARGO_TARGET_DIR:-gui/target}/gui-release/dist}"

die() { echo "error: $*" >&2; exit 1; }

[ -d "$app" ] || die "$app not found: run 'mise run gui:bundle -- --universal' first"
case "$(lipo -archs "$app/Contents/MacOS/DBCrust")" in
    *x86_64*arm64* | *arm64*x86_64*) ;;
    *) die "$app is not universal: run 'mise run gui:bundle -- --universal'" ;;
esac

# A library from the build machine (Homebrew…) would be missing on a user's Mac
foreign=$(otool -arch all -L "$app/Contents/MacOS/DBCrust" |
    awk '/^\t/ && $1 !~ "^(/usr/lib/|/System/Library/)" { print $1 }')
[ -z "$foreign" ] || die "the app needs libraries outside macOS: $foreign"

work=$(mktemp -d)
mounted=""
cleanup() {
    if [ -n "$mounted" ]; then
        hdiutil detach "$mounted" -force >/dev/null 2>&1 || true
    fi
    rm -rf "$work"
}
trap cleanup EXIT
mkdir -p "$out"

if [ "$adhoc" -eq 1 ]; then
    identity=-
    stamp=(--timestamp=none)
else
    : "${NOTARY_KEY_PATH:?}" "${NOTARY_KEY_ID:?}" "${NOTARY_ISSUER_ID:?}"
    identity="${CODESIGN_IDENTITY:-}"
    if [ -z "$identity" ]; then
        found=$(security find-identity -v -p codesigning |
            awk '/"Developer ID Application:/ { print $2 }' | sort -u)
        [ -n "$found" ] || die "no Developer ID Application identity in the keychains"
        [ "$(wc -l <<<"$found")" -eq 1 ] || die "several Developer ID identities: set CODESIGN_IDENTITY"
        identity=$found
    fi
    stamp=(--timestamp)
fi

notarize() { # file
    local result status id
    echo "Notarizing $(basename "$1") (usually minutes, at most 45)"
    # A rejected file still prints the JSON; only its status says so.
    result=$(xcrun notarytool submit "$1" --key "$NOTARY_KEY_PATH" --key-id "$NOTARY_KEY_ID" \
        --issuer "$NOTARY_ISSUER_ID" --wait --timeout 45m --output-format json) || true
    status=$(plutil -extract status raw -o - - <<<"$result" 2>/dev/null) || status=unknown
    id=$(plutil -extract id raw -o - - <<<"$result" 2>/dev/null) || id=
    if [ "$status" != "Accepted" ]; then
        echo "$result" >&2
        if [ -n "$id" ]; then
            xcrun notarytool log "$id" --key "$NOTARY_KEY_PATH" --key-id "$NOTARY_KEY_ID" \
                --issuer "$NOTARY_ISSUER_ID" >&2 || true
        fi
        die "notarization of $(basename "$1"): $status"
    fi
}

# Apple's ticket can take a moment to reach the CDN stapler reads
staple() { # file
    local try
    for try in 1 2 3 4 5; do
        xcrun stapler staple "$1" && return 0
        sleep $((try * 10))
    done
    die "could not staple $1"
}

# 1. The apps: universal + per-architecture slices thinned from it.
# One executable, nothing nested, so one signature per bundle (never --deep).
variants=(universal arm64 x86_64)
for variant in "${variants[@]}"; do
    staged="$work/stage/$variant/DBCrust.app"
    mkdir -p "$work/stage/$variant"
    ditto "$app" "$staged"
    if [ "$variant" != "universal" ]; then
        lipo -thin "$variant" "$staged/Contents/MacOS/DBCrust" -output "$staged/Contents/MacOS/DBCrust.thin"
        mv "$staged/Contents/MacOS/DBCrust.thin" "$staged/Contents/MacOS/DBCrust"
    fi
    xattr -cr "$staged"
    codesign --force --options runtime "${stamp[@]}" --sign "$identity" "$staged"
    codesign --verify --strict --verbose=2 "$staged"
done

# Stapled, so the first launch works offline once out of the DMG.
# Submitting all three bundles in one zip notarizes every CDHash in one trip.
if [ "$adhoc" -eq 0 ]; then
    ditto -c -k --keepParent "$work/stage" "$work/DBCrust-apps.zip"
    notarize "$work/DBCrust-apps.zip"
    for variant in "${variants[@]}"; do
        staple "$work/stage/$variant/DBCrust.app"
    done
fi

# 2. The DMGs (ULMO/LZMA; macOS 13+ already required) and verification.
host_arch=$(uname -m)
for variant in "${variants[@]}"; do
    dmg="$out/DBCrust-macos-$variant.dmg"
    ln -s /Applications "$work/stage/$variant/Applications"
    rm -f "$dmg" "$dmg.sha256"
    # hdiutil fails with "Resource busy" at random on CI runners
    for try in 1 2 3 4 5; do
        hdiutil create -volname DBCrust -srcfolder "$work/stage/$variant" -fs HFS+ -format ULMO -ov "$dmg" && break
        [ "$try" -lt 5 ] || die "hdiutil could not create $dmg"
        sleep $((try * 5))
    done
    codesign --force "${stamp[@]}" --sign "$identity" "$dmg"
    if [ "$adhoc" -eq 0 ]; then
        notarize "$dmg"
        staple "$dmg"
    fi

    # 3. What a user's Mac will check, on the app as it sits in the DMG
    mount="$work/mount-$variant"
    mkdir "$mount"
    hdiutil attach "$dmg" -readonly -nobrowse -noautoopen -mountpoint "$mount" >/dev/null
    mounted="$mount"
    codesign --verify --strict --verbose=2 "$mount/DBCrust.app"
    if [ "$variant" != "universal" ]; then
        [ "$(lipo -archs "$mount/DBCrust.app/Contents/MacOS/DBCrust")" = "$variant" ] ||
            die "$dmg did not contain only $variant"
    fi
    if [ "$adhoc" -eq 1 ]; then
        # It starts under the hardened runtime (headless: no window, no user files).
        # Rehearsals only: the app never runs where the signing credentials are.
        # Skip executing the non-native single-arch slice (Rosetta may be absent on CI).
        if [ "$variant" = "universal" ] || [ "$variant" = "$host_arch" ]; then
            "$mount/DBCrust.app/Contents/MacOS/DBCrust" --version >/dev/null
            "$mount/DBCrust.app/Contents/MacOS/DBCrust" --self-check >/dev/null
        fi
    else
        xcrun stapler validate "$mount/DBCrust.app"
        xcrun stapler validate "$dmg"
        spctl --assess --type execute --verbose=2 "$mount/DBCrust.app"
        spctl --assess --type open --context context:primary-signature --verbose=2 "$dmg"
    fi
    # Spotlight or a scanner can hold the volume for a moment
    for try in 1 2 3 4 5; do
        hdiutil detach "$mount" >/dev/null && break
        if [ "$try" -eq 5 ]; then
            hdiutil detach "$mount" -force >/dev/null
        else
            sleep $((try * 2))
        fi
    done
    mounted=""

    (cd "$out" && shasum -a 256 "$(basename "$dmg")" > "$(basename "$dmg").sha256")
    echo "Ready: $dmg"
done
