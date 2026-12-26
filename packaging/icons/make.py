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


def draw(size):
    """RGBA rows. Whole pixels to a cell, except when that would leave the mark tiny."""
    cell = size // 9
    if cell > 1:
        left, full, none = (size - 9 * cell) // 2, bytes(COLOR) + b"\xff", bytes(COLOR) + b"\0"
        pad = lambda row: none * left + row + none * (size - 9 * cell - left)
        rows = [pad(b"".join((none if c == "." else full) * cell for c in line)) for line in MARK for _ in range(cell)]
        blank = [pad(none * 9 * cell)]
        return blank * left + rows + blank * (size - 9 * cell - left)
    cell = size / 9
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


def corner():
    """The corner of Apple's icon shape, from its left side to its top, as (across, down) in corner radii."""
    side = [(0, 1.52866), (0, 1.08849), (0, 0.86841), (0.07491, 0.63149)]
    middle = [(0.07491, 0.63149), (0.16906, 0.37282), (0.37282, 0.16906), (0.63149, 0.07491)]
    for curve in (side, middle, [(y, x) for x, y in reversed(side)]):
        for i in range(65):
            t = i / 64
            yield tuple(a * (1 - t) ** 3 + 3 * b * t * (1 - t) ** 2 + 3 * c * t * t * (1 - t) + d * t ** 3 for a, b, c, d in zip(*curve))


CORNER = list(corner())


def tile(size):
    """The mark on a white tile, in the shape and margins of Apple's icon template: 824 of 1024, with corners of 185.4."""
    edge, radius, cell = size * 100 / 1024, size * 185.4 / 1024, size // 16

    def inset(y):
        down = (min(y, size - y) - edge) / radius
        if down < 0:
            return size / 2
        (x0, y0), (x1, y1) = next((p for p in zip(CORNER, CORNER[1:]) if p[0][1] >= down > p[1][1]), ((0, 0), (0, 1)))
        return edge + radius * (x0 + (x1 - x0) * (down - y0) / (y1 - y0))

    left, rows = (size - 9 * cell) // 2, []
    for y in range(size):
        starts = [inset(y + (k + 0.5) / FINE) for k in range(FINE)]
        row = bytearray()
        for x in range(size):
            i, j = (x - left) // cell, (y - left) // cell
            if 0 <= i < 9 and 0 <= j < 9 and MARK[j][i] != ".":
                row += bytes(COLOR) + b"\xff"
            else:
                covered = sum(max(0, min(x + 1, size - s) - max(x, s)) for s in starts) / FINE
                row += b"\xff\xff\xff" + bytes([round(255 * covered)])
        rows.append(bytes(row))
    return rows


def png(rows):
    size = len(rows)
    chunk = lambda kind, data: struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    data = zlib.compress(b"".join(b"\0" + r for r in rows), 9)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)) + chunk(b"IDAT", data) + chunk(b"IEND", b"")


def bmp(size):
    head = struct.pack("<IiiHHIIiiII", 40, size, size * 2, 1, 32, 0, 0, 0, 0, 0, 0)
    swap = lambda r: b"".join(bytes([r[i + 2], r[i + 1], r[i], r[i + 3]]) for i in range(0, len(r), 4))
    return head + b"".join(swap(r) for r in reversed(draw(size))) + bytes((size + 31) // 32 * 4 * size)


def ico(sizes):
    images = [png(draw(s)) if s == 256 else bmp(s) for s in sizes]
    at, head = 6 + 16 * len(sizes), struct.pack("<HHH", 0, 1, len(sizes))
    for s, i in zip(sizes, images):
        head += struct.pack("<BBBBHHII", s % 256, s % 256, 0, 0, 1, 32, len(i), at)
        at += len(i)
    return head + b"".join(images)


def icns(kinds):
    body = b"".join(k + struct.pack(">I", len(p) + 8) + p for k, p in ((k, png(tile(s))) for k, s in kinds))
    return b"icns" + struct.pack(">I", len(body) + 8) + body


(HERE / "kairos.png").write_bytes(png(draw(256)))
(HERE / "kairos.ico").write_bytes(ico([16, 20, 24, 32, 40, 48, 64, 256]))
(HERE / "Kairos.icns").write_bytes(icns([(b"ic11", 32), (b"ic12", 64), (b"ic07", 128), (b"ic08", 256), (b"ic09", 512), (b"ic10", 1024)]))
