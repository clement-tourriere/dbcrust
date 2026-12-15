#!/usr/bin/env bash
# One-time signing setup, on the maintainer's Mac. See README.md for the pages
# to click through on Apple's side.
#
#   signing-setup.sh request
#       Creates the private key and DBCrust.certSigningRequest to upload.
#   signing-setup.sh finish CERT.cer AuthKey_XXXXXXXXXX.p8 ISSUER_ID
#       Checks both with Apple, then stores them in the GitHub environment
#       `macos-signing`, which only `main` and `v*` tags can use.
#
# Nothing secret is printed. Files stay in ~/.dbcrust-signing (mode 700) for
# you to back up, then delete.
set -euo pipefail
umask 077

repo=clement-tourriere/dbcrust
environment=macos-signing
dir="$HOME/.dbcrust-signing"
key="$dir/developer-id.key"
csr="$dir/DBCrust.certSigningRequest"
p12="$dir/developer-id.p12"
# Apple's LibreSSL: `security import` cannot read the .p12 of Homebrew's OpenSSL 3
openssl=/usr/bin/openssl

die() { echo "error: $*" >&2; exit 1; }
[ "$(uname)" = Darwin ] || die "run this on your Mac"

request() {
    [ ! -e "$key" ] || die "$key exists: a certificate may depend on it. Move it away to start over."
    mkdir -p "$dir"
    $openssl req -new -newkey rsa:2048 -nodes -sha256 -subj "/CN=DBCrust Developer ID" \
        -keyout "$key" -out "$csr" 2>/dev/null
    echo "Upload this file on https://developer.apple.com/account/resources/certificates/add"
    echo "  $csr"
    open -R "$csr"
}

finish() {
    [ "$#" -eq 3 ] || die "usage: signing-setup.sh finish CERT.cer AuthKey_XXXXXXXXXX.p8 ISSUER_ID"
    local cer=$1 p8=$2 issuer=$3 key_id subject tmp password
    [ -f "$key" ] || die "$key is missing: run 'signing-setup.sh request' first"
    [ -f "$cer" ] || die "$cer not found"
    [ -f "$p8" ] || die "$p8 not found"
    command -v gh >/dev/null || die "install the GitHub CLI: brew install gh"
    xcrun --find notarytool >/dev/null 2>&1 || die "install Xcode's tools: xcode-select --install"
    [ "$(gh api "repos/$repo" --jq .permissions.admin)" = true ] ||
        die "gh needs to be signed in as an admin of $repo: gh auth login"

    key_id=$(basename "$p8" | sed -n 's/^AuthKey_\([A-Z0-9]*\)\.p8$/\1/p')
    [ -n "$key_id" ] || die "keep Apple's file name, AuthKey_XXXXXXXXXX.p8: it holds the key id"

    tmp=$(mktemp -d)
    # shellcheck disable=SC2064  # expanded now: $tmp is local
    trap "rm -rf '$tmp'" EXIT
    $openssl x509 -inform DER -in "$cer" -out "$tmp/cert.pem" || die "$cer is not a certificate"
    subject=$($openssl x509 -in "$tmp/cert.pem" -noout -subject)
    case "$subject" in
        *"Developer ID Application:"*) ;;
        *) die "this is not a Developer ID Application certificate: $subject" ;;
    esac
    # Same public key, or the certificate answers another request
    [ "$($openssl x509 -in "$tmp/cert.pem" -noout -pubkey)" = "$($openssl rsa -in "$key" -pubout 2>/dev/null)" ] ||
        die "this certificate was not made from $csr"

    # The intermediate goes in the .p12, so the runner can build the chain. G2:
    # its predecessor expires on 2027-02-01.
    curl -fsSL https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer -o "$tmp/g2.cer"
    $openssl x509 -inform DER -in "$tmp/g2.cer" -out "$tmp/g2.pem"
    [ "$($openssl x509 -in "$tmp/cert.pem" -noout -issuer_hash)" = "$($openssl x509 -in "$tmp/g2.pem" -noout -subject_hash)" ] ||
        die "the certificate does not come from the G2 Sub-CA: create it again and choose G2"

    echo "Checking the App Store Connect key with Apple..."
    xcrun notarytool history --key "$p8" --key-id "$key_id" --issuer "$issuer" >/dev/null ||
        die "Apple refused the key: check the issuer id, and that it is a Team key"

    password=$($openssl rand -hex 24)
    printf '%s' "$password" > "$dir/developer-id.password"
    $openssl pkcs12 -export -inkey "$key" -in "$tmp/cert.pem" -certfile "$tmp/g2.pem" \
        -name "DBCrust Developer ID" -passout "file:$dir/developer-id.password" -out "$p12"

    echo "Storing the secrets in the GitHub environment '$environment' of ${repo}..."
    gh api --silent -X PUT "repos/$repo/environments/$environment" --input - <<'JSON'
{"deployment_branch_policy": {"protected_branches": false, "custom_branch_policies": true}}
JSON
    local existing policy
    existing=$(gh api "repos/$repo/environments/$environment/deployment-branch-policies" \
        --jq '.branch_policies[].name')
    for policy in "branch main" "tag v*"; do
        grep -qxF "${policy#* }" <<<"$existing" ||
            gh api --silent -X POST "repos/$repo/environments/$environment/deployment-branch-policies" \
                -f "type=${policy%% *}" -f "name=${policy#* }"
    done
    secret() { gh secret set "$1" --repo "$repo" --env "$environment"; } # value on stdin
    base64 < "$p12" | secret DEVELOPER_ID_P12_BASE64
    printf '%s' "$password" | secret DEVELOPER_ID_P12_PASSWORD
    secret NOTARY_KEY_P8 < "$p8"
    printf '%s' "$key_id" | secret NOTARY_KEY_ID
    printf '%s' "$issuer" | secret NOTARY_ISSUER_ID
    # From now on, release tags build the app too
    gh variable set MACOS_SIGNING_ENABLED --repo "$repo" --body true

    cat <<EOF

Done: $subject
Expires: $($openssl x509 -in "$tmp/cert.pem" -noout -enddate | cut -d= -f2)

Now save these in your password manager, then delete them from this Mac:
  $p12
  $dir/developer-id.password
  $p8
  rm -rf "$dir"
EOF
}

case "${1:-}" in
    request) request ;;
    finish) shift; finish "$@" ;;
    *) sed -n '2,14s/^# \{0,1\}//p' "$0" >&2; exit 2 ;;
esac
