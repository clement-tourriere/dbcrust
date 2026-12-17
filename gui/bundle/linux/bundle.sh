#!/usr/bin/env bash
# Package a built Linux dbcrust-gui binary into:
#   DBCrust-linux-<x86_64|aarch64>.tar.gz  (extracts directly into ~/.local)
#   DBCrust-linux-<amd64|arm64>.deb        (installs under /usr with dpkg-deb)
# plus .sha256 checksums for both.
#
# Usage:
#   gui/bundle/linux/bundle.sh [BINARY] [OUT_DIR]
#
# Optional environment variables:
#   MAX_GLIBC   fail if the binary requires a newer GLIBC symbol (e.g. 2.35)
set -euo pipefail

cd "$(dirname "$0")/../../.."

bin="${1:-${CARGO_TARGET_DIR:-gui/target}/gui-release/dbcrust-gui}"
out="${2:-${CARGO_TARGET_DIR:-gui/target}/gui-release/dist}"

die() { echo "error: $*" >&2; exit 1; }

[ -f "$bin" ] || die "$bin not found: build with 'cargo build --locked --manifest-path gui/Cargo.toml -p dbcrust-gui --profile gui-release'"
[ -x "$bin" ] || die "$bin is not executable"

version=$(sed -n 's/^version = "\(.*\)"/\1/p' gui/Cargo.toml | head -1)
[ -n "$version" ] || die "could not read version from gui/Cargo.toml"

# Detect target architecture from the ELF header so packaging matches the binary.
machine=$(readelf -h "$bin" 2>/dev/null | awk -F: '/Machine:/ { gsub(/^[ \t]+/, "", $2); print $2; exit }')
case "$machine" in
    *"X86-64"* | *"AMD x86-64"*)
        tar_arch="x86_64"
        deb_arch="amd64"
        ;;
    *"AArch64"*)
        tar_arch="aarch64"
        deb_arch="arm64"
        ;;
    *)
        die "unsupported ELF architecture: ${machine:-unknown}"
        ;;
esac

# Verify only expected base system libraries are DT_NEEDED (no Homebrew/nix/
# custom-prefix libraries, no libssl/libcrypto since DBCrust uses rustls+ring).
needed=$(readelf -d "$bin" | awk -F'[][]' '/\(NEEDED\)/ { print $2 }')
unexpected=()
while IFS= read -r lib; do
    [ -z "$lib" ] && continue
    case "$lib" in
        libc.so.6 | libm.so.6 | libdl.so.2 | libpthread.so.0 | librt.so.1 | \
        libgcc_s.so.1 | ld-linux-*.so.* | \
        libxkbcommon.so.0 | libxkbcommon-x11.so.0 | \
        libfontconfig.so.1 | libdbus-1.so.3 | \
        libwayland-client.so.0 | libX11.so.6 | libxcb.so.1)
            ;;
        *)
            unexpected+=("$lib")
            ;;
    esac
done <<<"$needed"
if [ "${#unexpected[@]}" -gt 0 ]; then
    die "unexpected linked libraries in $bin: ${unexpected[*]}"
fi

# Optionally enforce the maximum GLIBC symbol version (e.g. MAX_GLIBC=2.35 in CI).
if [ -n "${MAX_GLIBC:-}" ]; then
    max_found=$(readelf --version-info "$bin" 2>/dev/null \
        | grep -oE 'GLIBC_[0-9]+\.[0-9]+(\.[0-9]+)?' \
        | sed 's/^GLIBC_//' \
        | sort -V \
        | tail -n 1 || true)
    if [ -n "$max_found" ]; then
        highest=$(printf '%s\n%s\n' "$MAX_GLIBC" "$max_found" | sort -V | tail -n 1)
        if [ "$highest" != "$MAX_GLIBC" ]; then
            die "$bin requires GLIBC_$max_found (floor is GLIBC_$MAX_GLIBC)"
        fi
        echo "Verified glibc floor: max required GLIBC_$max_found <= $MAX_GLIBC"
    fi
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$out"

prefix="$work/prefix"
mkdir -p \
    "$prefix/bin" \
    "$prefix/share/applications" \
    "$prefix/share/metainfo" \
    "$prefix/share/doc/dbcrust-gui" \
    "$prefix/share/icons/hicolor/scalable/apps"

install -m 0755 "$bin" "$prefix/bin/dbcrust-gui"
install -m 0644 gui/bundle/linux/dev.dbcrust.DBCrust.desktop \
    "$prefix/share/applications/dev.dbcrust.DBCrust.desktop"

release_date=$(date -u +%Y-%m-%d)
sed -e "s/__VERSION__/$version/g" -e "s/__DATE__/$release_date/g" \
    gui/bundle/linux/dev.dbcrust.DBCrust.metainfo.xml \
    > "$prefix/share/metainfo/dev.dbcrust.DBCrust.metainfo.xml"
chmod 0644 "$prefix/share/metainfo/dev.dbcrust.DBCrust.metainfo.xml"

for size in 16 24 32 48 64 128 256 512; do
    dir="$prefix/share/icons/hicolor/${size}x${size}/apps"
    mkdir -p "$dir"
    install -m 0644 "gui/assets/brand/dbcrust-icon-${size}.png" \
        "$dir/dev.dbcrust.DBCrust.png"
done
install -m 0644 gui/assets/brand/dbcrust-icon.svg \
    "$prefix/share/icons/hicolor/scalable/apps/dev.dbcrust.DBCrust.svg"
install -m 0644 LICENSE "$prefix/share/doc/dbcrust-gui/LICENSE"

if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "$prefix/share/applications/dev.dbcrust.DBCrust.desktop"
fi
if command -v appstreamcli >/dev/null 2>&1; then
    appstreamcli validate --no-net "$prefix/share/metainfo/dev.dbcrust.DBCrust.metainfo.xml"
fi

# 1. Tarball: prefix tree that extracts straight into ~/.local
tarball="$out/DBCrust-linux-${tar_arch}.tar.gz"
tar --sort=name --owner=0 --group=0 --numeric-owner \
    -C "$prefix" -czf "$tarball" bin share

# 2. Debian package from the same tree under /usr
deb_root="$work/deb"
mkdir -p "$deb_root/DEBIAN" "$deb_root/usr"
cp -a "$prefix/bin" "$prefix/share" "$deb_root/usr/"

# Debian pre-release convention: 1.2.0-rc.1 -> 1.2.0~rc.1
deb_version="${version/-/\~}"
installed_kb=$(du -sk "$deb_root/usr" | awk '{ print $1 }')

cat > "$deb_root/DEBIAN/control" <<EOF
Package: dbcrust-gui
Version: ${deb_version}
Section: database
Priority: optional
Architecture: ${deb_arch}
Installed-Size: ${installed_kb}
Maintainer: DBCrust Authors <https://github.com/clement-tourriere/dbcrust>
Homepage: https://clement-tourriere.github.io/dbcrust/
Depends: libc6 (>= 2.35), libgcc-s1, libdbus-1-3, libfontconfig1, libwayland-client0, libx11-6, libxcb1, libxkbcommon0, libxkbcommon-x11-0, libvulkan1 | libegl1
Recommends: mesa-vulkan-drivers, xdg-desktop-portal
Description: Native multi-engine database workbench
 DBCrust is a native, GPU-rendered database client for PostgreSQL,
 MySQL/MariaDB, SQLite, ClickHouse, MongoDB, Elasticsearch, Redis/Valkey,
 SQL Server, Amazon Redshift, libSQL/Turso, InfluxDB, White Dragon, and
 Parquet, CSV, and JSON files.
EOF

deb="$out/DBCrust-linux-${deb_arch}.deb"
dpkg-deb --root-owner-group --build "$deb_root" "$deb" >/dev/null

(
    cd "$out"
    sha256sum "$(basename "$tarball")" > "$(basename "$tarball").sha256"
    sha256sum "$(basename "$deb")" > "$(basename "$deb").sha256"
)

echo "Ready:"
echo "  $tarball"
echo "  $deb"
