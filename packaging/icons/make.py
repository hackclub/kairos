#!/usr/bin/env python3
"""Draws the app's icons from the mark: kairos.png (Linux), kairos.ico (Windows) and Kairos.icns (macOS)."""
import re
import struct
import zlib
from pathlib import Path

HERE = Path(__file__).parent
MARK = re.findall(r'"([#o.]{9})"', (HERE / "../../crates/core/src/brand.rs").read_text())
# The window's own icon color, which shows on a light taskbar and on a dark one.
COLOR = (0x7A, 0x70, 0xE6)
FINE = 9


def draw(size, fill=1.0):
    """RGBA rows. Whole pixels to a cell, except when that would leave the mark tiny."""
    cell = int(size * fill) // 9
    if cell > 1:
        left, full, none = (size - 9 * cell) // 2, bytes(COLOR) + b"\xff", bytes(COLOR) + b"\0"
        pad = lambda row: none * left + row + none * (size - 9 * cell - left)
        rows = [pad(b"".join((none if c == "." else full) * cell for c in line)) for line in MARK for _ in range(cell)]
        blank = [pad(none * 9 * cell)]
        return blank * left + rows + blank * (size - 9 * cell - left)
    cell = size * fill / 9
    left = (size - 9 * cell) / 2
    solid = lambda x, y: 0 <= x < 9 and 0 <= y < 9 and MARK[int(y)][int(x)] != "."
    at = lambda i, k: (i + (k + 0.5) / FINE - left) / cell
    rows = []
    for y in range(size):
        row = b""
        for x in range(size):
            hits = sum(solid(at(x, i), at(y, j)) for i in range(0, FINE, 2) for j in range(0, FINE, 2))
            row += bytes(COLOR) + bytes([round(255 * hits / 25)])
        rows.append(row)
    return rows


def png(size, fill=1.0):
    chunk = lambda kind, data: struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    data = zlib.compress(b"".join(b"\0" + r for r in draw(size, fill)), 9)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)) + chunk(b"IDAT", data) + chunk(b"IEND", b"")


def bmp(size):
    head = struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, 0, 0, 0, 0, 0)
    swap = lambda r: b"".join(bytes([r[i + 2], r[i + 1], r[i], r[i + 3]]) for i in range(0, len(r), 4))
    return head + b"".join(swap(r) for r in reversed(draw(size))) + bytes((size + 31) // 32 * 4 * size)


def ico(sizes):
    images = [png(s) if s == 256 else bmp(s) for s in sizes]
    at, head = 6 + 16 * len(sizes), struct.pack("<HHH", 0, 1, len(sizes))
    for s, i in zip(sizes, images):
        head += struct.pack("<BBBBHHII", s % 256, s % 256, 0, 0, 1, 32, len(i), at)
        at += len(i)
    return head + b"".join(images)


def icns(kinds):
    # Apple's icons leave a margin.
    body = b"".join(k + struct.pack(">I", len(p) + 8) + p for k, p in ((k, png(s, 0.82)) for k, s in kinds))
    return b"icns" + struct.pack(">I", len(body) + 8) + body


(HERE / "kairos.png").write_bytes(png(256))
(HERE / "kairos.ico").write_bytes(ico([16, 20, 24, 32, 40, 48, 64, 256]))
(HERE / "Kairos.icns").write_bytes(icns([(b"ic11", 32), (b"ic12", 64), (b"ic07", 128), (b"ic08", 256), (b"ic09", 512), (b"ic10", 1024)]))
