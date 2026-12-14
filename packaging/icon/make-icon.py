#!/usr/bin/env python3
"""Render the app icon (a camera on a stand, in the dashboard's green) without
third-party packages. Writes icon.png (1024 px, macOS .icns source), icon.ico
(Windows executable) and ../../app/assets/icon-64.rgba (window and tray icon).
Usage: python3 packaging/icon/make-icon.py"""
import math
import os
import struct
import zlib

HERE = os.path.dirname(os.path.abspath(__file__))
GREEN_TOP, GREEN_BOTTOM = (0x2F, 0x74, 0x4D), (0x1C, 0x4A, 0x30)
CREAM, LENS, GLINT, LED = (0xF6, 0xF8, 0xF4), (0x20, 0x23, 0x1F), (0x9F, 0xC9, 0xAE), (0xF2, 0x9E, 0x8E)


def rounded_box(x, y, cx, cy, hw, hh, r):
    qx, qy = abs(x - cx) - hw + r, abs(y - cy) - hh + r
    return math.hypot(max(qx, 0), max(qy, 0)) + min(max(qx, qy), 0) - r


def circle(x, y, cx, cy, r):
    return math.hypot(x - cx, y - cy) - r


def render(size):
    """Shapes are signed distances in a 0..1 square; one pixel of soft edge."""
    px = 1 / size
    out = bytearray()
    for j in range(size):
        y = (j + 0.5) / size
        for i in range(size):
            x = (i + 0.5) / size
            # macOS icon grid: the tile fills ~80 % of the canvas.
            layers = [
                (rounded_box(x, y, 0.5, 0.5, 0.41, 0.41, 0.09),
                 tuple(round(a + (b - a) * y) for a, b in zip(GREEN_TOP, GREEN_BOTTOM))),
                (rounded_box(x, y, 0.5, 0.735, 0.17, 0.035, 0.035), CREAM),  # foot
                (rounded_box(x, y, 0.5, 0.65, 0.04, 0.08, 0.02), CREAM),  # neck
                (circle(x, y, 0.5, 0.44, 0.215), CREAM),  # head
                (circle(x, y, 0.5, 0.44, 0.115), LENS),
                (circle(x, y, 0.5, 0.44, 0.06), GREEN_BOTTOM),
                (circle(x, y, 0.465, 0.405, 0.025), GLINT),
                (circle(x, y, 0.5, 0.275, 0.018), LED),
            ]
            r = g = b = a = 0.0
            for d, colour in layers:
                cover = min(max(0.5 - d / px, 0.0), 1.0)
                if cover:
                    r, g, b = (c * cover + o * (1 - cover) for c, o in zip(colour, (r, g, b)))
                    a = cover + a * (1 - cover)
            # Composited premultiplied; PNG and the icon APIs want straight alpha.
            if a:
                r, g, b = r / a, g / a, b / a
            out += bytes((round(r), round(g), round(b), round(a * 255)))
    return bytes(out)


def png(size, rgba):
    rows = b"".join(b"\0" + rgba[k * size * 4:(k + 1) * size * 4] for k in range(size))
    chunk = lambda kind, data: struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))


def ico(images):
    """ICO with embedded PNGs (Vista and later)."""
    head, body, offset = struct.pack("<HHH", 0, 1, len(images)), b"", 6 + 16 * len(images)
    for size, data in images:
        head += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(data), offset)
        body += data
        offset += len(data)
    return head + body


if __name__ == "__main__":
    with open(os.path.join(HERE, "icon.png"), "wb") as f:
        f.write(png(1024, render(1024)))
    with open(os.path.join(HERE, "icon.ico"), "wb") as f:
        f.write(ico([(s, png(s, render(s))) for s in (16, 24, 32, 48, 64, 256)]))
    with open(os.path.join(HERE, "..", "..", "app", "assets", "icon-64.rgba"), "wb") as f:
        f.write(render(64))
