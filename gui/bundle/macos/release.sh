#!/usr/bin/env bash
# Turn a built DBCrust.app into the DMG people download: sign with Developer ID
# (hardened runtime), notarize, staple, package, notarize the DMG, verify.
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
dmg="$out/DBCrust-macos-universal.dmg"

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
trap 'rm -rf "$work"' EXIT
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

# 1. The app: one executable, nothing nested, so one signature (never --deep)
staged="$work/dmg/DBCrust.app"
mkdir -p "$work/dmg"
ditto "$app" "$staged"
xattr -cr "$staged"
codesign --force --options runtime "${stamp[@]}" --sign "$identity" "$staged"
codesign --verify --strict --verbose=2 "$staged"

# Stapled, so the first launch works offline once it is out of the DMG
if [ "$adhoc" -eq 0 ]; then
    ditto -c -k --keepParent "$staged" "$work/DBCrust.zip"
    notarize "$work/DBCrust.zip"
    staple "$staged"
fi

# 2. The DMG: the app beside a link to /Applications
ln -s /Applications "$work/dmg/Applications"
rm -f "$dmg" "$dmg.sha256"
# hdiutil fails with "Resource busy" at random on CI runners
for try in 1 2 3 4 5; do
    hdiutil create -volname DBCrust -srcfolder "$work/dmg" -fs HFS+ -format UDZO -ov "$dmg" && break
    [ "$try" -lt 5 ] || die "hdiutil could not create the DMG"
    sleep $((try * 5))
done
codesign --force "${stamp[@]}" --sign "$identity" "$dmg"
if [ "$adhoc" -eq 0 ]; then
    notarize "$dmg"
    staple "$dmg"
fi

# 3. What a user's Mac will check, on the app as it sits in the DMG
mount="$work/mount"
mkdir "$mount"
hdiutil attach "$dmg" -readonly -nobrowse -noautoopen -mountpoint "$mount" >/dev/null
trap 'hdiutil detach "$mount" -force >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
codesign --verify --strict --verbose=2 "$mount/DBCrust.app"
if [ "$adhoc" -eq 1 ]; then
    # It starts under the hardened runtime (headless: no window, no user files).
    # Rehearsals only: the app never runs where the signing credentials are.
    "$mount/DBCrust.app/Contents/MacOS/DBCrust" --list-scenes >/dev/null
else
    xcrun stapler validate "$mount/DBCrust.app"
    xcrun stapler validate "$dmg"
    spctl --assess --type execute --verbose=2 "$mount/DBCrust.app"
    spctl --assess --type open --context context:primary-signature --verbose=2 "$dmg"
fi

(cd "$out" && shasum -a 256 "$(basename "$dmg")" > "$(basename "$dmg").sha256")
echo "Ready: $dmg"
