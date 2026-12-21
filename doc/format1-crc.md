# AFS-FORMAT1 · Checksum coverage vectors

**Proposed correction, 2026-12-21, awaiting owner review.** This page
supports the [checksum coverage](format1.md#checksum-coverage) section of
the format 2 design. It is not an owner decision. The layout is not frozen.
No encoder, decoder, replay or FSCK implements these rules yet. The checks
below are arithmetic only, and no calculation can establish crash safety.

## Problem

CRC32C as the core defines it ([checksum.rs](../core/src/checksum.rs))
maps any message followed by `LE32` of its own CRC32C to `0x48674bc7`. The
specification as first written relied on whole-block values in three
places:

- A journal entry for a metadata image stored the CRC32C of the whole
  4,096-byte image. Every sealed block gives `0x48674bc7`, so a descriptor
  accepted any valid metadata block in place of its own.
- A chain stored "the CRC32C of the previous descriptor" without naming the
  bytes. Read as the whole descriptor, it is the same constant for every
  descriptor.
- Each inode record ends with its own CRC32C. A changed record with a
  recomputed CRC leaves the CRC32C of the leaf's `[0, 4092)` unchanged,
  because the two leaves differ only inside a codeword at the same offset.
  Excluding only the leaf's last four bytes does not help.

The [corrected rules](format1.md#checksum-coverage) define rows C1 to C8.
Kind-1 entries and chains store canonical checksums over `[0, 4092)`, and
inode leaves mask their record CRC fields in the checksum input.

## Fixtures

Each fixture is an isolated 4,096-byte checksum input, not part of a
mountable volume. Every byte not listed is zero. Integers are little-endian.
Envelope blocks use:

- volume ID `[16, 32)`: bytes `00 01 02 … 0f`;
- group ID `[32, 36)`: 1;
- level `[36]`: 0 unless listed; flags, owner and owner generation: 0;
- generation `[48, 56)`: 5 unless listed;
- checksum `[4092, 4096)`: the canonical value from the coverage table.

| Fixture | Magic, address, count | Contents |
| --- | --- | --- |
| Bitmap A | `AFS2BMAP`, 1027, 0 | Bits 0 to 1027 and bit 1500 set. Bit `i` is bit `i mod 8` of byte `64 + floor(i / 8)`: bytes `[64, 192)` are `ff`, byte 192 is `0f` and byte 251 is `10` |
| Bitmap B | `AFS2BMAP`, 1027, 0 | As A, with bit 2000 instead of 1500: byte 314 is `01` and byte 251 is zero |
| Descriptor A | `AFS2JDSC`, 5, 1 | Chain `[64, 68)` = `0x11223344`, a placeholder. Entry 0: home 1027 at `[80, 88)`, bitmap A's C6 value at `[88, 92)`, kind 1 at byte 92 |
| Descriptor B | `AFS2JDSC`, 5, 1 | As A, with bitmap B's C6 value |
| Record A | none | Record-relative: inode 2 at `[0, 8)`, inode generation 2 at `[8, 16)`, mode `0o100600` at `[16, 18)`, link count 1 at `[20, 24)`, C4 at `[252, 256)` |
| Record B | none | As A, with mode `0o100640` |
| Leaf A | `AFS2INOD`, 1030, 1 | Record A in slot 0, `[64, 320)` |
| Leaf B | `AFS2INOD`, 1030, 1 | Record B in slot 0 |
| Successor | `AFS2JDSC`, 7, 1, generation 6 | Chain = descriptor A's C2. Entry 0: home 1030, C6 of leaf A at generation 6, kind 1 |
| Tail | `AFS2JTAL`, 3, 0 | Checkpoint sequence 5 (the generation), `k` = 2 at `[64, 72)`, next position 7 at `[72, 80)`, chain = descriptor A's C2 at `[80, 84)` |
| First after format | `AFS2JDSC`, 5, 1, generation 2 | Chain 0. Entry 0: home 1027, bitmap A's C6, kind 1 |
| Full leaf | `AFS2INOD`, 1030, 15 | Slots 0 to 14 hold records like record A for inodes 2 to 16 |
| Internal node | `AFS2INOD`, 1031, 16, level 1 | Entry `i`: key `2 + 15i` at `[64 + 16i, 72 + 16i)`, child `2000 + i` at `[72 + 16i, 80 + 16i)` |
| Data | no envelope | Byte `j` is `(7j + 3) mod 256` |
| Binding | 64 bytes | Volume ID as above, group 1, `"AFSD"`, inode 2, inode generation 2, logical block 0, physical block 1029, allocation generation 5 |

The tail and successor follow descriptor A as a ring would: descriptor A
sits at block 5 with one image at 6, so its successor is at block 7. They
use `s = 2` and `J = 1024`, so the ring spans blocks 5 to 1026.

SHA-256 of each sealed fixture as encoded:

| Fixture | SHA-256 |
| --- | --- |
| Bitmap A | `302558798e6481d99d997fa4cd951f875adaa5cadec5cc6f797ea7bab4517b8c` |
| Bitmap B | `0dd7d85bbdbc25f102c7710e273a98f0f18c893fe6455e39695774ae53f80a35` |
| Descriptor A | `483a1187dc2c57e6eda0fdb793ce7bacc5a91f11d59233b38671b8b48c1e1329` |
| Descriptor B | `e2572d5384afb987e803b54b3efce898c012a6228e6440d3a255bbab7fa8ed1e` |
| Leaf A | `8f89d973037e27a4c60b463a9d2928c9f7b3a3e37e6773a4e7fa3ecfce5df0cc` |
| Leaf B | `0f2a2ab613c66aca4db9ec8b379874742871789ce52b1f91b02abefd7dfa698e` |
| Successor | `bf5d2a2478ee16d67ce300eae4c390b65bc49433c7387f8d1343a43942f769f8` |
| Tail | `803d761956e0d5ab0231c494638dde2c3ebf9fb50ce73f966671499949627052` |
| First after format | `46c44fd44c7f647d140693958eab8cf780cf5f04c44d5c68eaad26575b931df3` |
| Full leaf | `e0be1cc3ececeda850d28967f1e7d4d9d45df66f8c2f4bb0733258fa81774878` |
| Internal node | `3afebea8d6bacac9430de9a0118cfa247d2e5e31fb357ad69dabba30c8299159` |
| Data | `7486da8f1e13943fae21a0b043f1e99640d7d8ebafb25266478b5cddae1272b5` |

## Reference values

"As first written" applies the earlier wording: whole-image entries,
whole-descriptor chains and C2 for inode leaves.

| Value | As first written | Proposed |
| --- | --- | --- |
| Bitmap A checksum | `0x2bc2aa2e` | `0x2bc2aa2e` (C2), unchanged |
| Bitmap B checksum | `0x84ebc478` | `0x84ebc478` (C2), unchanged |
| Descriptor A entry for bitmap A | `0x48674bc7` | `0x2bc2aa2e` (C6) |
| Descriptor B entry for bitmap B | `0x48674bc7` | `0x84ebc478` (C6) |
| Descriptors A and B | byte-identical | C2 `0x5c4ed587` and `0x78b72612` |
| Chain naming descriptor A or B | `0x48674bc7` for both | `0x5c4ed587` or `0x78b72612` (C5) |
| Record A and record B | `0x5073f0c7`, `0xc1cb4947` | unchanged (C4) |
| Leaf A checksum | `0x8ae87ebb` | `0xcd54cfcd` (C3) |
| Leaf B checksum | `0x8ae87ebb` | `0x14d5f139` (C3) |
| Full leaf checksum | `0x948e1b2f` | `0x3c05f519` (C3) |
| Leaf A at generation 6 | not used | `0xa0358960` (C3) |
| Successor checksum | not used | `0xa0eee6eb` (C2) |
| Tail checksum | not used | `0xdd4a2a23` (C2) |
| First descriptor after format | not used | `0x150fd630` (C2) |
| Internal node checksum | `0x283f3909` | `0x283f3909` (C2), unchanged |
| Data image entry | `0xed96b643` | `0xed96b643` (C7), unchanged |

The CRC32C of all 4,096 bytes is `0x48674bc7` for every fixture sealed with
C1 or C2: both bitmaps, both descriptors, the successor, the tail, the
first descriptor after format and the internal node. It is also
`0x48674bc7` for leaf A sealed with C2. Leaves sealed with C3 are not
codewords: their whole-block CRC32C is `0x5be7f30e` for leaf A and
`0xdc84e736` for leaf B. No rule uses those values.

## Negative cases

"Rejected" means the block fails the named check and the decoder reports a
typed error. In replay a failed image discards its transaction, and a
failed descriptor ends the scan, under the existing
[selection rules](format1.md#commit-and-selection).

| Case | Construction | As first written | Proposed |
| --- | --- | --- | --- |
| N1 Substituted image | Descriptor A, with bitmap B at the image position | Entry `0x48674bc7` equals bitmap B's whole CRC, `0x48674bc7`. Accepted | Recomputed `0x84ebc478` differs from entry `0x2bc2aa2e`. Image fails |
| N2 Changed record, CRC recomputed | Leaf B's bytes with leaf A's stored checksum | C2 stays `0x8ae87ebb`. Accepted | C3 `0x14d5f139` differs from stored `0xcd54cfcd`. Rejected |
| N3 Damaged record CRC alone | Leaf A, byte 316 XOR `01` | C2 becomes `0x11c35078`. Rejected | C3 stays `0xcd54cfcd` and passes. Stored C4 `0x5073f0c6` differs from computed `0x5073f0c7`. Rejected by the record check |
| N4 Damaged trailer alone | Bitmap A, byte 4092 XOR `01` | Whole CRC `0x9522e17f` differs from entry. Image fails | Recomputed `0x2bc2aa2e` equals the entry, but the stored `0x2bc2aa2f` differs. Image fails |
| N4b Damaged body, intact trailer | Bitmap A, byte 376 XOR `10` (bit 2500) | Whole CRC `0x4364ee79` differs from entry. Image fails | Stored and entry are both `0x2bc2aa2e`. Recomputed `0xbe428ed1` differs. Image fails. Comparing only stored and entry would accept it |
| N5 Last live slot | Full leaf, record 14 changed to mode `0o100640` with its CRC at `[3900, 3904)` recomputed | C2 stays `0x948e1b2f`. Accepted | C3 changes from `0x3c05f519` to `0x22a75a49`. Rejected |
| N6 Nonzero unused slot | Leaf A, byte 572 (slot 1's CRC field) set to `01` | C2 becomes `0x6e7a74cc`. Rejected | C3 stays `0xcd54cfcd` and passes. The zero rule rejects it |
| N6b Nonzero padding | Leaf A, byte 3904 set to `01` | C2 becomes `0xbb2138b3`. Rejected | C3 becomes `0xfc9d89c5`. Rejected by C3 and by the zero rule |
| N7 Internal inode node | Internal node, byte 316 (in child 15's address) XOR `01` | C2 changes from `0x283f3909` to `0xb31417ca`. Rejected | Same, because C3 does not apply at level 1. A mask applied there would keep `0x283f3909` and accept it |
| N8 Raw data image, final byte | Data, byte 4095 XOR `ff`, as a kind-2 image | C7 changes from `0xed96b643` to `0x40ebe512`. Image fails | Same. A `[0, 4092)` rule would give `0x20db77bc` for both versions and miss it |
| N9 Wrong predecessor | Successor whose chain names descriptor B, `0x78b72612`, after descriptor A, with its own C2 recomputed (`0xa7b875ae`) | Both whole-descriptor chains are `0x48674bc7`. Accepted as a successor | Chain differs from descriptor A's `0x5c4ed587`. Not a valid successor; replay stops |
| N10 Leaf sealed with C2 | Leaf A with `0x8ae87ebb` stored at `[4092, 4096)` | This was the rule | Prescribed C3 `0xcd54cfcd` differs. Rejected. A decoder that accepted either candidate would accept it, and also leaf B under the same stored value |
| N11 Codeword-shaped file data | See [below](#codeword-shaped-file-data) | Digest cannot tell the versions apart | Unchanged. Open ([Q2](format1.md#open-review-items)) |

N9 matters for replay. Suppose an earlier replay stopped at a damaged
descriptor `t + 1` while a valid descriptor `t + 2` lay after it, which
needs damage after a flush or a device that broke its flush promise. The
writer then writes a new `t + 1` at the same position. If it has as many
images as the old one, the old `t + 2` sits exactly where the new `t + 2`
belongs. Under the first wording its chain would pass, and replay could
install a transaction from the abandoned history. Under C5 its chain names
the old `t + 1` and fails. This scenario is reasoning from the rules. No
replay has run it.

## Codeword-shaped file data

These values show the open case Q2. Digests use the binding fixture.

| Input | Digest |
| --- | --- |
| Bitmap A as file data | `0x0270407b` |
| Bitmap B as file data | `0x0270407b` |
| Leaf A sealed with C2, as file data | `0x0270407b` |
| Data pattern | `0xa781bdff` |
| Bitmap A under allocation generation 3 | `0xc7f66acc` |

- **Lost or stale write.** A file block written as bitmap B under
  allocation generation 5 has digest `0x0270407b`. If the device still
  holds bitmap A, even from an allocation under generation 3, the read
  computes `0x0270407b` and passes. With the data pattern left behind, it
  computes `0xa781bdff` and fails.
- **Wrong binding.** Bitmap A under allocation generation 3 gives
  `0xc7f66acc`, not `0x0270407b`. A misplaced read still fails.
- **Hybrid image.** As kind-2 images, bitmaps A and B both have C7
  `0x48674bc7`.
- **Embedded codeword.** Replace `[1000, 1500)` of the data pattern with a
  496-byte message and `LE32` of its CRC32C. Message 1 is bytes `0, 1, …,
  199` twice followed by 96 zero bytes. Message 2 is 496 zero bytes. Both
  blocks have digest `0x375eebf1`. With an inner CRC32C that starts from
  `0x12345678` and has no final XOR, both have `0x65191d4f`. Damaging the
  inner CRC alone gives `0x27afb0ea`.
- **Prefix and suffix.** The CRC32C of `"pre"`, then the sealed bitmap,
  then bytes `0, 1, …, 36` is `0x0b4a5b2e` for both A and B.

These values contradict the earlier claim that stale content always fails
its digest, and the rationale recorded in
[O8](format1.md#o8-lost-metadata-writes). The specification now states the
exception, and the decision stays open for review.

## Checks run

Three implementations computed every checksum on this page, 65 values in
all, including `CRC32C("123456789") = 0xe3069283`. Each also maps the empty
input to 0. They agreed on every value. The values requested in review
matched without adjustment. Stored values derived by flipping a bit, such
as `0x5073f0c6`, are byte edits, not computations.

1. **Bitwise reference.** A Python function written for this review: shift
   right, XOR `0x82f63b78` when the low bit is set, initial value and final
   XOR all ones. A separate Python encoder built the fixtures.
2. **Core routine.** `crc32c` from [checksum.rs](../core/src/checksum.rs),
   compiled unchanged into temporary Rust programs with rustc 1.97.0
   through a `#[path]` module. One program had its own encoder. It rebuilt
   the 12 fixtures and asserted that their bytes equal the Python
   encoding. A second program computed each value from the fixture bytes,
   with the listed changes and masks applied.
3. **Third-party package.** The `crc32c` package 2.9.post0 from PyPI,
   using its hardware path, over the same inputs.

`sha256sum` and Python's `hashlib` agree on the fixture hashes. The
programs were temporary and untracked, outside the checkout. The repository
gains no code, test, dependency or CI change.

These checks confirm checksum values only. They do not show that a codec
selects the right coverage, that replay follows the chain, or that FSCK
reports these cases. The [verification plan](format1.md#verification-plan)
assigns those tests to META2a, META2b and META2c.
