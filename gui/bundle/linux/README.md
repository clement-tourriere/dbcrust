# Packaging DBCrust for Linux

`bundle.sh` turns a built `dbcrust-gui` release binary into two unsigned
packages (beta) plus `.sha256` checksums:

- `DBCrust-linux-<x86_64|aarch64>.tar.gz` — a prefix tree (`bin/dbcrust-gui`,
  `share/applications/dev.dbcrust.DBCrust.desktop`, AppStream metainfo,
  hicolor icons, licence) that installs by extracting into `~/.local`.
- `DBCrust-linux-<amd64|arm64>.deb` — a Debian/Ubuntu package built from the
  same tree with `dpkg-deb`, declaring both linked and dlopened runtime
  dependencies (Wayland, X11/XCB, xkbcommon, fontconfig, D-Bus, Vulkan/EGL).

## Local build

```bash
cargo build --locked --manifest-path gui/Cargo.toml -p dbcrust-gui --profile gui-release
bash gui/bundle/linux/bundle.sh
```

Set `MAX_GLIBC=2.35` to enforce the Ubuntu 22.04 glibc symbol ceiling (the
`.github/workflows/desktop-app.yml` workflow builds on `ubuntu-22.04` and
`ubuntu-22.04-arm` and enforces this check).

## What not to change lightly

- **Application ID**: `dev.dbcrust.DBCrust` is shared by `rune::set_app_id`,
  the Wayland `app_id`, X11 `WM_CLASS`, the `.desktop` file name, the hicolor
  icon name, AppStream `<id>`, single-instance lock, and tray icon ID.
