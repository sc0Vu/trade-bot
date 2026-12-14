#!/usr/bin/env python3
"""Draws the app icon: three rising white candles on a blue rounded square.

Standard library only (no PIL), so anyone can regenerate it:

    python3 deploy/app/make-icon.py icon-1024.png 1024
    sips -z 512 512 icon-1024.png --out crates/api/src/icon-512.png
    sips -z 192 192 icon-1024.png --out crates/api/src/icon-192.png

The release workflow builds the macOS `.icns` from `icon-512.png`.
"""
import struct
import sys
import zlib

BLUE = (37, 99, 235)
WHITE = (255, 255, 255)


def clamp(v):
    return max(0.0, min(1.0, v))


def overlap(a0, a1, b0, b1):
    return max(0.0, min(a1, b1) - max(a0, b0))


def main(path, n):
    radius = 0.22 * n
    # Candles as (x centre, body top, body bottom, wick top, wick bottom),
    # in units of the icon's side.
    candles = [
        (0.30, 0.56, 0.74, 0.50, 0.80),
        (0.50, 0.40, 0.62, 0.33, 0.68),
        (0.70, 0.22, 0.46, 0.16, 0.52),
    ]
    body_w, wick_w = 0.12 * n, 0.03 * n
    rects = []
    for cx, bt, bb, wt, wb in candles:
        x = cx * n
        rects.append((x - body_w / 2, bt * n, x + body_w / 2, bb * n))
        rects.append((x - wick_w / 2, wt * n, x + wick_w / 2, wb * n))
    rows = []
    for y in range(n):
        row = bytearray([0])
        for x in range(n):
            px, py = x + 0.5, y + 0.5
            # Rounded square: distance to the nearest corner circle.
            dx = max(radius - px, px - (n - radius), 0.0)
            dy = max(radius - py, py - (n - radius), 0.0)
            d = (dx * dx + dy * dy) ** 0.5
            bg = clamp(radius - d + 0.5) if (dx or dy) else 1.0
            fg = 0.0
            for x0, y0, x1, y1 in rects:
                fg = max(fg, overlap(x, x + 1, x0, x1) * overlap(y, y + 1, y0, y1))
            rgb = [round(b + (w - b) * fg) for b, w in zip(BLUE, WHITE)]
            row += bytes(rgb + [round(255 * bg)])
        rows.append(bytes(row))

    def chunk(kind, data):
        c = kind + data
        return struct.pack(">I", len(data)) + c + struct.pack(">I", zlib.crc32(c))

    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(b"".join(rows), 9))
    png += chunk(b"IEND", b"")
    with open(path, "wb") as f:
        f.write(png)


if __name__ == "__main__":
    main(sys.argv[1], int(sys.argv[2]))
