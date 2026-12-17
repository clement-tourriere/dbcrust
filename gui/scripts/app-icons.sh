#!/usr/bin/env bash
# Regenerate the desktop app icons from gui/assets/brand/dbcrust-icon.svg:
#   dbcrust-icon-{16,24,32,48,64,128,256,512}.png   Linux hicolor / window icon
#   dbcrust.ico                                     Windows exe & window icon
#
# Needs one SVG renderer (rsvg-convert, resvg, or Node's npx) and python3.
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

sizes=(16 24 32 48 64 128 256 512)
for size in "${sizes[@]}"; do
    render dbcrust-icon.svg "$size" "dbcrust-icon-$size.png"
done

# Assemble dbcrust.ico: 16..128 as 32-bit BGRA BMP DIBs (so Win32 LoadImageW
# loads them directly without pulling in WIC on the UI thread) and 256 as PNG
# for Explorer high-DPI views.
python3 - <<'PY'
import struct
import zlib
from pathlib import Path

def decode_rgba_png(path: Path) -> tuple[int, int, bytes]:
    data = path.read_bytes()
    assert data[:8] == b"\x89PNG\r\n\x1a\n", f"{path} is not a PNG"
    pos = 8
    width = height = bit_depth = color_type = interlace = None
    idat = bytearray()
    while pos < len(data):
        length, ctype = struct.unpack(">I4s", data[pos:pos + 8])
        chunk = data[pos + 8:pos + 8 + length]
        pos += 12 + length
        if ctype == b"IHDR":
            width, height, bit_depth, color_type, comp, filt, interlace = struct.unpack(">IIBBBBB", chunk)
            assert comp == 0 and filt == 0 and interlace == 0, f"unsupported PNG flags in {path}"
            assert bit_depth == 8 and color_type in (2, 6), f"expected 8-bit RGB/RGBA in {path}, got {bit_depth}/{color_type}"
        elif ctype == b"IDAT":
            idat.extend(chunk)
        elif ctype == b"IEND":
            break
    raw = zlib.decompress(bytes(idat))
    bpp = 4 if color_type == 6 else 3
    stride = width * bpp
    out = bytearray(width * height * bpp)
    prev = bytes(stride)
    idx = 0
    for y in range(height):
        ftype = raw[idx]
        idx += 1
        row = bytearray(raw[idx:idx + stride])
        idx += stride
        if ftype == 1:  # Sub
            for i in range(bpp, stride):
                row[i] = (row[i] + row[i - bpp]) & 0xFF
        elif ftype == 2:  # Up
            for i in range(stride):
                row[i] = (row[i] + prev[i]) & 0xFF
        elif ftype == 3:  # Average
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                row[i] = (row[i] + ((a + prev[i]) >> 1)) & 0xFF
        elif ftype == 4:  # Paeth
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                row[i] = (row[i] + pr) & 0xFF
        elif ftype != 0:
            raise ValueError(f"unsupported PNG filter {ftype} in {path}")
        out[y * stride:(y + 1) * stride] = row
        prev = bytes(row)
    if bpp == 3:
        rgba = bytearray(width * height * 4)
        for i in range(width * height):
            rgba[i * 4:i * 4 + 3] = out[i * 3:i * 3 + 3]
            rgba[i * 4 + 3] = 255
        return width, height, bytes(rgba)
    return width, height, bytes(out)

def png_to_bmp_dib(path: Path) -> bytes:
    w, h, rgba = decode_rgba_png(path)
    # BITMAPINFOHEADER (40 bytes): biHeight is doubled for XOR + AND masks.
    xor_bytes = bytearray(w * h * 4)
    for y in range(h):
        src_row = (h - 1 - y) * w * 4
        dst_row = y * w * 4
        for x in range(w):
            r, g, b, a = rgba[src_row + x * 4:src_row + x * 4 + 4]
            xor_bytes[dst_row + x * 4:dst_row + x * 4 + 4] = bytes((b, g, r, a))
    # 1-bit AND mask, rows padded to 32-bit boundary (alpha channel carries transparency).
    and_stride = ((w + 31) // 32) * 4
    and_bytes = bytearray(and_stride * h)
    for y in range(h):
        src_row = (h - 1 - y) * w * 4
        for x in range(w):
            if rgba[src_row + x * 4 + 3] == 0:
                and_bytes[y * and_stride + (x >> 3)] |= 1 << (7 - (x & 7))
    header = struct.pack(
        "<IiiHHIIiiII",
        40,              # biSize
        w,               # biWidth
        h * 2,           # biHeight (XOR + AND)
        1,               # biPlanes
        32,              # biBitCount
        0,               # biCompression (BI_RGB)
        len(xor_bytes) + len(and_bytes),  # biSizeImage
        0, 0, 0, 0,
    )
    return header + bytes(xor_bytes) + bytes(and_bytes)

bmp_sizes = [16, 24, 32, 48, 64, 128]
png_sizes = [256]

entries: list[tuple[int, bytes]] = []
for s in bmp_sizes:
    entries.append((s, png_to_bmp_dib(Path(f"dbcrust-icon-{s}.png"))))
for s in png_sizes:
    entries.append((s, Path(f"dbcrust-icon-{s}.png").read_bytes()))

out = bytearray()
out.extend(struct.pack("<HHH", 0, 1, len(entries)))  # ICONDIR: reserved=0, type=1 (ICO)
offset = 6 + 16 * len(entries)
for s, payload in entries:
    dim = 0 if s >= 256 else s
    out.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(payload), offset))
    offset += len(payload)
for _, payload in entries:
    out.extend(payload)

Path("dbcrust.ico").write_bytes(out)
print(f"Wrote dbcrust.ico ({len(out)} bytes, {len(entries)} sizes)")
PY
