# SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
# Copyright 2026 Umut Deniz Balkan

"""Independent check of the format 2 coverage vectors and META2a goldens.

This program shares no code with the Rust codecs. It has its own bitwise
CRC32C, XXH64 written from the upstream specification 0.2.0, SipHash-2-4
and byte encoders written from doc/format1.md, and it takes SHA-256 from
Python's hashlib. It rebuilds every fixture in doc/format1-crc.md, checks
every published checksum, digest, stored byte sequence, regression control
and fixture hash, and checks that each published value appears in that
page. It also builds the golden blocks of structures without published
fixtures and checks their pinned hashes, which the Rust tests pin too.

Usage: python3 -I tools/format2_vectors.py [--compare DIR]

With --compare, every block the Rust tests in core/tests/format2 wrote to
DIR, run with ASTRAFS_FORMAT2_DUMP=DIR, must equal this program's bytes
exactly, and every fixture and golden must have been written.
"""

import hashlib
import struct
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MASK64 = (1 << 64) - 1


# CRC32C, bitwise and reflected, polynomial 0x82f63b78.
def crc32c(data, init=0xFFFFFFFF, xorout=0xFFFFFFFF):
    c = init
    for b in data:
        c ^= b
        for _ in range(8):
            c = (c >> 1) ^ 0x82F63B78 if c & 1 else c >> 1
    return c ^ xorout


# XXH64 from the upstream specification, version 0.2.0.
P1, P2, P3, P4, P5 = (
    0x9E3779B185EBCA87,
    0xC2B2AE3D27D4EB4F,
    0x165667B19E3779F9,
    0x85EBCA77C2B2AE63,
    0x27D4EB2F165667C5,
)


def rotl(x, r):
    return ((x << r) | (x >> (64 - r))) & MASK64


def xxh_round(acc, lane):
    acc = (acc + lane * P2) & MASK64
    return (rotl(acc, 31) * P1) & MASK64


def xxh_merge(acc, val):
    acc ^= xxh_round(0, val)
    return (acc * P1 + P4) & MASK64


def xxh64(data, seed=0):
    n = len(data)
    i = 0
    if n >= 32:
        v = [(seed + P1 + P2) & MASK64, (seed + P2) & MASK64, seed, (seed - P1) & MASK64]
        while i + 32 <= n:
            for k in range(4):
                v[k] = xxh_round(v[k], struct.unpack_from("<Q", data, i + 8 * k)[0])
            i += 32
        h = (rotl(v[0], 1) + rotl(v[1], 7) + rotl(v[2], 12) + rotl(v[3], 18)) & MASK64
        for k in range(4):
            h = xxh_merge(h, v[k])
    else:
        h = (seed + P5) & MASK64
    h = (h + n) & MASK64
    while i + 8 <= n:
        h ^= xxh_round(0, struct.unpack_from("<Q", data, i)[0])
        h = (rotl(h, 27) * P1 + P4) & MASK64
        i += 8
    if i + 4 <= n:
        h ^= (struct.unpack_from("<I", data, i)[0] * P1) & MASK64
        h = (rotl(h, 23) * P2 + P3) & MASK64
        i += 4
    while i < n:
        h ^= (data[i] * P5) & MASK64
        h = (rotl(h, 11) * P1) & MASK64
        i += 1
    h ^= h >> 33
    h = (h * P2) & MASK64
    h ^= h >> 29
    h = (h * P3) & MASK64
    return h ^ (h >> 32)


# SipHash-2-4 from the reference definition.
def siphash24(key, msg):
    k0, k1 = struct.unpack("<QQ", key)
    v = [k0 ^ 0x736F6D6570736575, k1 ^ 0x646F72616E646F6D, k0 ^ 0x6C7967656E657261, k1 ^ 0x7465646279746573]

    def sipround():
        v[0] = (v[0] + v[1]) & MASK64
        v[1] = rotl(v[1], 13) ^ v[0]
        v[0] = rotl(v[0], 32)
        v[2] = (v[2] + v[3]) & MASK64
        v[3] = rotl(v[3], 16) ^ v[2]
        v[0] = (v[0] + v[3]) & MASK64
        v[3] = rotl(v[3], 21) ^ v[0]
        v[2] = (v[2] + v[1]) & MASK64
        v[1] = rotl(v[1], 17) ^ v[2]
        v[2] = rotl(v[2], 32)

    end = len(msg) - len(msg) % 8
    words = [struct.unpack_from("<Q", msg, i)[0] for i in range(0, end, 8)]
    last = bytearray(msg[end:]) + bytes(8 - len(msg) % 8)
    last[7] = len(msg) & 0xFF
    words.append(struct.unpack("<Q", bytes(last))[0])
    for m in words:
        v[3] ^= m
        sipround()
        sipround()
        v[0] ^= m
    v[2] ^= 0xFF
    for _ in range(4):
        sipround()
    return v[0] ^ v[1] ^ v[2] ^ v[3]


def sha(b):
    return hashlib.sha256(b).hexdigest()


def le16(v):
    return struct.pack("<H", v)


def le32(v):
    return struct.pack("<I", v)


def le64(v):
    return struct.pack("<Q", v)


def u32(b, at):
    return struct.unpack_from("<I", b, at)[0]


# Fixture context: s = 2, J = 1024, one group of 32,224 blocks.
VOLUME = bytes(range(16))
HASH_KEY = bytes(range(0xA0, 0xB0))
GROUP = 1


def c3(block):
    m = bytearray(block[:4092])
    for i in range(15):
        m[316 + 256 * i:320 + 256 * i] = bytes(4)
    return crc32c(m)


def canonical(block):
    return c3(block) if block[:8] == b"AFS2INOD" and block[36] == 0 else crc32c(block[:4092])


def seal(block, value=None):
    block[4092:4096] = le32(canonical(block) if value is None else value)
    return bytes(block)


def envelope(magic, address, count, generation=5, level=0, owner=0, owner_gen=0, group=GROUP):
    b = bytearray(4096)
    b[0:8] = magic
    b[8:16] = le64(address)
    b[16:32] = VOLUME
    b[32:36] = le32(group)
    b[36] = level
    b[38:40] = le16(count)
    b[40:48] = le64(owner)
    b[48:56] = le64(generation)
    b[56:64] = le64(owner_gen)
    return b


def record(inode, generation, mode, links=1, **f):
    r = bytearray(256)
    r[0:8] = le64(inode)
    r[8:16] = le64(generation)
    r[16:18] = le16(mode)
    r[18] = f.get("data_format", 0)
    r[20:24] = le32(links)
    r[24:28] = le32(f.get("uid", 0))
    r[28:32] = le32(f.get("gid", 0))
    r[40:48] = le64(f.get("size", 0))
    r[48:56] = le64(f.get("blocks", 0))
    for i, (sec, ns) in enumerate(f.get("times", [(0, 0)] * 4)):
        r[56 + 8 * i:64 + 8 * i] = struct.pack("<q", sec)
        r[88 + 4 * i:92 + 4 * i] = le32(ns)
    r[104:112] = le64(f.get("change", 0))
    r[112:120] = le64(f.get("type_word", 0))
    fork = f.get("fork", b"")
    r[122:124] = le16(len(fork))
    r[136:136 + len(fork)] = fork
    r[252:256] = le32(crc32c(r[:252]))
    return bytes(r)


def inode_leaf(address, records, generation=5):
    b = envelope(b"AFS2INOD", address, len(records), generation)
    for i, rec in enumerate(records):
        b[64 + 256 * i:320 + 256 * i] = rec
    return seal(b)


def bitmap(bits, generation=5):
    b = envelope(b"AFS2BMAP", 1027, 0, generation)
    for i in bits:
        b[64 + i // 8] |= 1 << (i % 8)
    return seal(b)


def descriptor(address, generation, chain, entries, epoch=0, flags=0, data_count=0):
    b = envelope(b"AFS2JDSC", address, len(entries), generation)
    b[64:68] = le32(chain)
    b[68:70] = le16(flags)
    b[70:72] = le16(data_count)
    b[72:80] = le64(epoch)
    for i, (home, value, kind) in enumerate(entries):
        b[80 + 16 * i:88 + 16 * i] = le64(home)
        b[88 + 16 * i:92 + 16 * i] = le32(value)
        b[92 + 16 * i] = kind
    return seal(b)


def tail(slot_address, k, c, nxt, chain, epoch=0, floor=0, flags=0):
    b = envelope(b"AFS2JTAL", slot_address, 0, c)
    b[64:72] = le64(k)
    b[72:80] = le64(nxt)
    b[80:84] = le32(chain)
    b[84:88] = le32(flags)
    b[88:96] = le64(epoch)
    b[96:104] = le64(floor)
    return seal(b)


def binding(inode=2, igen=2, logical=0, physical=1029, alloc=5, group=GROUP, volume=VOLUME):
    return volume + le32(group) + b"AFSD" + le64(inode) + le64(igen) + le64(logical) + le64(physical) + le64(alloc)


def item_payload(physical, blocks, state, alloc, data_gen, digests=()):
    return le64(physical) + le32(blocks) + bytes([state, 0, 0, 0]) + le64(alloc) + le64(data_gen) + b"".join(
        le64(d) for d in digests
    )


FAILURES = []
PUBLISHED = (ROOT / "doc" / "format1-crc.md").read_text(encoding="utf-8")


def check(name, actual, expected, published=True):
    if actual != expected:
        FAILURES.append(f"{name}: expected {expected!r}, got {actual!r}")
    if published:
        text = expected if isinstance(expected, str) else f"0x{expected:08x}" if expected < 1 << 32 else f"0x{expected:016x}"
        if text not in PUBLISHED:
            FAILURES.append(f"{name}: {text} does not appear in doc/format1-crc.md")


def main():
    check("crc32c check", crc32c(b"123456789"), 0xE3069283, published=False)
    check("crc32c empty", crc32c(b""), 0, published=False)
    check("xxh64 empty", xxh64(b""), 0xEF46DB3751D8E999, published=True)
    check("xxh64 abc", xxh64(b"abc"), 0x44BC2CF5AD770999, published=True)
    check("siphash empty", siphash24(bytes(range(16)), b""), 0x726FDB47DD0E0E31, published=False)
    check("siphash 15", siphash24(bytes(range(16)), bytes(range(15))), 0xA129CA6149BE45E5, published=False)

    blocks = {}
    bm_a = bitmap(list(range(1028)) + [1500])
    bm_b = bitmap(list(range(1028)) + [2000])
    blocks["bitmap_a"], blocks["bitmap_b"] = bm_a, bm_b
    check("bitmap A C2", u32(bm_a, 4092), 0x2BC2AA2E)
    check("bitmap B C2", u32(bm_b, 4092), 0x84EBC478)
    desc_a = descriptor(5, 5, 0x11223344, [(1027, 0x2BC2AA2E, 1)])
    desc_b = descriptor(5, 5, 0x11223344, [(1027, 0x84EBC478, 1)])
    blocks["descriptor_a"], blocks["descriptor_b"] = desc_a, desc_b
    check("descriptor A C2", u32(desc_a, 4092), 0x5C4ED587)
    check("descriptor B C2", u32(desc_b, 4092), 0x78B72612)
    rec_a = record(2, 2, 0o100600)
    rec_b = record(2, 2, 0o100640)
    check("record A C4", u32(rec_a, 252), 0x5073F0C7)
    check("record B C4", u32(rec_b, 252), 0xC1CB4947)
    leaf_a = inode_leaf(1030, [rec_a])
    leaf_b = inode_leaf(1030, [rec_b])
    blocks["leaf_a"], blocks["leaf_b"] = leaf_a, leaf_b
    check("leaf A C3", u32(leaf_a, 4092), 0xCD54CFCD)
    check("leaf B C3", u32(leaf_b, 4092), 0x14D5F139)
    leaf_a6 = inode_leaf(1030, [rec_a], generation=6)
    check("leaf A at generation 6", u32(leaf_a6, 4092), 0xA0358960)
    succ = descriptor(7, 6, 0x5C4ED587, [(1030, 0xA0358960, 1)])
    blocks["successor"] = succ
    check("successor C2", u32(succ, 4092), 0xA0EEE6EB)
    tl = tail(3, 2, 5, 7, 0x5C4ED587)
    blocks["tail"] = tl
    check("tail C2", u32(tl, 4092), 0xDD4A2A23)
    faf = descriptor(5, 2, 0, [(1027, 0x2BC2AA2E, 1)])
    blocks["first_after_format"] = faf
    check("first after format C2", u32(faf, 4092), 0x150FD630)
    bm_a2 = bitmap(list(range(1028)) + [1500], generation=2)
    blocks["bitmap_a_gen2"] = bm_a2
    check("bitmap A generation 2", u32(bm_a2, 4092), 0xD5DF1AEF)
    pair = descriptor(5, 2, 0, [(1027, 0xD5DF1AEF, 1)])
    blocks["first_after_format_valid"] = pair
    check("first after format, valid pair", u32(pair, 4092), 0x3654D645)
    full = inode_leaf(1030, [record(2 + i, 2, 0o100600) for i in range(15)])
    blocks["full_leaf"] = full
    check("full leaf C3", u32(full, 4092), 0x3C05F519)
    node = envelope(b"AFS2INOD", 1031, 16, level=1)
    for i in range(16):
        node[64 + 16 * i:72 + 16 * i] = le64(2 + 15 * i)
        node[72 + 16 * i:80 + 16 * i] = le64(2000 + i)
    node = seal(node)
    blocks["internal_node"] = node
    check("internal node C2", u32(node, 4092), 0x283F3909)
    data = bytes((7 * j + 3) % 256 for j in range(4096))
    blocks["data"] = data
    check("data image C7", crc32c(data), 0xED96B643)

    for name, block, digest in [
        ("Bitmap A", bm_a, "302558798e6481d99d997fa4cd951f875adaa5cadec5cc6f797ea7bab4517b8c"),
        ("Bitmap B", bm_b, "0dd7d85bbdbc25f102c7710e273a98f0f18c893fe6455e39695774ae53f80a35"),
        ("Descriptor A", desc_a, "483a1187dc2c57e6eda0fdb793ce7bacc5a91f11d59233b38671b8b48c1e1329"),
        ("Descriptor B", desc_b, "e2572d5384afb987e803b54b3efce898c012a6228e6440d3a255bbab7fa8ed1e"),
        ("Leaf A", leaf_a, "8f89d973037e27a4c60b463a9d2928c9f7b3a3e37e6773a4e7fa3ecfce5df0cc"),
        ("Leaf B", leaf_b, "0f2a2ab613c66aca4db9ec8b379874742871789ce52b1f91b02abefd7dfa698e"),
        ("Successor", succ, "bf5d2a2478ee16d67ce300eae4c390b65bc49433c7387f8d1343a43942f769f8"),
        ("Tail", tl, "803d761956e0d5ab0231c494638dde2c3ebf9fb50ce73f966671499949627052"),
        ("First after format", faf, "46c44fd44c7f647d140693958eab8cf780cf5f04c44d5c68eaad26575b931df3"),
        ("Bitmap A at generation 2", bm_a2, "4cf19c4917579efb270cb0612777157db92a0507915176de6ac06b49b54f90fd"),
        ("First after format, valid pair", pair, "d8f6e543c1bf94721c178a2a04826371809471483a4298516d773a91a88327c9"),
        ("Full leaf", full, "e0be1cc3ececeda850d28967f1e7d4d9d45df66f8c2f4bb0733258fa81774878"),
        ("Internal node", node, "3afebea8d6bacac9430de9a0118cfa247d2e5e31fb357ad69dabba30c8299159"),
        ("Data", data, "7486da8f1e13943fae21a0b043f1e99640d7d8ebafb25266478b5cddae1272b5"),
    ]:
        check(f"{name} SHA-256", sha(block), digest)

    # Reference values as first written, and whole-block residues.
    check("whole-block residue", crc32c(bm_a), 0x48674BC7)
    for name, block in [("bitmap B", bm_b), ("bitmap A gen 2", bm_a2), ("descriptor A", desc_a), ("descriptor B", desc_b),
                        ("successor", succ), ("tail", tl), ("first after format", faf), ("valid pair", pair), ("internal node", node)]:
        check(f"{name} whole-block residue", crc32c(block), 0x48674BC7)
    leaf_a_c2 = bytearray(leaf_a)
    leaf_a_c2[4092:] = le32(crc32c(leaf_a[:4092]))
    leaf_a_c2 = bytes(leaf_a_c2)
    check("leaf A as first written", crc32c(leaf_a[:4092]), 0x8AE87EBB)
    check("leaf B as first written", crc32c(leaf_b[:4092]), 0x8AE87EBB)
    check("full leaf as first written", crc32c(full[:4092]), 0x948E1B2F)
    check("leaf A sealed with C2, whole block", crc32c(leaf_a_c2), 0x48674BC7)
    check("leaf A whole-block C3", crc32c(leaf_a), 0x5BE7F30E)
    check("leaf B whole-block C3", crc32c(leaf_b), 0xDC84E736)

    # Negative cases N1 to N11.
    check("N1 recomputed", canonical(bm_b), 0x84EBC478)
    n3 = bytearray(leaf_a)
    n3[316] ^= 1
    check("N2 C3 of leaf B", c3(leaf_b), 0x14D5F139)
    check("N3 leaf C3 unchanged", c3(n3), 0xCD54CFCD)
    check("N3 stored C4", u32(n3, 316), 0x5073F0C6)
    check("N3 computed C4", crc32c(n3[64:316]), 0x5073F0C7)
    check("N3 as first written", crc32c(n3[:4092]), 0x11C35078)
    n4 = bytearray(bm_a)
    n4[4092] ^= 1
    check("N4 stored", u32(n4, 4092), 0x2BC2AA2F)
    check("N4 recomputed", canonical(n4), 0x2BC2AA2E)
    check("N4 as first written", crc32c(n4), 0x9522E17F)
    n4b = bytearray(bm_a)
    n4b[376] ^= 0x10
    check("N4b recomputed", canonical(n4b), 0xBE428ED1)
    check("N4b as first written", crc32c(n4b), 0x4364EE79)
    n5 = bytearray(full)
    n5[64 + 256 * 14:320 + 256 * 14] = record(16, 2, 0o100640)
    check("N5 C3", c3(n5), 0x22A75A49)
    check("N5 as first written", crc32c(n5[:4092]), 0x948E1B2F)
    n6 = bytearray(leaf_a)
    n6[572] = 1
    check("N6 C3 unchanged", c3(n6), 0xCD54CFCD)
    check("N6 as first written", crc32c(n6[:4092]), 0x6E7A74CC)
    n6b = bytearray(leaf_a)
    n6b[3904] = 1
    check("N6b C3", c3(n6b), 0xFC9D89C5)
    check("N6b as first written", crc32c(n6b[:4092]), 0xBB2138B3)
    n7 = bytearray(node)
    n7[316] ^= 1
    check("N7 C2", crc32c(n7[:4092]), 0xB31417CA)
    n8 = bytearray(data)
    n8[4095] ^= 0xFF
    check("N8 C7", crc32c(n8), 0x40EBE512)
    check("N8 [0, 4092) rule, original", crc32c(data[:4092]), 0x20DB77BC)
    check("N8 [0, 4092) rule, changed", crc32c(n8[:4092]), 0x20DB77BC)
    n9 = descriptor(7, 6, 0x78B72612, [(1030, 0xA0358960, 1)])
    blocks["n9_successor"] = n9
    check("N9 resealed C2", u32(n9, 4092), 0xA7B875AE)

    # Codeword-shaped file data, CRC32C regression controls.
    b5 = binding()
    check("control bitmap A", crc32c(b5 + bm_a), 0x0270407B)
    check("control bitmap B", crc32c(b5 + bm_b), 0x0270407B)
    check("control leaf A with C2", crc32c(b5 + leaf_a_c2), 0x0270407B)
    check("control data pattern", crc32c(b5 + data), 0xA781BDFF)
    check("control bitmap A, generation 3", crc32c(binding(alloc=3) + bm_a), 0xC7F66ACC)

    def embed(msg, init=0xFFFFFFFF, xorout=0xFFFFFFFF):
        b = bytearray(data)
        b[1000:1496] = msg
        b[1496:1500] = le32(crc32c(msg, init, xorout))
        return bytes(b)

    m1, m2 = bytes(range(200)) * 2 + bytes(96), bytes(496)
    e1, e2 = embed(m1), embed(m2)
    check("embedded message 1, CRC32C", crc32c(b5 + e1), 0x375EEBF1)
    check("embedded message 2, CRC32C", crc32c(b5 + e2), 0x375EEBF1)
    check("embedded, seeded inner 1", crc32c(b5 + embed(m1, 0x12345678, 0)), 0x65191D4F)
    check("embedded, seeded inner 2", crc32c(b5 + embed(m2, 0x12345678, 0)), 0x65191D4F)
    t = bytearray(e1)
    t[1499] ^= 1
    check("embedded, inner CRC damaged", crc32c(b5 + bytes(t)), 0x27AFB0EA)
    suffix = bytes(range(37))
    check("prefix and suffix A", crc32c(b"pre" + bm_a + suffix), 0x0B4A5B2E)
    check("prefix and suffix B", crc32c(b"pre" + bm_b + suffix), 0x0B4A5B2E)

    # XXH64 digests (C8).
    for name, block, digest, stored in [
        ("bitmap A", bm_a, 0x60A3F7196C4034CA, "ca 34 40 6c 19 f7 a3 60"),
        ("bitmap B", bm_b, 0xD6FE78FF21032308, "08 23 03 21 ff 78 fe d6"),
        ("leaf A with C2", leaf_a_c2, 0x16441074136071EA, "ea 71 60 13 74 10 44 16"),
        ("embedded message 1", e1, 0xBAB310B9C0DC0599, "99 05 dc c0 b9 10 b3 ba"),
        ("embedded message 2", e2, 0x76443710FC10ED86, "86 ed 10 fc 10 37 44 76"),
        ("data pattern", data, 0x08D3FC8D7E6CC0EC, "ec c0 6c 7e 8d fc d3 08"),
    ]:
        check(f"XXH64 {name}", xxh64(b5 + block), digest)
        check(f"XXH64 {name} bytes", le64(digest).hex(" "), stored)
    d = bytearray(data)
    d[4095] ^= 0xFF
    check("XXH64 final byte", xxh64(b5 + bytes(d)), 0xF9055FF2E1016AEB)
    d = bytearray(data)
    d[0] ^= 1
    check("XXH64 first byte", xxh64(b5 + bytes(d)), 0xCB6C409A2931DA66)
    vol1 = bytearray(VOLUME)
    vol1[0] = 1
    for name, bind, digest in [
        ("allocation generation 3", binding(alloc=3), 0x61F647C05B8460AE),
        ("inode 3", binding(inode=3), 0xAF2576041621FDFF),
        ("inode generation 3", binding(igen=3), 0xAABADB48BC7E0446),
        ("logical block 1", binding(logical=1), 0x7A9984126F9C5239),
        ("physical block 1030", binding(physical=1030), 0xFD2392978CB4DF2B),
        ("group 2", binding(group=2), 0xD24990F6D7BDA13D),
        ("volume ID byte 0", binding(volume=bytes(vol1)), 0xA8FA8587BA8CAF9E),
    ]:
        check(f"XXH64 binding {name}", xxh64(bind + bm_a), digest)
    item = item_payload(1029, 1, 1, 5, 5, [0x08D3FC8D7E6CC0EC])
    check("expected item bytes", item.hex(" "), "05 04 00 00 00 00 00 00 01 00 00 00 01 00 00 00 05 00 00 00 00 00 00 00 05 00 00 00 00 00 00 00 ec c0 6c 7e 8d fc d3 08", published=False)
    check("expected item SHA-256", sha(item), "33b2147ff2d8f1d461b3f850489317181ddf8eba71bfd1e0370ede4ae39b371e")

    # Epoch and install floor vectors.
    succ_e1 = descriptor(7, 6, 0x5C4ED587, [(1030, 0xA0358960, 1)], epoch=1)
    tails = {
        "floor": tail(4, 3, 5, 7, 0x5C4ED587, floor=6),
        "checkpoint": tail(3, 4, 6, 9, 0xA0EEE6EB),
        "recovery": tail(3, 4, 6, 9, 0xA0EEE6EB, epoch=1),
        "discard": tail(4, 3, 5, 7, 0x5C4ED587, epoch=1),
        "floor_epoch_1": tail(4, 3, 5, 7, 0x5C4ED587, epoch=1, floor=6),
        "checkpoint_below_floor": tail(3, 4, 5, 7, 0x5C4ED587),
        "floor_equal_c": tail(4, 3, 5, 7, 0x5C4ED587, floor=5),
        "floor_past_bound": tail(4, 3, 5, 7, 0x5C4ED587, floor=516),
        # The copies at s + J and s + J - 1.
        "floor_mirror": tail(1026, 3, 5, 7, 0x5C4ED587, floor=6),
        "checkpoint_mirror": tail(1025, 4, 6, 9, 0xA0EEE6EB),
    }
    blocks["successor_epoch_1"] = succ_e1
    for name, block in tails.items():
        blocks[f"tail_{name}"] = block
    for name, block, c2, digest in [
        ("floor", tails["floor"], 0x3DF72684, "6b4238f6cb6b4cf4047badb6bce662664956deb8dec4a12268c81dff73c4f025"),
        ("checkpoint", tails["checkpoint"], 0xA25699C7, "e9f23ca30f0231f08872578f87831c66ddb0e840fd6eaa3aed704a21cddefd7a"),
        ("recovery", tails["recovery"], 0xEAF6CC4D, "d89b5072a7db28792e8997605c1ee47eafabb5adaca41764d4c7c71e989609d0"),
        ("discard", tails["discard"], 0x48B4671A, "2d8c17191a42c7b4f043276d54bfbc0420505ad859b02d421b2e1c1ef7a106e8"),
        ("successor at epoch 1", succ_e1, 0xC70983E7, "0bacd62c42972a2c1d89169f3b15aa5d926155a0526983819861b16d9074a0b4"),
        ("floor at epoch 1", tails["floor_epoch_1"], 0x7557730E, "2094566a447bd0aac9e79be34f72b0fe40b7765d9388754adfbf044a2ec26815"),
        ("checkpoint below floor", tails["checkpoint_below_floor"], 0xD0D4D664, "0a0d916c684885b6ce2ebdc6de7bd51bc100192e5935845411aef5b707460a06"),
        ("floor equal to c", tails["floor_equal_c"], 0x2306AC8E, "5e3654437ab69be4fc4c585df2362abe649af0220cc612007d8230a00fa89dbb"),
        ("floor past the bound", tails["floor_past_bound"], 0xC12C925C, "af63bc873f66c78c02c9fe09ee38781ec20da1c0e18c44687fa7ba13e72652d3"),
        ("floor mirror", tails["floor_mirror"], 0x18F0E2A9, "9b659bdd848c7a2763eaf5ce14ffca8a28060008cc3a8def7150505ac01d0a3e"),
        ("checkpoint mirror", tails["checkpoint_mirror"], 0xB3AE2284, "465f83a9d829ef9371f0a61fa89ed7811c11c3ea3468fd96707806bf8b71b942"),
    ]:
        check(f"{name} C2", u32(block, 4092), c2)
        check(f"{name} SHA-256", sha(block), digest)
        check(f"{name} whole-block residue", crc32c(block), 0x48674BC7)
    for name, block, row_bytes in [
        ("floor", tails["floor"], "03 00 00 00 00 00 00 00 07 00 00 00 00 00 00 00 87 d5 4e 5c 00 00 00 00 00 00 00 00 00 00 00 00 06 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00"),
        ("recovery", tails["recovery"], "04 00 00 00 00 00 00 00 09 00 00 00 00 00 00 00 eb e6 ee a0 00 00 00 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00"),
        ("discard", tails["discard"], "03 00 00 00 00 00 00 00 07 00 00 00 00 00 00 00 87 d5 4e 5c 00 00 00 00 01 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00"),
    ]:
        check(f"{name} bytes [64, 112)", block[64:112].hex(" "), row_bytes, published=False)
    check("successor e1 bytes [64, 80)", succ_e1[64:80].hex(" "), "87 d5 4e 5c 00 00 00 00 01 00 00 00 00 00 00 00", published=False)

    blocks.update(goldens(data, bm_a))
    for name, digest in GOLDEN.items():
        if name not in blocks:
            FAILURES.append(f"golden {name}: not built")
        else:
            check(f"golden {name} SHA-256", sha(blocks[name]), digest, published=False)

    cases = boundary_cases(data)
    if set(cases) & set(blocks):
        FAILURES.append("a boundary case reuses the name of a published block or golden")

    if "--print" in sys.argv:
        for name in sorted(blocks):
            print(f"{name} {sha(blocks[name])}")
        for name in sorted(cases):
            print(f"{name} {sha(cases[name])}")
    if "--compare" in sys.argv:
        directory = Path(sys.argv[sys.argv.index("--compare") + 1])
        files = sorted(directory.glob("*.bin"))
        if not files:
            FAILURES.append(f"no dumped blocks in {directory}")
        for path in files:
            name = path.stem
            if name not in blocks and name not in cases:
                FAILURES.append(f"dumped block {name} has no independent encoding")
            elif path.read_bytes() != blocks.get(name, cases.get(name)):
                FAILURES.append(f"dumped block {name} differs from the independent encoding")
        missing = (set(blocks) | set(cases)) - {p.stem for p in files}
        if missing:
            FAILURES.append(f"blocks not dumped: {sorted(missing)}")
        print(f"compared {len(files)} dumped blocks")

    if FAILURES:
        print("\n".join(FAILURES))
        raise SystemExit(f"{len(FAILURES)} failures")
    print(f"format 2 vectors: all checks passed, {len(blocks)} blocks, {len(cases)} boundary cases")


# Boundary and negative cases from the PR #43 review. They are kept apart
# from the published blocks and goldens. Several are sealed blocks that the
# codecs must refuse.
def boundary_cases(data):
    top = (1 << 64) - 1
    cases = {
        # Both floors meet a - c <= 510 alone. The pair contradicts.
        "case_floor_max_a": tail(3, 2, top - 510, 7, 5, epoch=1, floor=top),
        "case_floor_max_b": tail(4, 3, top - 510, 7, 5, epoch=1, floor=top),
        # A valid floor whose bound c + 510 does not fit in 64 bits.
        "case_floor_near_max": tail(4, 3, top - 100, 7, 5, epoch=1, floor=top - 50),
        # A sealed floor record with the clean flag.
        "case_floor_clean": tail(4, 3, 5, 7, 0x5C4ED587, floor=6, flags=1),
        # A sealed descriptor one block past the ring, [5, 1024].
        "case_descriptor_1025": descriptor(1025, 5, 0x11223344, [(1027, 0x2BC2AA2E, 1)]),
        # Empty leaves whose zero bodies satisfy another type's body checks.
        "case_orphan_empty": seal(envelope(b"AFS2ORPH", 1032, 0)),
        "case_extent_empty": seal(envelope(b"AFS2EXTT", 1034, 0, owner=2, owner_gen=2)),
        # An inode leaf at a bitmap block.
        "case_inode_leaf_1027": inode_leaf(1027, [record(2, 2, 0o100600)]),
    }
    check("floor at MAX, slot A", u32(cases["case_floor_max_a"], 4092), 0xBACEDFF0, published=False)
    check("floor at MAX, slot B", u32(cases["case_floor_max_b"], 4092), 0x6790C743, published=False)
    check("descriptor at 1025", u32(cases["case_descriptor_1025"], 4092), 0x6336AE1D, published=False)

    # Tails at c = 1, as after format and the first recovery. With the clean
    # flag set they are sealed contradictions.
    for name, slot_address, k, epoch, clear, dirty in [
        ("b", 4, 1, 0, 0x7453698C, 0xAC62776B),
        ("a", 3, 2, 1, 0x19835D27, 0xC1B243C0),
    ]:
        for prefix, flags, c2 in [("case_initial", 0, clear), ("case_initial_clean", 1, dirty)]:
            block = tail(slot_address, k, 1, 5, 0, epoch=epoch, flags=flags)
            check(f"{prefix} {name}", u32(block, 4092), c2, published=False)
            cases[f"{prefix}_{name}"] = block

    # The history from format: transactions 2 and 3, each logging the anchor
    # and the bitmap at its own generation, and the recovery tail. A second
    # transaction 3 wrongly logs the images of transaction 2.
    images = {}
    for generation in (2, 3):
        a = envelope(b"AFS2ANCH", 2, 0, generation=generation)
        a[64:72] = le64(1029)
        a[96:104] = le64(2)
        a[104:112] = le64(1)
        a[112:120] = le64(1)
        images[generation] = seal(a), bitmap(list(range(1028)) + [1500], generation)
        cases[f"case_history_anchor{generation}"], cases[f"case_history_bitmap{generation}"] = images[generation]

    def entries(generation):
        anchor, bits = images[generation]
        return [(2, u32(anchor, 4092), 1), (1027, u32(bits, 4092), 1)]

    d2 = descriptor(5, 2, 0, entries(2), epoch=1)
    d3 = descriptor(8, 3, u32(d2, 4092), entries(3), epoch=1)
    cases["case_history_d2"] = d2
    cases["case_history_d3"] = d3
    cases["case_history_d3_stale_images"] = descriptor(8, 3, u32(d2, 4092), entries(2), epoch=1)
    cases["case_history_recovered"] = tail(3, 6, 3, 11, u32(d3, 4092), epoch=2)
    for name, c2 in [
        ("anchor2", 0x9D43340D),
        ("bitmap2", 0xD5DF1AEF),
        ("d2", 0xB33121E2),
        ("anchor3", 0xB99C0996),
        ("bitmap3", 0xF1002774),
        ("d3", 0x77B5DB49),
        ("d3_stale_images", 0xD7801C4D),
        ("recovered", 0xE70175A3),
    ]:
        check(f"history {name}", u32(cases[f"case_history_{name}"], 4092), c2, published=False)

    # One transaction with a bound image at 1029 and an unbound one at 1030.
    digest = xxh64(binding() + data)
    check("data pattern C8", digest, 0x08D3FC8D7E6CC0EC)
    c7 = crc32c(data)
    for prefix, stored in [("case_kind2_bad", digest ^ 1), ("case_kind2_good", digest)]:
        fork = le64(0) + item_payload(1029, 1, 1, 5, 7, [stored])
        leaf = inode_leaf(1035, [record(2, 2, 0o100600, data_format=1, size=4096, blocks=1, fork=fork)], generation=7)
        cases[f"{prefix}_leaf"] = leaf
        first = (1035, u32(leaf, 4092), 1)
        bound, unbound = (1029, c7, 2), (1030, c7, 2)
        for order, rest in [("bound_first", [bound, unbound]), ("unbound_first", [unbound, bound])]:
            cases[f"{prefix}_{order}"] = descriptor(5, 7, 0x11223344, [first] + rest, epoch=1)
    check("kind 2 leaf C3", u32(cases["case_kind2_bad_leaf"], 4092), 0xD418FB8F, published=False)
    check("kind 2, bound first", u32(cases["case_kind2_bad_bound_first"], 4092), 0x6BE2AD1E, published=False)
    check("kind 2, unbound first", u32(cases["case_kind2_bad_unbound_first"], 4092), 0x0EACF9BC, published=False)

    # Summary blocks: one group from block 2 with J = 1,024 and M full bitmap
    # blocks, so the summary starts at 2 + 1 + 1,024 + M.
    for m, counts in [
        (1, [1]),
        (1006, [1006]),
        (1007, [1007]),
        (1008, [1007, 1]),
        (2014, [1007, 1007]),
        (2015, [1007, 1007, 1]),
    ]:
        for j, count in enumerate(counts):
            b = envelope(b"AFS2SUMM", 1027 + m + j, count)
            for i in range(count):
                b[64 + 4 * i:68 + 4 * i] = le16(i + 1) + le16(1)
            cases[f"case_summary_{m}_{j}"] = seal(b)
    return cases


# Goldens for structures without published fixtures. Same context as the
# fixtures: B = 32,226, N = 1, J = 1,024, so group 1 is [2, 32226), the
# bitmap is block 1027, the summary block 1028 and the dynamic area starts
# at 1029. Features: INTEGRITY, DATA_XXH64 and DATA_CHECK.
INCOMPAT = 0x31


def header(copy, blocks, groups, journal, incompat, algorithm, compat=0, label=b"", generation=1):
    b = bytearray(4096)
    b[0:8] = b"ASTRAFS\0"
    b[8:12] = le32(2)
    b[12:16] = le32(4096)
    b[16:24] = le64(blocks)
    b[24:40] = VOLUME
    b[40:48] = le64(generation)
    b[48:56] = le64(compat)
    b[64:72] = le64(incompat)
    b[72:80] = le64(copy)
    b[80:84] = le32(groups)
    b[84:88] = le32(journal)
    b[88:104] = HASH_KEY
    b[104] = 1
    b[105] = algorithm
    b[106:108] = le16(256)
    b[128:128 + len(label)] = label
    span = blocks - 2
    q, r = divmod(span, groups)
    for i in range(groups):
        start = 2 + i * q + min(i, r)
        end = 2 + (i + 1) * q + min(i + 1, r)
        m = -(-(end - start) // 32224)
        s = -(-m // 1007)
        bitmap_start = start + 1 + journal
        row = 256 + 48 * i
        b[row:row + 4] = le32(i + 1)
        b[row + 8:row + 48] = le64(start) + le64(end) + le64(bitmap_start) + le64(bitmap_start + m) + le64(bitmap_start + m + s)
    b[4092:4096] = le32(crc32c(b[:4092]))
    return bytes(b)


def mixed_records(data_generation):
    """The six records of the mixed inode leaf. Record 2's first inline item
    was last written by `data_generation`."""
    times = [(1_700_000_000, 1), (-1, 999_999_999), (0, 0), (5, 500)]
    digest = xxh64(binding() + DATA)
    inline = le64(0) + item_payload(1029, 1, 1, 5, data_generation, [digest]) + le64(5) + item_payload(3000, 2, 2, 4, 0)
    long_link = le64(0) + item_payload(1040, 1, 1, 3, 4, [0x1122334455667788])
    return [
        record(1, 1, 0o040755, links=3, data_format=2, size=4096, blocks=1, type_word=1,
               fork=le64(1033) + bytes(8), times=times),
        record(2, 2, 0o100644, links=1, data_format=1, size=3 * 4096, blocks=3, fork=inline, uid=1000, gid=1000),
        record(3, 7, 0o120777, links=1, data_format=3, size=6, fork=b"target"),
        record(4, 1, 0o020600, links=1, type_word=1 | (3 << 32)),
        record(5, 1, 0o010644, links=1, change=9),
        record(6, 1, 0o120777, links=1, data_format=1, size=200, blocks=1, fork=long_link),
    ]


DATA = bytes((7 * j + 3) % 256 for j in range(4096))


def goldens(data, bm_a):
    assert data == DATA
    g = {}
    g["header_copy0"] = header(0, 32226, 1, 1024, INCOMPAT, 2, label=b"astrafs-golden")
    g["header_copy1"] = header(1, 32226, 1, 1024, INCOMPAT, 2, label=b"astrafs-golden")
    g["header_uneven"] = header(0, 3304, 3, 512, 0, 0, compat=1 << 63, generation=7)

    free = sum(1 for i in range(32224) if not (bm_a[64 + i // 8] >> (i % 8)) & 1)
    assert free == 31195
    a = envelope(b"AFS2ANCH", 2, 0)
    a[64:72] = le64(1035)
    a[80:88] = le64(1032)
    a[96:104] = le64(7)
    a[104:112] = le64(6)
    a[112:120] = le64(1)
    a[120:128] = le64(free)
    a[128:136] = le64(512)
    g["anchor"] = seal(a)

    o = envelope(b"AFS2ORPH", 1032, 3)
    for i, (inode, kind, cursor) in enumerate([(3, 1, 0), (5, 2, 7), (6, 3, 1)]):
        o[64 + 32 * i:72 + 32 * i] = le64(inode)
        o[72 + 32 * i] = kind
        o[80 + 32 * i:88 + 32 * i] = le64(cursor)
    g["orphan_leaf"] = seal(o)

    entries = []
    for name, inode, kind in [(b"a", 2, 8), (b"hello.txt", 3, 10), (b"zz", 4, 2), (b"sub", 5, 1)]:
        key = ((siphash24(HASH_KEY, name) >> 9) << 7) | 0
        entries.append((key, inode, kind, name))
    entries.sort()
    dl = envelope(b"AFS2DIRT", 1033, len(entries), owner=1, owner_gen=1)
    end = 4092
    for i, (key, inode, kind, name) in enumerate(entries):
        payload = le64(inode) + bytes([kind, len(name)]) + name
        start = end - len(payload)
        dl[64 + 12 * i:76 + 12 * i] = le64(key) + le16(start) + le16(len(payload))
        dl[start:end] = payload
        end = start
    g["dir_leaf"] = seal(dl)

    el = envelope(b"AFS2EXTT", 1034, 8, owner=2, owner_gen=2)
    end = 4092
    for i in range(8):
        n = 64 if i < 7 else 11
        digests = [((i + 1) << 32) | j for j in range(n)]
        payload = item_payload(2000 + 64 * i, n, 1, 5, 5, digests)
        start = end - len(payload)
        el[64 + 12 * i:76 + 12 * i] = le64(64 * i) + le16(start) + le16(len(payload))
        el[start:end] = payload
        end = start
    assert end - (64 + 12 * 8) == 4, "the densest leaf leaves 4 bytes"
    g["extent_leaf_dense"] = seal(el)

    s = envelope(b"AFS2SUMM", 1028, 1)
    s[64:66] = le16(free)
    s[66:68] = le16(32224 - 1501)
    g["summary"] = seal(s)

    g["inode_leaf_mixed"] = inode_leaf(1035, mixed_records(5))
    image = inode_leaf(1035, mixed_records(7), generation=7)
    g["inode_leaf_image"] = image
    g["descriptor_data_check"] = descriptor(
        5, 7, 0x11223344, [(1035, c3(image), 1), (1029, crc32c(data), 2)], epoch=1, flags=1, data_count=1
    )
    return g


GOLDEN = {
    "header_copy0": "cf23dd13efeeddb753c3aafa98b8c18da8e6a894d54c5f0eda0615b2ac8e6f35",
    "header_copy1": "607583220da60500dab67e10bcfd236f24c0f639e11742c9c56ec0f90696d6c0",
    "header_uneven": "d795533106e27050409c2274e4dc0c481612af98cfde76399ef5923a29c4d517",
    "anchor": "e50a7128c23f7f110a5fb9ac6344f2d5d107735e28ad1f5ab616aef52ec998b6",
    "orphan_leaf": "5ad53a09483e7dd7932e4e7572a529b5f19900e8b271cc199086f7c85147cca0",
    "dir_leaf": "4f1ffc9a37a9a1adee6e14ac821abd739bef73dbd7a3db81d1c3eaa1486a908a",
    "extent_leaf_dense": "c9913db23c39ff56d39f5e4905164c60d3f03424e4dae564d6a0ad3ab2269b1b",
    "summary": "3a8c59c565b8a65a419ac2ed2714849d3dee3fd1821c216bb8937a555108b100",
    "inode_leaf_mixed": "7c3c8c7cadd9b1396a07288c4df915f66706a4d2ce82b85d230176bb0ef9dbc7",
    "inode_leaf_image": "03d802e582872d95992057d6eff2122ed52c415df373c0be5c524fe5b99d1358",
    "descriptor_data_check": "31e9ec4a39135fa988b7fbc108f8f3a38e737380c9f294956673ad5506969ddf",
}


if __name__ == "__main__":
    main()
