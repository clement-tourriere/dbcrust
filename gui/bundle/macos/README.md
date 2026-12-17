# Distributing DBCrust.app

People download `DBCrust-macos-arm64.dmg` (Apple Silicon), `DBCrust-macos-x86_64.dmg` (Intel),
or `DBCrust-macos-universal.dmg` (both architectures) from the GitHub Release: macOS 13 or
later, ULMO-compressed, signed with Developer ID and notarized by Apple. It is not on the Mac
App Store: the sandbox would block Docker, Vault, SSH and `password_command`.

| File | Role |
|---|---|
| `bundle.sh` | Builds `DBCrust.app` (`mise run gui:bundle`, `-- --universal` for both architectures, or `--slices BIN...` to lipo prebuilt slices) |
| `release.sh` | Signs, notarizes, staples and packages the universal and per-architecture DMGs; `--adhoc` rehearses without a certificate |
| `signing-setup.sh` | One-time setup: key, certificate checks, GitHub secrets |
| `.github/workflows/macos-app.yml` | Runs it all on `v*` tags, or by hand |

## One-time setup (about 20 minutes, on your Mac)

You need the **Account Holder** login of a paid Apple Developer Program membership, the
GitHub CLI signed in (`gh auth login`), and Xcode or its command line tools.

1. **Create the request.** `gui/bundle/macos/signing-setup.sh request` opens a Finder window on
   `DBCrust.certSigningRequest`.
2. **Create the certificate.** On
   [Certificates → +](https://developer.apple.com/account/resources/certificates/add): under
   *Software* choose **Developer ID Application** (not *Installer*, not *Apple Distribution*),
   *Continue*. If asked for a Sub-CA, choose **G2**: the previous one expires on 2027-02-01.
   Upload the request, then **Download** the `.cer`. Apple allows five of these certificates,
   so do not create spares.
3. **Create the notarization key.** In
   [App Store Connect → Users and Access → Integrations](https://appstoreconnect.apple.com/access/integrations/api),
   **Team Keys** tab (click *Request Access* first if it is shown), **+**: name
   `DBCrust notarization`, access **Developer**. Copy the **Issuer ID** above the list and
   download the `.p8`. Apple offers that download once; keep its file name.
4. **Check and store everything:**

   ```bash
   gui/bundle/macos/signing-setup.sh finish \
     ~/Downloads/developerID_application.cer ~/Downloads/AuthKey_XXXXXXXXXX.p8 ISSUER_ID
   ```

   It checks that the certificate matches your key and that Apple accepts the notary key, then
   fills the GitHub environment `macos-signing` (usable from `main` and `v*` tags only) and
   turns the workflow on for release tags.
5. **Back up** the three files it lists in your password manager, then delete them.
6. **Rehearse.** GitHub → *Actions* → *macOS app* → *Run workflow* on `main`, tag left empty.
   Download the `signed-dmg` artifact **in a browser** (so macOS quarantines it like a user's
   download), open it, drag DBCrust to Applications, launch it and connect to a database.
   macOS must name Apple as having checked it, never say "unidentified developer" or "damaged".

## Each release

Nothing: the release tag starts the workflow, and the DMG joins the GitHub Release when it is
done.

## When it fails

- **Apple's service was down or slow:** *Re-run failed jobs*. The build is kept for 7 days.
- **The packaging script was wrong:** fix it on `main`, then *Run workflow* on `main` with the
  tag filled in. The app is built from the tag and packaged by the script on `main`.
- **`Invalid`:** the job prints Apple's log, which names the file and the reason.
- **403 about an agreement:** the Account Holder has a new agreement to accept on
  [developer.apple.com/account](https://developer.apple.com/account).

## What not to change lightly

- **The bundle identifier** (`io.github.clement-tourriere.dbcrust`) and the **Apple team**: macOS ties keychain
  "Always Allow" answers and privacy permissions to both.
- **The certificate.** When it expires, published versions keep working and only new ones need a
  new certificate. *Revoking* it stops published versions from opening: do that only if the key
  leaked.
- **No entitlements, on purpose** (see `release.sh`).
