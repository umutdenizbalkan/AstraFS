# AFS-FORMAT1 · Checksum coverage and digest vectors

**Correction proposed and accepted 2026-12-21.** This page supports the
[checksum coverage](format1.md#checksum-coverage) section of the format 2
design. The owner accepted the correction on 2026-12-21
([A1 decisions](format1.md#a1-decisions)). The layout is not frozen.
META2a's [provisional codecs](format2-codecs.md) now encode and decode
these fixtures ([codec check](#codec-check)). No replay or FSCK implements
these rules yet. The checks below are arithmetic and codec checks only, and
no calculation can establish crash safety.

**Review follow-up, accepted 2026-12-21.**
[Amendment A1](format1.md#a1-review-follow-up) keeps CRC32C for metadata
and replaces the data digest with XXH64. This page adds the
[XXH64 vectors](#xxh64-data-digests) and a
[valid generation-2 pair](#fixtures). The CRC32C values of the first
correction stay as recorded. They now serve as regression controls. The
decisions recorded with the acceptance add the
[epoch and install floor vectors](#epoch-and-install-floor-vectors).

## Problem

CRC32C as the core defines it ([checksum.rs](../core/src/checksum.rs))
maps any message followed by `LE32` of its own CRC32C to `0x48674bc7`. The
specification as first written relied on whole-block values in three
places:

- A journal entry for a metadata image stored the CRC32C of the whole
  4,096-byte image. Under that wording every block was sealed over
  `[0, 4092)`, inode leaves included, so every sealed block gave
  `0x48674bc7`, and a descriptor accepted any valid metadata block in place
  of its own. Under the corrected rules this holds only for blocks sealed
  with C1 or C2. A C3 leaf's whole-block CRC32C is not a constant.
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
| First after format | `AFS2JDSC`, 5, 1, generation 2 | Chain 0. Entry 0: home 1027, bitmap A's C6, kind 1. Isolated arithmetic only, not a valid replay pair: the entry names bitmap A at generation 5, but an image logged by transaction 2 carries generation 2 |
| Bitmap A at generation 2 | `AFS2BMAP`, 1027, 0, generation 2 | As bitmap A, with only the generation changed, then resealed with C2 |
| First after format, valid pair | `AFS2JDSC`, 5, 1, generation 2 | Chain 0. Entry 0: home 1027, the C6 value of bitmap A at generation 2, kind 1 |
| Full leaf | `AFS2INOD`, 1030, 15 | Slots 0 to 14 hold records like record A for inodes 2 to 16 |
| Internal node | `AFS2INOD`, 1031, 16, level 1 | Entry `i`: key `2 + 15i` at `[64 + 16i, 72 + 16i)`, child `2000 + i` at `[72 + 16i, 80 + 16i)` |
| Data | no envelope | Byte `j` is `(7j + 3) mod 256` |
| Binding | 64 bytes | Volume ID as above, group 1, `"AFSD"`, inode 2, inode generation 2, logical block 0, physical block 1029, allocation generation 5 |

The tail and successor follow descriptor A as a ring would: descriptor A
sits at block 5 with one image at 6, so its successor is at block 7. They
use `s = 2` and `J = 1024`, so the ring spans blocks 5 to 1024.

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
| Bitmap A at generation 2 | `4cf19c4917579efb270cb0612777157db92a0507915176de6ac06b49b54f90fd` |
| First after format, valid pair | `d8f6e543c1bf94721c178a2a04826371809471483a4298516d773a91a88327c9` |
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
| First descriptor after format | not used | `0x150fd630` (C2); isolated arithmetic |
| Bitmap A at generation 2 | not used | `0xd5df1aef` (C2), also its C6 entry |
| First descriptor after format, valid pair | not used | `0x3654d645` (C2) |
| Internal node checksum | `0x283f3909` | `0x283f3909` (C2), unchanged |
| Data image entry | `0xed96b643` | `0xed96b643` (C7), unchanged |

The CRC32C of all 4,096 bytes is `0x48674bc7` for every fixture sealed with
C1 or C2: both bitmaps, bitmap A at generation 2, both descriptors, the
successor, the tail, both first descriptors after format and the internal
node. It is also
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
| N9 Wrong predecessor | Successor whose chain names descriptor B, `0x78b72612`, after descriptor A, with its own C2 recomputed (`0xa7b875ae`) | Both whole-descriptor chains are `0x48674bc7`. Accepted as a successor | Chain differs from descriptor A's `0x5c4ed587`. Not a valid successor. First correction: replay stops. Decided 2026-12-21: both carry epoch 0, the tail's, so this is a current-epoch [chain conflict](format1.md#predecessor-chain); replay refuses and reports position 7, sequence 6, expected `0x5c4ed587` and actual `0x78b72612` |
| N10 Leaf sealed with C2 | Leaf A with `0x8ae87ebb` stored at `[4092, 4096)` | This was the rule | Prescribed C3 `0xcd54cfcd` differs. Rejected. A decoder that accepted either candidate would accept it, and also leaf B under the same stored value |
| N11 Codeword-shaped file data | See [below](#codeword-shaped-file-data) | Digest cannot tell the versions apart | First correction: unchanged CRC32C digest. Q2 direction: XXH64 digests differ ([XXH64 vectors](#xxh64-data-digests)); the CRC32C values remain regression controls |

N9 matters for replay. Suppose an earlier replay stopped at a damaged
descriptor `t + 1` while a valid descriptor `t + 2` lay after it, which
needs damage after a flush or a device that broke its flush promise. The
writer then writes a new `t + 1` at the same position. If it has as many
images as the old one, the old `t + 2` sits exactly where the new `t + 2`
belongs. Under the first wording its chain would pass, and replay could
install a transaction from the abandoned history. Under C5 its chain names
the old `t + 1` and fails, and under the Q3 direction replay refuses. The
[restart model](format1-model.md#results) reached this case only with a
damaged or lost descriptor. It also found the limit of the chain: if the
new `t + 1` happens to be byte-identical to the old one, the old `t + 2`
passes. R2, decided for [Q4](format1.md#open-review-items) on 2026-12-21,
addresses that case. The replay that stopped publishes a final recovery
tail with a new epoch, so the new `t + 1` carries that epoch and the old
`t + 2` carries an earlier one. The scan ends there as retired history.

## Codeword-shaped file data

These values show case Q2 under the CRC32C digest of the first correction.
They stay as regression controls for the review direction, which replaces
that digest with [XXH64](#xxh64-data-digests). Digests use the binding
fixture.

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
[O8](format1.md#o8-lost-metadata-writes). They are the new evidence for the
Q2 direction: the CRC32C digest fails systematically on ordinary
CRC-sealed file contents, not only by chance.

## XXH64 data digests

The Q2 direction defines C8 as `LE64(XXH64(binding || block[0, 4096)))`,
seed 0, over one 4,160-byte message. The algorithm is classic XXH64 as the
[upstream specification](https://github.com/Cyan4973/xxHash/blob/dev/doc/xxhash_spec.md)
defines it, version 0.2.0. The stored bytes are the numeric result, least
significant byte first. The upstream canonical display is big-endian, so
the bytes on disk read in reverse of the printed hexadecimal value. The
message is 130 stripes of 32 bytes, so the algorithm has no tail bytes to
process.

Sanity values: XXH64 of the empty input is `0xef46db3751d8e999`, and of
`"abc"` is `0x44bc2cf5ad770999`.

All values below use the binding fixture with allocation generation 5
unless a row changes it.

| Input | XXH64 | Bytes at `[32 + 8j, 40 + 8j)` | CRC32C control |
| --- | --- | --- | --- |
| Bitmap A as file data | `0x60a3f7196c4034ca` | `ca 34 40 6c 19 f7 a3 60` | `0x0270407b` |
| Bitmap B as file data | `0xd6fe78ff21032308` | `08 23 03 21 ff 78 fe d6` | `0x0270407b` |
| Leaf A sealed with C2, as file data | `0x16441074136071ea` | `ea 71 60 13 74 10 44 16` | `0x0270407b` |
| Embedded message 1 | `0xbab310b9c0dc0599` | `99 05 dc c0 b9 10 b3 ba` | `0x375eebf1` |
| Embedded message 2 | `0x76443710fc10ed86` | `86 ed 10 fc 10 37 44 76` | `0x375eebf1` |
| Data pattern | `0x08d3fc8d7e6cc0ec` | `ec c0 6c 7e 8d fc d3 08` | `0xa781bdff` |

Cases:

- **Equal C7, different C8.** As kind-2 images, bitmaps A and B both have
  C7 `0x48674bc7`. Their XXH64 digests differ, so the mandatory digest check
  of a hybrid image tells them apart.
- **Stale content.** The item for bitmap B stores `0xd6fe78ff21032308`. A
  device that returns bitmap A instead gives `0x60a3f7196c4034ca`, and the
  read fails. The reader computes with the item's current binding, whatever
  bytes the device returned.
- **Final byte.** The data pattern with byte 4095 XOR `ff` gives
  `0xf9055ff2e1016aeb`. With byte 0 XOR `01` it gives `0xcb6c409a2931da66`.
- **Changed binding.** Bitmap A under each changed binding field:

| Binding change | XXH64 |
| --- | --- |
| None | `0x60a3f7196c4034ca` |
| Allocation generation 3 | `0x61f647c05b8460ae` |
| Inode 3 | `0xaf2576041621fdff` |
| Inode generation 3 | `0xaabadb48bc7e0446` |
| Logical block 1 | `0x7a9984126f9c5239` |
| Physical block 1030 | `0xfd2392978cb4df2b` |
| Group 2 | `0xd24990f6d7bda13d` |
| Volume ID byte 0 set to `01` | `0xa8fa8587ba8caf9e` |

**Expected item bytes.** A written one-block item for the data pattern at
physical block 1029, allocation and data generation 5, has this 40-byte
payload:

```text
05 04 00 00 00 00 00 00  01 00 00 00 01 00 00 00
05 00 00 00 00 00 00 00  05 00 00 00 00 00 00 00
ec c0 6c 7e 8d fc d3 08
```

Its SHA-256 is
`33b2147ff2d8f1d461b3f850489317181ddf8eba71bfd1e0370ede4ae39b371e`. Inline
in an inode, the item takes 48 bytes: the key, logical block 0 as eight
zero bytes, then the payload.

XXH64 removes the construction behind N11: it is not linear, and blocks
that differ inside a codeword get unrelated digests. It does not make
detection certain. Two different blocks under one binding share a digest
by chance with probability about 2^-64, and anyone who can write the
device can compute matching digests. A lost write whose old bytes equal the
new bytes is not detectable and needs no detection.

## Epoch and install floor vectors

The [decisions of 2026-12-21](format1.md#a1-decisions) add an epoch at
tail `[88, 96)` and descriptor `[72, 80)`, and an install floor at tail
`[96, 104)` ([tail record](format1.md#tail-record)). Both were reserved
zero bytes, so the existing tail and successor, with epoch 0 and floor 0,
keep their bytes and checksums. These fixtures continue the ring of the
[fixtures](#fixtures) above, with `s = 2` and `J = 1024`. Tails use count 0,
flags 0 and the generation `c`. Slot A is block 3 and holds even `k`; slot
B is block 4 and holds odd `k`. The floor bound is
`5 < a <= 5 + floor(1020 / 2) = 515`. The mirrors of A and B are blocks 1025
and 1026. A mirror differs from its primary in the address and C2 only.

| Fixture | Slot, block | `k` | `c` | Next | Chain | Epoch | Floor |
| --- | --- | ---: | ---: | ---: | --- | ---: | ---: |
| Tail, existing | A, 3 | 2 | 5 | 7 | descriptor A's C2, `0x5c4ed587` | 0 | 0 |
| Floor tail | B, 4 | 3 | 5 | 7 | `0x5c4ed587` | 0 | 6 |
| Checkpoint tail | A, 3 | 4 | 6 | 9 | the successor's C2, `0xa0eee6eb` | 0 | 0 |
| Recovery tail | A, 3 | 4 | 6 | 9 | `0xa0eee6eb` | 1 | 0 |
| Discard tail | B, 4 | 3 | 5 | 7 | `0x5c4ed587` | 1 | 0 |

The successor at epoch 1 is the successor with `LE64` 1 at `[72, 80)`. Its
entries and chain are unchanged. The floor tail is the floor record a
checkpoint or recovery publishes before installing sequence 6. The
checkpoint tail and the recovery tail are the two ways to finish it. The
discard tail is a final recovery tail after a discard with nothing to
install.

Bytes `[64, 112)` of three tails and `[64, 80)` of the successor at epoch 1:

```text
Floor tail      03 00 00 00 00 00 00 00  07 00 00 00 00 00 00 00
                87 d5 4e 5c 00 00 00 00  00 00 00 00 00 00 00 00
                06 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00
Recovery tail   04 00 00 00 00 00 00 00  09 00 00 00 00 00 00 00
                eb e6 ee a0 00 00 00 00  01 00 00 00 00 00 00 00
                00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00
Discard tail    03 00 00 00 00 00 00 00  07 00 00 00 00 00 00 00
                87 d5 4e 5c 00 00 00 00  01 00 00 00 00 00 00 00
                00 00 00 00 00 00 00 00  00 00 00 00 00 00 00 00
Successor, e 1  87 d5 4e 5c 00 00 00 00  01 00 00 00 00 00 00 00
```

Four negative fixtures change one field each:

| Fixture | Built as | Change |
| --- | --- | --- |
| Floor tail at epoch 1 | Floor tail | Epoch 1 |
| Checkpoint tail below the floor | Checkpoint tail | `c` 5, next 7, chain `0x5c4ed587` |
| Floor equal to `c` | Floor tail | Floor 5 |
| Floor past the bound | Floor tail | Floor 516 |

| Fixture | C2 | SHA-256 |
| --- | --- | --- |
| Tail, existing | `0xdd4a2a23` | `803d761956e0d5ab0231c494638dde2c3ebf9fb50ce73f966671499949627052` |
| Successor, existing | `0xa0eee6eb` | `bf5d2a2478ee16d67ce300eae4c390b65bc49433c7387f8d1343a43942f769f8` |
| Floor tail | `0x3df72684` | `6b4238f6cb6b4cf4047badb6bce662664956deb8dec4a12268c81dff73c4f025` |
| Checkpoint tail | `0xa25699c7` | `e9f23ca30f0231f08872578f87831c66ddb0e840fd6eaa3aed704a21cddefd7a` |
| Recovery tail | `0xeaf6cc4d` | `d89b5072a7db28792e8997605c1ee47eafabb5adaca41764d4c7c71e989609d0` |
| Discard tail | `0x48b4671a` | `2d8c17191a42c7b4f043276d54bfbc0420505ad859b02d421b2e1c1ef7a106e8` |
| Successor at epoch 1 | `0xc70983e7` | `0bacd62c42972a2c1d89169f3b15aa5d926155a0526983819861b16d9074a0b4` |
| Floor tail at epoch 1 | `0x7557730e` | `2094566a447bd0aac9e79be34f72b0fe40b7765d9388754adfbf044a2ec26815` |
| Checkpoint tail below the floor | `0xd0d4d664` | `0a0d916c684885b6ce2ebdc6de7bd51bc100192e5935845411aef5b707460a06` |
| Floor equal to `c` | `0x2306ac8e` | `5e3654437ab69be4fc4c585df2362abe649af0220cc612007d8230a00fa89dbb` |
| Floor past the bound | `0xc12c925c` | `af63bc873f66c78c02c9fe09ee38781ec20da1c0e18c44687fa7ba13e72652d3` |
| Floor tail, mirror at 1026 | `0x18f0e2a9` | `9b659bdd848c7a2763eaf5ce14ffca8a28060008cc3a8def7150505ac01d0a3e` |
| Checkpoint tail, mirror at 1025 | `0xb3ae2284` | `465f83a9d829ef9371f0a61fa89ed7811c11c3ea3468fd96707806bf8b71b942` |

Every fixture is sealed with C2, so its whole-block CRC32C is
`0x48674bc7`. Required outcomes under the
[selection rules](format1.md#selecting-a-tail) and the
[predecessor chain](format1.md#predecessor-chain):

| Slots and ring | Outcome |
| --- | --- |
| Tail and floor tail | Valid pair. The floor tail is selected, and sequence 6 must be found: the successor at epoch 0 is accepted |
| Floor tail and checkpoint tail | Valid pair. The checkpoint tail is selected |
| Floor tail and recovery tail | Valid pair. The recovery tail is selected |
| Tail and discard tail | Valid pair. The discard tail is selected. The successor at epoch 0 has an earlier epoch and ends the scan as retired history |
| Discard tail and the successor at epoch 1 | Valid successor |
| Tail and the successor at epoch 1 | Refuse: future epoch |
| Tail and the floor tail at epoch 1 | Refuse: contradictory pair. A floor record keeps the epoch |
| Floor tail and the checkpoint tail below the floor | Refuse: contradictory pair. A floor-0 tail after a floor record needs `c` equal to the floor ([clearing a floor](format1.md#adjacent-publications)) |
| Discard tail (slot B, `k` 3, `c` 5, next 7, epoch 1) and recovery tail (slot A, `k` 4, `c` 6, next 9, epoch 1) | **Refuse: contradictory pair.** Both floors are 0 and `c` advances from 5 to 6 with the epoch unchanged. A same-epoch advance of `c` needs the floor record of F1 in between, and a recovery that installs nothing keeps `c`, the position and the chain. Each tail is valid alone. Added in the review of 2026-12-21 after an earlier rule accepted this pair |
| Floor equal to `c`, or past the bound | Invalid slot. The other slot is used alone |

A refusal in this table writes and flushes nothing.

**Which pairs can occur.** These fixtures are isolated arithmetic. The
pairs reuse one set of values to show each rule, and several are not
reachable histories: the existing tail has `k` 2 and `c` 5, and a volume
cannot reach that from format, where the first tail has `k` 1 and `c` 1. The
[adjacent-publications table](format1.md#adjacent-publications) lists a
reachable history, from format through the first writable open, a commit,
a floor and a completion. The transition classes are:

| Pair | Class | Reachable from format |
| --- | --- | --- |
| Tail, floor tail | Floor record after a checkpoint tail | As a pair, yes, with other values |
| Floor tail, checkpoint tail | Completion without a new epoch | Yes |
| Floor tail, recovery tail | Completion with the final recovery tail | Yes |
| Tail, discard tail | Recovery without installation | Yes |
| Tail, floor tail at epoch 1 | Negative | No, it never occurs |
| Floor tail, checkpoint tail below the floor | Negative | No |
| Discard tail, recovery tail | Negative: two floor-0 tails with `c` advancing | No |

The decisions about which pairs refuse come from the
[transition table](format1.md#adjacent-publications) and need no new
bytes. The fixtures and hashes above did not change.

## Checks run

The first correction's CRC32C values were computed as described below.
Three implementations computed every checksum in that correction, 65 values in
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

The review follow-up added these checks, also in temporary programs outside
the checkout:

1. **Generation-2 pair.** The bitwise reference, the core routine and the
   `crc32c` package each computed `0xd5df1aef` for bitmap A at generation 2
   and `0x3654d645` for the first descriptor after format that names it.
   Both are the values requested in review. All three give `0x48674bc7`
   over each whole block.
2. **XXH64.** Three implementations computed every XXH64 value on this page,
   17 inputs in all, and agreed on each:
   - a Python function written for this review from the upstream
     specification 0.2.0, with its own stripe, merge, tail and avalanche
     steps;
   - the `xxhash` package 4.1.0 from PyPI, which wraps the upstream C
     library 0.8.4;
   - the `twox-hash` crate 2.1.5 in a temporary Rust program built with
     rustc 1.97.0, which also hashed every input again in 7-byte pieces
     through its streaming interface and compared the results.

   The five values requested in review matched without adjustment. Python's
   `struct` packing and a hand-written byte list gave the same item bytes.

These checks confirm values only. When they ran the format had no XXH64
code. META2a later added a provisional
[XXH64 in the core](../core/src/format2/xxh64.rs), which reproduces these
values ([codec check](#codec-check)). INTEGRITY1 still measures it and
chooses the implementation under the
[dependency rules](format1.md#implementation-plan).

The PR #40 review corrections (see the [model note](format1-model.md#pr-40-review-corrections))
reused these fixtures without new bytes: the pair predicate of the transition table
was applied to every ordered pair of the five tail fixtures (Tail, Floor,
Checkpoint, Recovery, Discard) with `k` differing by one. Exactly four are
valid: Tail then Floor, Floor then Checkpoint, Floor then Recovery and Tail
then Discard. Discard then Recovery is rejected, as required.

The decisions of 2026-12-21 added these checks, again in temporary
programs outside the checkout:

1. **Encoder.** A new Python encoder built the 11 fixtures in
   [epoch and install floor vectors](#epoch-and-install-floor-vectors). It
   rebuilt descriptor A, leaf A at generation 6, the existing tail and the
   existing successor, and reproduced their recorded bytes and hashes
   exactly. `od` confirmed the placement of each new field.
2. **CRC32C.** The bitwise reference, the core routine compiled unchanged
   with rustc 1.97.0, and the `crc32c` package 2.9.post0 each computed the
   C2 value and the whole-block value of all 11 fixtures, 22 values. They
   agreed on every value.
3. **Hashes.** `sha256sum` and Python's `hashlib` agree on the 11 hashes.

The required outcomes follow from the rules, applied by hand. The
[restart model](format1-model.md#decided-rules-2026-12-21) applies the same
rules to abstract states, not to these bytes. When these checks ran no
codec decoded the fixtures; the [codec check](#codec-check) below now does.

These checks confirm checksum values only. They do not show that a codec
selects the right coverage, that replay follows the chain, or that FSCK
reports these cases. The [verification plan](format1.md#verification-plan)
assigns those tests to META2a, META2b and META2c.

### Codec check

META2a's [provisional codecs](format2-codecs.md) rebuild every fixture on
this page through the real encoders, with no change to any byte, checksum
or hash above:

- The 14 hashed fixtures and the 9 epoch and floor fixtures match their
  published SHA-256 values, checksums and listed bytes
  ([fixture tests](../core/tests/format2/fixtures.rs),
  [journal tests](../core/tests/format2/journal.rs)). The tests hold the
  published values as constants.
- Each negative case N1 to N11, N4b and N6b decodes to its required outcome
  with a typed error. N9 is a chain conflict at position 7, sequence 6,
  expected `0x5c4ed587`, stored `0x78b72612`
  ([negative cases](format2-codecs.md#published-fixtures)).
- Every outcome in the
  [required outcomes](#epoch-and-install-floor-vectors) table is reproduced
  by the tail selection and the successor classification, including the
  contradictory pair of the discard tail in B and the recovery tail in A
  ([pair outcomes](format2-codecs.md#pair-outcomes)).
- The six XXH64 digests of the [XXH64 vectors](#xxh64-data-digests), with
  their stored bytes, every row of the binding-change table and the CRC32C
  regression controls of
  [codeword-shaped file data](#codeword-shaped-file-data) are reproduced by
  the core's XXH64 and CRC32C.
- An [independent Python encoder](../tools/format2_vectors.py), outside the
  Rust dependency graph, rebuilds the same 23 fixtures, the N9 successor
  and 11 goldens, and CI compares them byte for byte with the blocks the
  Rust tests write. It adds 36
  [further cases](format2-codecs.md#independent-checker) apart from these.

The fixtures stay isolated arithmetic: several pairs are not reachable
histories ([which pairs can occur](#epoch-and-install-floor-vectors)). The
codec tests add one reachable history from format through a recovery
([arithmetic and reachable history](format2-codecs.md#arithmetic-fixtures-and-reachable-history)).
Nothing here shows that replay follows the chain or that FSCK reports these
cases; META2b and META2c own those tests.
