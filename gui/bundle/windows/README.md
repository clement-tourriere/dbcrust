# Packaging DBCrust for Windows

`bundle.ps1` builds DBCrust with a static C runtime (`-C target-feature=+crt-static`,
so no Visual C++ Redistributable is needed) and produces two unsigned beta
packages plus `.sha256` checksums:

- `DBCrust-windows-x86_64.zip` — portable archive containing `DBCrust.exe` and
  `LICENSE.txt`.
- `DBCrust-windows-x86_64-setup.exe` — per-user Inno Setup installer
  (`PrivilegesRequired=lowest`, no admin prompt, Start Menu shortcut, clean
  uninstaller).

## Local build (Windows)

Requires Rust 1.91+ (MSVC toolchain) and Inno Setup 6 (`ISCC.exe`):

```powershell
pwsh -File gui/bundle/windows/bundle.ps1
```

Pass `-SkipBuild -Binary path\to\dbcrust-gui.exe` to package an already-built
binary.

## Signing note

Windows builds are currently unsigned. Users will see a Windows Defender
SmartScreen prompt on first run, and Windows 11 Smart App Control (when set to
Enforce) can block unsigned installers outright.

## What not to change lightly

- **`AppId`** (`{8F6D5A92-4E3B-4A1E-9B7A-3C2D1E0F8A7B}`) in `DBCrust.iss`:
  changing it makes upgrades install a second copy instead of updating in place.
- **`AppUserModelID`** (`dev.dbcrust.DBCrust`) and the executable icon resource
  ID (`1` in `gui/build.rs`, loaded by `rune::set_app_icon_resource(1)`).
