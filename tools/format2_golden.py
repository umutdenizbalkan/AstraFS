#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan
"""Unpack the golden images of format 2 and check them without the Rust code.

    python3 tools/format2_golden.py              check all images
    python3 tools/format2_golden.py NAME OUT     write one image to a new file

The check covers the SHA-256 of each whole image, the CRC32C and the geometry of both
header copies, and the CRC32C of all blocks that the stored report calls valid tails.
"""
import hashlib
import pathlib
import re
import struct
import sys

FOLDER = pathlib.Path(__file__).parent.parent / "platform/simulator/tests/golden"
BLOCK = 4096


def crc32c(data):
    crc = 0xFFFFFFFF
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = crc >> 1 ^ (0x82F63B78 if crc & 1 else 0)
    return crc ^ 0xFFFFFFFF


def unpack(packed):
    assert packed[:8] == b"AFS2GOLD"
    (blocks,) = struct.unpack_from("<Q", packed, 8)
    image, at, last = bytearray(blocks * BLOCK), 16, 0
    while at < len(packed):
        start, length = struct.unpack_from("<QH", packed, at)
        at += 10
        part = packed[at : at + length]
        assert length and len(part) == length and start >= last
        assert part[0] and part[-1]
        image[start : start + length] = part
        at, last = at + length, start + length
        assert last <= len(image)
    return bytes(image)


def sealed(block):
    return struct.unpack_from("<I", block, 4092)[0] == crc32c(block[:4092])


def check(name):
    image = unpack((FOLDER / f"{name}.gold").read_bytes())
    digest = (FOLDER / f"{name}.sha256").read_text().strip()
    assert hashlib.sha256(image).hexdigest() == digest, name
    block = lambda n: image[n * BLOCK : (n + 1) * BLOCK]
    report = (FOLDER / f"{name}.txt").read_text()
    for copy in 0, 1:
        header = block(copy)
        assert sealed(header) and header[:8] == b"ASTRAFS\0"
        version, size, blocks = struct.unpack_from("<IIQ", header, 8)
        assert (version, size, blocks) == (2, BLOCK, len(image) // BLOCK)
        assert struct.unpack_from("<Q", header, 72) == (copy,)
        assert header[24:40].hex() in report
    tails = re.findall(r"^tail=(\d+) state=valid", report, re.M)
    assert len(tails) >= 2
    for tail in map(int, tails):
        assert sealed(block(tail)), f"{name}: tail {tail}"
        assert struct.unpack_from("<Q", block(tail), 8) == (tail,)
    return len(image)


def main(args):
    names = sorted(p.stem for p in FOLDER.glob("*.gold"))
    if len(args) == 2 and args[0] in names:
        with open(args[1], "xb") as out:
            out.write(unpack((FOLDER / f"{args[0]}.gold").read_bytes()))
    elif not args:
        assert len(names) == 10
        for name in names:
            print(f"{name}: {check(name)} bytes")
    else:
        sys.exit(__doc__)


main(sys.argv[1:])
