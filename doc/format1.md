# AFS-FORMAT1 · Format 2 design candidate

**This is a design.** META2a's [provisional codecs](format2-codecs.md)
encode and decode its blocks in isolation. No mount path, replay or FSCK
implements it. Existing images keep their current formats and behavior.
The owner recorded the [decisions](#decisions) on 2026-12-18, so this
specification is the freeze candidate. The [FSTESTS1 baseline](fstests1.md)
is recorded. On 2026-12-21 the owner accepted the
[checksum coverage](#checksum-coverage) correction and the
[review follow-up](#a1-review-follow-up), amendment A1, with
clarifications. The owner also chose an epoch to retire discarded history
and an install floor to cover installation, and set the policy for journal
damage after acknowledgement ([A1 decisions](#a1-decisions)). META2a's
provisional codecs and META2b's [formatter and journal 5](format2-journal.md)
are merged. The codecs follow three rules
that the owner confirmed on 2026-12-22 for the provisional codecs
([codec rules](#open-review-items)): the [summary count](#free-space) (S1), the
[clean flag](#the-clean-flag) (T1) and a
[sealed descriptor with an invalid body](#sealed-descriptor-with-an-invalid-body)
(D1). On the same day the owner confirmed two rules from META2b: the
[ring overlap](#descriptor-past-the-free-ring) refusal and the
[summary read count](#recovery-bounds).
The format is frozen only after codecs and golden vectors confirm the
layout. The owner decided the damage mechanism (Q6) and the tail fallback (Q7)
on 2026-12-25 ([outcome](q6-q7-outcome.md)). Until the freeze a review may still
change the layout ([implementation plan](#implementation-plan)).

Format 2 stores metadata in on-disk trees that are loaded on demand. It
writes file data outside the journal and adds a 64-bit digest for every
4 KiB data block. It also persists POSIX attributes and reserves bounded
space for extended attributes and quotas. It keeps 4 KiB blocks, CRC32C
for metadata, the redo journal model, the [restart contract](crash-contract.md) and independent
group roots.

The sections follow the order of a review: scope, layout, behavior,
compatibility, decisions and then verification.

## Goals

- Keep all metadata on disk and load it on demand. Memory depends on
  configured caches and per-operation budgets. It does not depend on
  volume size, file count or directory size.
- Remove the fixed per-mount tables. The Linux mount currently admits
  [512 inodes and 256 open files](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/workspace.rs).
  A paged catalog holds at most 335 inodes.
- Allow per-inode concurrency later. Name every structure that keeps a
  single writer and give the reason.
- Bound every traversal by depth, fan-out, entry count and work per
  operation.
- Answer an iomap-style mapping query.
- Write file data without passing it through the journal.
- Meet the [file data integrity requirement](group1.md#file-data-integrity-remains-open).
- Persist POSIX attributes and support every POSIX file type.
- Return an error for a corrupt or hostile image. Never panic, hang,
  allocate without bound or read out of bounds.
- Provide compat, ro_compat and incompat feature flags.
- Be the only format a future kernel driver supports.

## Non-goals

- Code, tests, encoders or decoders in this milestone.
- A shared namespace, cross-group rename, group resize or balancing.
  Each group keeps its own root and cross-root `EXDEV`.
- Snapshots, reflinks, compression, encryption and deduplication. Digests
  bound to an inode and logical address exclude shared blocks
  ([D4](#d4-checksum-granularity-and-placement)).
- Authentication. CRC32C and XXH64 detect accidental damage. Neither
  resists forgery. fs-verity and dm-verity remain the route for authenticated data.
- Block sizes other than 4 KiB, big-endian layouts and case-insensitive names.
- Online resize, several devices and an external journal.
- Conversion or migration of images of the older formats. They are [retired](#o6-legacy-cutover).

## Kernel fit

The kernel guide for new filesystems was added in Linux 7.2 (observed
2026-12-17, [Adding new filesystems](https://docs.kernel.org/filesystems/adding-new-filesystems.html)).
A new filesystem must:

- use folios and iomap instead of buffer heads;
- ship mkfs, and preferably fsck;
- report fstests results;
- handle corrupted images without memory corruption, hangs or crashes.

Format 2 serves these points directly. File data has a block mapping
that iomap can consume. Every metadata block carries checks that a
decoder applies before use. Every walk has a fixed bound. The
[mainline track](roadmap.md#mainline-track) covers the remaining
entry conditions.

### Data checksums in the kernel

A kernel driver that verifies data digests needs two guarantees from the
page cache and the block layer. The references below are to the Linux
sources at 7.4-rc7, read on 2026-12-18. KCORE1 must check them again
against the kernel it targets.

- **Stable pages during writeback.** The digest is computed from the folio
  before the device write. If an `mmap` store or a buffered write changes
  the block between digest computation and the device write, the stored
  digest no longer matches the bytes on disk. A later read then reports
  damage that does not exist. Linux provides stable writes for this.
  `SB_I_STABLE_WRITES` in `include/linux/fs/super_types.h` ("don't modify
  blks until WB is done") makes `fs/inode.c` mark each new mapping with
  `AS_STABLE_WRITES`. `folio_wait_stable()` in `mm/page-writeback.c` then
  waits for writeback before a folio may change. iomap calls it when it
  takes a folio for a buffered write and in `iomap_page_mkwrite()`, both
  in `fs/iomap/buffered-io.c`. The driver must set the superblock flag.
  Stores to a folio under writeback then wait. The cost of that wait is not
  measured.
- **Stable buffers for direct I/O.** User memory can change while a direct
  write is in flight. `IOMAP_DIO_BOUNCE` in `include/linux/iomap.h` copies
  through a bounce buffer and is documented as "needed if the device needs
  stable data to checksum". `IOMAP_DIO_FSBLOCK_ALIGNED` keeps every bio
  aligned to the filesystem block "for filesystems which need to
  calculate/verify the checksum of each fs block".
- **Verify before a folio is up to date.** A buffered read must check every
  block's digest before the folio range is marked up to date. Otherwise
  another reader could see unverified bytes in the page cache. iomap lets a
  filesystem supply `struct iomap_read_ops` with its own `read_folio_range`
  and `submit_read`, and `iomap_bio_submit_read_endio()` accepts a custom
  bio completion. The range becomes up to date only when the filesystem
  calls `iomap_finish_folio_read()` without an error
  (`fs/iomap/buffered-io.c`). The default completion in `fs/iomap/bio.c`
  moves to task context only on an I/O error, so a driver that computes
  CRCs on every read must defer its own completion. The read context
  already carries fs-verity state, a precedent for verification in this
  path.
- **Verify direct reads.** `struct iomap_dio_ops` accepts a `submit_io`
  method that replaces the bio completion, which must end with
  `iomap_dio_bio_end_io()`. With `IOMAP_DIO_BOUNCE`, the filesystem "must
  hook into the I/O submission and offload completions to user context for
  reads".

btrfs, the main checksummed Linux filesystem, uses iomap only for direct
I/O. `btrfs_dio_ops` in `fs/btrfs/direct-io.c` supplies `submit_io`, sets
`IOMAP_DIO_FSBLOCK_ALIGNED`, and adds `IOMAP_DIO_BOUNCE` to writes of files
with checksums ("Data checksum requires stable buffer"). Its buffered reads
go through its own `btrfs_read_folio()` and `btrfs_readahead()` in
`fs/btrfs/inode.c`, outside iomap. This review read btrfs only and did not
survey other filesystems. A btrfs-like precedent for verified buffered reads
through iomap was therefore unconfirmed. [KCORE1a](kcore1.md#data-digests-against-the-kernel-source) found
one in XFS and more to observe, in the same release. These questions stay open for
KCORE1:

- custom read operations, or the default bios with a deferred verifying
  completion;
- the cost of bounce buffers for direct writes and reads;
- computing digests in writeback through `struct iomap_writeback_ops`
  (`writeback_range` and `writeback_submit`) after the folio is stable, and
  holding them until the mapping commits.

`IOMAP_F_INTEGRITY` is not a data digest hook. It depends on
`CONFIG_BLK_DEV_INTEGRITY` and concerns block-layer integrity metadata.

## Conventions

- Implementations need a 64-bit target ([decision of
  2026-12-26](#64-bit-targets-only)). The format does not depend on it: every
  field has a fixed width.
- Integers are little-endian and unsigned unless marked signed. There is
  no endianness flag. Hosts decode fields explicitly.
- A block is 4,096 bytes. Block addresses are absolute `u64` device block
  numbers.
- CRC32C is the [existing function](../core/src/checksum.rs): reflected
  Castagnoli polynomial `0x82f63b78`, initial value and final XOR all ones.
  It maps `"123456789"` to `0xe3069283` and the empty input to 0.
- XXH64 is classic XXH64 as the
  [upstream specification](https://github.com/Cyan4973/xxHash/blob/dev/doc/xxhash_spec.md)
  0.2.0 defines it, with seed 0 ([A1](#a1-review-follow-up)). It maps the
  empty input to `0xef46db3751d8e999` and `"abc"` to `0x44bc2cf5ad770999`.
  Format 2 stores the numeric result, not the big-endian canonical form
  that the specification prints.
- Byte ranges are half-open: `[a, b)` holds bytes `a` through `b - 1`.
  `LE32(x)` is the `u32` value `x` stored least significant byte first.
  `LE64(x)` is the same for a `u64`.
- [Checksum coverage](#checksum-coverage) defines every checksum in one
  table. An ordinary metadata block stores `LE32(CRC32C(block[0, 4092)))`
  at `[4092, 4096)`, as all current formats do. Inode leaves use a masked
  variant.
- Reserved bytes are zero. Decoders reject a nonzero reserved byte. A
  later feature flag can assign meaning to reserved bytes.
- A failed check returns a typed corruption error with the structure,
  block address and field. Arithmetic on decoded values is checked.
- "Generation" means a journal sequence number unless stated otherwise.

## Checksum coverage

**Accepted 2026-12-21** ([A1 decisions](#a1-decisions)). This section
replaces the earlier wording, under which a journal entry stored the
CRC32C of a whole 4,096-byte image and a chain held the CRC32C of the
previous descriptor without naming the bytes. The owner accepted
[D13](#d13-checksum-coverage) with both corrections in
[A1](#a1-review-follow-up): rows C1 to C7 stay CRC32C with the masking and
independent checks below, and C8 becomes XXH64, which changes the size and
offsets of the data digests. Acceptance does not freeze the layout
([implementation plan](#implementation-plan)). The
[coverage vectors](format1-crc.md) give reference values and negative
cases.

This table is the only definition of what each checksum covers. Other
sections refer to its rows. Offsets in C4 are relative to the inode record.
Offsets in C8 are relative to the start of the mapping item's payload: the
offset its slot names in a slotted leaf, or the byte after its 8-byte key
in a data fork. All other offsets are relative to the block. C2 of a tail
record covers its epoch and install floor, and C2 of a descriptor covers
its epoch ([journal version 5](#journal-version-5)).

| Row | Check | Stored at | Value |
| --- | --- | --- | --- |
| C1 | Volume header | `[4092, 4096)` | `LE32(CRC32C(block[0, 4092)))` |
| C2 | Envelope block, except C3 | `[4092, 4096)` | `LE32(CRC32C(block[0, 4092)))` |
| C3 | Inode leaf: `AFS2INOD` at level 0 | `[4092, 4096)` | `LE32(CRC32C(M))`, where `M` is `block[0, 4092)` with `[316 + 256i, 320 + 256i)` replaced by four zero bytes for every slot `i` in `0 ..= 14` |
| C4 | Inode record | record `[252, 256)` | `LE32(CRC32C(record[0, 252)))` |
| C5 | Chain: descriptor `[64, 68)`, tail record `[80, 84)` | as listed | `LE32(CRC32C(P[0, 4092)))` for the predecessor descriptor `P`: the value its C2 check verified. 0 when the predecessor is checkpoint sequence 1 |
| C6 | Descriptor entry `i`, kind 1 | `[88 + 16i, 92 + 16i)` | the image's canonical checksum: C3 for an inode leaf, C2 otherwise. It equals the image's own `[4092, 4096)` |
| C7 | Descriptor entry `i`, kind 2 | `[88 + 16i, 92 + 16i)` | `LE32(CRC32C(image[0, 4096)))`. Kind 2 needs `INTEGRITY` and a verified C8 digest in the same transaction ([A1](#a1-review-follow-up)) |
| C8 | Data digest `j` of a written item | item payload `[32 + 8j, 40 + 8j)` | `LE64(XXH64(binding \|\| block[0, 4096)))`, seed 0, one 4,160-byte message ([digest and binding](#digest-and-binding)). The first correction kept `LE32(CRC32C(...))` at `[32 + 4j, 36 + 4j)`; A1 replaces it |

A block's canonical checksum is its C1, C2 or C3 value. Slot `i` of an
inode leaf occupies `[64 + 256i, 320 + 256i)`, so its record CRC lies at
`[316 + 256i, 320 + 256i)`: `[316, 320)` for slot 0 and `[3900, 3904)` for
slot 14. The padding after the slots is `[3904, 4092)`.

### Selecting the coverage

Only the magic `[0, 8)` and the level `[36, 37)` choose between C2 and C3.
Both lie inside every coverage. No count, length or offset changes a
coverage.

- **Expected type.** A tree walk, a tail read and a descriptor read know
  the magic and level they expect. They compute the coverage those
  expected values prescribe. A block whose stored magic or level differs
  then fails, as a block of the wrong type in that position always does.
- **Unknown type.** A kind-1 image in replay may be an anchor, a bitmap or
  a tree node at any level. A later FSCK salvage scan may read blocks of
  unknown type. The stored magic and level select the coverage. They must
  name a type and level allowed in that position.
- **One candidate.** A decoder may compute both candidates in one pass
  before it reads any field. It accepts the block only if the stored
  checksum equals the candidate that the selecting magic and level
  prescribe. A block whose stored checksum matches only the other candidate
  is corrupt. A decoder never accepts whichever candidate happens to match.

The rule "checksum before any field" therefore has one exception. Magic
and level are read to select the coverage. Their values are validated
only after the selected checksum passes.

### Inode leaf checksum

C3 changes only the checksum input. The stored record CRCs stay in place,
and their checks are never skipped. A decoder:

- checks C4 independently for every live slot, `i < count`;
- requires every byte of the unused slots, `count ..= 14`, and of the
  padding `[3904, 4092)` to be zero.

A masked byte is therefore protected by C4 in a live slot and by the zero
rule in an unused one. C3 does not apply to inode nodes at levels 1 to 7,
to other leaf kinds or to other block types. Digests in mapping items and
image CRCs in descriptor entries are checksums of other blocks. They are
covered like any other field and are never masked.

CRC32C is linear. Any message followed by `LE32` of its own CRC32C has the
CRC32C `0x48674bc7`. More generally, two blocks that differ only inside
such a codeword, at the same offset and length, have the same CRC32C over
any range that holds the codeword. Under C2, a changed record with a
recomputed record CRC would leave the leaf checksum unchanged. Excluding
only the leaf's last four bytes does not help. The
[negative cases](format1-crc.md#negative-cases) show both.

### Journal checksums

- **Metadata images.** A kind-1 entry stores the image's canonical
  checksum (C6), never the CRC32C of the whole sealed image. That value is
  `0x48674bc7` for every block sealed with C1 or C2. A C3 leaf's whole-block
  value varies, because its checksum covers a masked input, but it is not a
  canonical checksum either. The writer seals the image and
  stores the same value in the entry. Replay recomputes the canonical
  checksum from the bytes it read. The result must equal both the image's
  stored checksum and the entry. Agreement between the entry and the
  stored checksum alone is not enough, because a damaged body under an
  intact trailer would pass. The image must then pass its envelope and body
  checks, including C4 and the zero rule for an inode leaf.
- **Data images.** A kind-2 entry covers all 4,096 raw bytes (C7). Replay
  then checks the image against the XXH64 digest (C8) of the one written
  item in the same transaction that maps it, with or without `DATA_CHECK`
  ([A1](#a1-review-follow-up)). An image that passes C7 and fails C8 is a
  failed image. The 64-byte binding is unchanged.
- **Chains.** A chain (C5) stores the predecessor's verified checksum,
  never the CRC32C of a whole descriptor, which would be the same for every
  descriptor. [Predecessor chain](#predecessor-chain) gives the rules.

### What the checks provide

These checks detect accidental damage. They are not authentication: anyone
who can write the device can compute matching values. A 32-bit or 64-bit
check also cannot detect every change. The correction removes the cases in
which two valid blocks share a check value by construction. It does not
make detection collision-free. The first correction kept one such case for
file data, because its digest was CRC32C ([Q2](#open-review-items)).
[A1](#a1-review-follow-up) removes it with XXH64.

Legacy formats keep their own rules. Journal versions 2 to 4 already bind
metadata images over `[0, 4092)` and compare the embedded CRC separately
(`payload_crc` in [record.rs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal/record.rs)).
[CORE8](core8.md) gives the reason: an outer checksum over the trailer
gives every valid codeword the same residue. Format 2 applies the same rule
to its own journal.

## Volume layout

```text
block 0             volume header, copy 0
block 1             volume header, copy 1
block 2 .. B        groups 1 ..= N, boundaries as in GROUP1

group g: start s, end e, size G = e - s
s                   anchor
s+1, s+2            journal tail records A and B
s+3 .. s+J-2        journal ring, R = J - 4 blocks, both ends included
s+J-1, s+J          mirrors of tail records A and B
s+1+J               allocation bitmap, M = ceil(G / 32,224) blocks
s+1+J+M             free summary, S = ceil(M / 1,007) blocks
s+1+J+M+S .. e      dynamic area: tree, xattr and file data blocks
```

A volume with one group replaces today's single-root layout. Format 2
has no separate ungrouped mode. Group boundaries use the
[GROUP1 formula](group1.md#volume-directory):
`boundary(i) = 2 + i * floor((B - 2) / N) + min(i, (B - 2) mod N)`.

A group needs at least `1 + J + M + S + 64` blocks. With the default
journal of 1,024 blocks that is 1,091 blocks, about 4.3 MiB.

## Volume header

Blocks 0 and 1 hold copies of the header. They differ only in the copy
address and the CRC.

```text
Offset  Size  Field                     Rule
0       8     magic                     "ASTRAFS\0"
8       4     version                   2. Everything else is refused.
                                        Above 2: refuse.
12      4     block size                4096
16      8     block count B             B * 4096 fits in u64; B <= device blocks;
                                        B >= 2 + N * minimum group size
24      16    volume ID                 not all zero
40      8     header generation         nonzero
48      8     compat features           unknown bits ignored and preserved
56      8     ro_compat features        unknown bits: read-only access only
64      8     incompat features         unknown bits: refuse
72      8     copy address              0 or 1, equal to the block read
80      4     group count N             1 ..= 64
84      4     journal blocks J          512 ..= 65,536; J * N <= 65,536
88      16    directory hash key        any value, random at format time
104     1     metadata checksum         1 (CRC32C)
105     1     data digest algorithm     2 (XXH64) if INTEGRITY is set, else 0;
                                        1 is reserved and refused (A1)
106     2     inode record size         256; 512 needs a later incompat bit
108     20    reserved                  zero
128     64    label                     bytes after the first zero byte are zero
192     64    reserved                  zero
256     3072  group rows                64 rows of 48 bytes; rows >= N all zero
3328    764   reserved                  zero
4092    4     CRC32C                    C1: LE32(CRC32C(block[0, 4092)))
```

The probe keeps the [v0 rules](v0.md#read-only-probe). It checks the CRC
before any field. A blank or bad-checksum copy allows degraded use of
the other copy. Any other mismatch between valid copies refuses the
image. The comparison skips the copy address and CRC.

The probe refuses `J * N` above 65,536 blocks, 256 MiB of journal per
volume, before it reads any journal block. The message names both values,
for example "journal blocks 4096 times group count 64 exceeds the
65,536-block replay limit". The default journal of 1,024 blocks fits 64
groups. This rule bounds replay for the whole volume
([recovery bounds](#recovery-bounds)).

### Group rows

```text
Offset  Size  Field               Rule
0       4     group ID            row index + 1
4       4     flags               0
8       8     start s             boundary(i)
16      8     end e               boundary(i + 1)
24      8     bitmap start        s + 1 + J
32      8     summary start       bitmap start + M, with M = ceil((e - s) / 32,224)
40      8     data start          summary start + S, with S = ceil(M / 1,007)
```

Decoders recompute every row from `B`, `N` and `J` and reject a
difference. The stored rows make the layout readable without code. All
fields are 64-bit because `M` exceeds 2^32 in groups above about 500 PiB.

### Feature flags

| Set | Bit | Name | Meaning |
| --- | ---: | --- | --- |
| incompat | 0 | `INTEGRITY` | Written extent items carry per-block digests. On by default once INTEGRITY1 passes ([O2](#o2-integrity-default)). Requires `DATA_XXH64` ([A1](#a1-review-follow-up)) |
| incompat | 1 | `XATTR` | Inode attribute forks may be nonzero. Reserved for POSIX2 |
| incompat | 2 | `NOCOW` | Inode flag `NOCOW` is allowed. Reserved, undefined until the owner enables it ([O1](#o1-overwrite-guarantee)) |
| incompat | 3 | `DELTA_LOG` | Byte-range journal items. Reserved, undefined ([D6](#d6-metadata-updates)) |
| incompat | 4 | `DATA_CHECK` | Transactions may commit with their new data in one flush. Replay verifies that data ([data-check commits](#data-check-commits)). Requires `INTEGRITY` |
| incompat | 5 | `DATA_XXH64` | Data digests are XXH64, algorithm 2 at header offset 105. Set exactly when `INTEGRITY` is set. Accepted with [A1](#a1-review-follow-up) on 2026-12-21 |
| ro_compat | 0 | `QUOTA` | Quota tree and nonzero project IDs. Reserved for POSIX2 |

Format 2 defines no compat bits. Compat bits are for hints that older
code can ignore safely. A reader that finds an unknown incompat bit
refuses with the hexadecimal value of the unknown bits. A reader that finds
an unknown ro_compat bit allows inspection, check and read-only mounts.
A header with `DATA_CHECK` but without `INTEGRITY` is refused.

Bit 5 was free: bits 0 to 4 are the only incompat bits defined above, and
no other section reserves bit 5. [O3](#o3-digest-algorithms) allowed a new
algorithm through the byte at offset 105 together with a new incompat bit,
and [A1](#a1-review-follow-up) uses that route. The probe accepts only these
combinations, before it reads any journal block:

| `INTEGRITY` | `DATA_XXH64` | Offset 105 | `DATA_CHECK` | `NOCOW` | Result |
| --- | --- | ---: | --- | --- | --- |
| clear | clear | 0 | clear | clear | No digests. Two-flush order only. Kind-2 images are refused |
| set | set | 2 | clear or set | clear | Digests are XXH64 |
| any other combination | | | | | Refuse, naming the bits and the algorithm byte |

The refusals include algorithm 1, which named the CRC32C digest of the
superseded draft and never shipped, any algorithm above 2, either digest
bit without the other, `DATA_CHECK` without `INTEGRITY`, and `NOCOW` until
the owner defines it. Legacy formats are unchanged.

`mkfs` sets `INTEGRITY`, `DATA_XXH64` and algorithm 2 together by default
once INTEGRITY1 passes, and `--no-integrity` leaves all three clear. `mkfs` sets `DATA_CHECK` when one-flush
commits are the chosen default ([choosing the commit order](#choosing-the-commit-order)),
never without `INTEGRITY`. Changing either bit on an existing volume is
later work.

## Block envelope

Every format-2 metadata block except the volume header starts with this
64-byte envelope.

```text
Offset  Size  Field         Rule
0       8     magic         one of the type magics below
8       8     address       equal to the block read; for a journal image,
                            equal to the home address in the descriptor
16      16    volume ID     equal to the header
32      4     group ID      the group whose range contains the address
36      1     level         0 for leaves and non-tree blocks; 1 ..= 7 for internal nodes
37      1     flags         0
38      2     count         items in the body; at most the type's capacity
40      8     owner         0 for group structures; the inode number for
                            per-inode trees
48      8     generation    1 ..= newest sequence known to the mount
56      8     owner gen     0 for group structures; the inode generation for
                            per-inode trees
64      4028  body          type-specific
4092    4     CRC32C        canonical checksum: C3 for an inode leaf at
                            level 0, C2 for every other block
```

| Magic | Structure | Owner | Level |
| --- | --- | --- | --- |
| `AFS2ANCH` | Group anchor | 0 | 0 |
| `AFS2INOD` | Inode tree node | 0 | 0 ..= 7 |
| `AFS2ORPH` | Orphan tree node | 0 | 0 ..= 7 |
| `AFS2DIRT` | Directory tree node | directory inode | 0 ..= 7 |
| `AFS2EXTT` | File mapping tree node | file inode | 0 ..= 7 |
| `AFS2XATT` | Attribute tree node, reserved for POSIX2 | inode | 0 ..= 7 |
| `AFS2QUOT` | Quota tree node, reserved for POSIX2 | 0 | 0 ..= 7 |
| `AFS2BMAP` | Allocation bitmap | 0 | 0 |
| `AFS2SUMM` | Free summary | 0 | 0 |
| `AFS2JTAL` | Journal tail record | 0 | 0 |
| `AFS2JDSC` | Journal descriptor | 0 | 0 |

A decoder checks the envelope in this order: canonical checksum, magic,
address, volume ID, group, level, flags, count, owner, generation and owner
generation. Magic and level select the checksum's coverage before it is
checked, as [selecting the coverage](#selecting-the-coverage) describes. The
decoder checks the body only after the envelope passes. For an inode leaf,
the body checks include every live record's CRC and the zero rule for
unused slots and padding ([inode leaf checksum](#inode-leaf-checksum)). The
caller states the expected magic, owner, owner generation and level. A
block that is valid but not the expected one is corrupt in that position.
The owner generation lets replay compute a data binding from a mapping leaf
alone ([data-check commits](#data-check-commits)).

Parents do not store child generations or checksums
([D9](#d9-block-envelope-and-parent-pointers)). The envelope detects
misdirected writes, blocks from another volume or group, and torn writes.
It does not detect a lost write of a whole metadata block. FSCK cross-checks
cover that case ([O8](#o8-lost-metadata-writes)).

## Group anchor

The anchor sits at the first block of each group.

```text
Offset  Size  Field               Rule
0       64    envelope            AFS2ANCH, address s, owner 0, level 0, count 0
64      8     inode tree root     inside the dynamic area
72      1     inode root level    0 ..= 7
73      1     orphan root level   0 ..= 7; 0 when the tree is empty
74      1     quota root level    0 unless QUOTA
75      5     reserved            zero
80      8     orphan tree root    0 when empty, else inside the dynamic area
88      8     quota tree root     0 unless QUOTA
96      8     next inode number   2 ..= 2^56; above every inode in the tree
104     8     inodes              exact count of inode records
112     8     directories         exact count of directory inodes
120     8     free blocks         advisory; exact at c when CLEAN is set (T1)
128     8     reserve blocks      withheld from ordinary allocation; < G
136     3956  reserved            zero
4092    4     CRC32C              C2
```

Inode 1 is the root directory of every group. The free block count is
advisory, so that allocations need not log the anchor. A mount sums the
summary blocks instead. That reads `S` blocks per group,
133 blocks for a 16 TiB group.

## Trees

Every tree uses the same internal node and one of three leaf forms.
Leaves have no sibling pointers. A walk only descends, and the level drops by
exactly one per step. A walk therefore cannot loop.

### Internal nodes

```text
Offset         Size   Field    Rule
0              64     envelope level 1 ..= 7; count 1 ..= 251 (root: 2 ..= 251)
64 + 16i       8      key i    strictly increasing
64 + 16i + 8   8      child i  inside the owning group's dynamic area
64 + 16 count  ...    unused   zero
```

Entry `i` covers keys in `[key i, key i+1)`. The last entry covers keys up
to the parent's upper bound. Every key in a child lies inside the range
of the entry that points to it. Non-root nodes are never empty. Two
entries can therefore never reach the same child during a scan: the child
would need keys in two disjoint ranges. A full scan visits each block
once. Its work is bounded by the number of blocks in the tree.

### Fixed-record leaves

Inode and orphan leaves hold records of one size, sorted by key. Unused
record space is zero. Record `i` starts at `64 + i * size`. An inode leaf's
slots end at byte 3904, and an orphan leaf's at byte 4064. The rest of the
body is zero padding. Each inode record carries its own CRC (C4), and the
inode leaf's checksum masks those fields (C3). Orphan leaves use C2
([checksum coverage](#checksum-coverage)).

| Leaf | Record | Capacity | Key |
| --- | ---: | ---: | --- |
| Inode | 256 bytes | 15 | inode number |
| Orphan | 32 bytes | 125 | inode number |

### Slotted leaves

Directory, mapping and attribute leaves hold variable items.

```text
Offset           Size   Field     Rule
0                64     envelope  level 0
64 + 12i         8      key i     strictly increasing
64 + 12i + 8     2      offset i  start of payload i
64 + 12i + 10    2      length i  payload length; type-specific minimum
64 + 12 count    ...    free      zero
...              ...    payloads  packed toward byte 4092
```

Payloads are dense and in reverse slot order. Payload 0 ends at byte 4092.
Payload `i` ends where payload `i - 1` starts. The free gap between the
slot table and the last payload is zero. One linear pass therefore proves
that payloads are disjoint and inside the body. Insertion moves at most
4 KiB within the block.

### Traversal bounds

| Bound | Value | Basis |
| --- | --- | --- |
| Tree height | at most 8 levels | root level is at most 7 |
| Internal fan-out | at most 251 | 4,028-byte body, 16-byte entries |
| Items per slotted leaf | at most 175 | smallest payload 11 bytes plus a 12-byte slot |
| Blocks read per lookup | at most 8 per tree | one per level |
| Entries compared per name lookup | at most 128 | one hash bucket |
| Blocks read per full scan | the tree's block count | disjoint key ranges |
| Mapping leaves visited per query | at most 17 | the first leaf and 16 neighbors ([mapping query](#mapping-query)) |
| Parent walk to the root | at most the anchor's directory count | a longer walk proves a cycle |
| Journal replay | at most J ring blocks, plus J - 2 data blocks with `DATA_CHECK`, per group | ring size; `J * N <= 65,536` per volume |

An inode tree of four full levels holds 237,198,765 inodes
(`15 * 251^3`). Half-full nodes need five levels for 10^8 inodes. These
figures are capacity calculations, not measurements. An insertion that
would need a ninth level fails with `ENOSPC`.

## Inodes

Inode records are 256 bytes. Each record has its own CRC32C so that a
later journal can log single records. The leaf checksum excludes these CRC
fields, so every live record's CRC is checked on its own
([inode leaf checksum](#inode-leaf-checksum)).

```text
Offset  Size  Field                 Rule
0       8     inode number          1 ..= 2^56 - 1; matches leaf order and parent bounds
8       8     inode generation      nonzero
16      2     mode                  file type plus permission bits; see the type table
18      1     data fork format      allowed for the type
19      1     attr fork format      0 unless XATTR
20      4     link count            see the type table
24      4     uid
28      4     gid
32      4     project ID            0 unless QUOTA
36      4     flags                 bits 0-5 defined; bit 6 needs NOCOW; bit 7 needs QUOTA
40      8     size                  see the type table; at most 2^63 - 1
48      8     blocks                4 KiB blocks charged to the inode; at most G
56      8     atime seconds         signed
64      8     mtime seconds         signed
72      8     ctime seconds         signed
80      8     birth time seconds    signed
88      4     atime nanoseconds     < 1,000,000,000
92      4     mtime nanoseconds     < 1,000,000,000
96      4     ctime nanoseconds     < 1,000,000,000
100     4     birth nanoseconds     < 1,000,000,000
104     8     change counter        increments on every change and wraps; NFS change attribute
112     8     type word             directory: parent inode; character or block
                                    device: major u32 at 112, minor u32 at 116;
                                    other types: 0
120     1     attr fork offset a    0 without an attr fork, else 1 ..= 13
121     1     reserved              zero
122     2     data fork bytes used  at most the data fork size
124     2     attr fork bytes used  at most the attr fork size
126     10    reserved              zero
136     112   fork area             data fork [0, 8a), attr fork [8a, 112);
                                    with a = 0 the data fork is all 112 bytes
248     4     reserved              zero
252     4     CRC32C                C4: LE32(CRC32C(record[0, 252))); the leaf
                                    checksum masks this field (C3)
```

Flags bits 0-5 are immutable, append-only, no-dump, no-atime, sync and
directory sync. Bit 6 is `NOCOW` and bit 7 inherits the project ID.

Inode numbers come from the anchor's counter and are never reused. The
inode generation is still stored so that NFS handles stay safe if a later
version reuses numbers. The 2^56 limit leaves 8 bits to encode a group in a
64-bit inode number if a shared namespace is ever approved.

### Types and forks

| Type | Mode bits | Links | Size | Data fork |
| --- | --- | --- | --- | --- |
| Regular | `S_IFREG` | >= 1, or 0 with an orphan record | bytes, <= 2^63 - 1 | empty, extents or tree |
| Directory | `S_IFDIR` | 2 + subdirectories, or 0 with an orphan record | 4096 times tree blocks | empty or tree |
| Symlink | `S_IFLNK` | >= 1, or 0 with an orphan record | target length 1 ..= 4,095 | inline data, or one extent |
| Character device | `S_IFCHR` | >= 1, or 0 with an orphan record | 0 | empty |
| Block device | `S_IFBLK` | >= 1, or 0 with an orphan record | 0 | empty |
| FIFO | `S_IFIFO` | >= 1, or 0 with an orphan record | 0 | empty |
| Socket | `S_IFSOCK` | >= 1, or 0 with an orphan record | 0 | empty |

Permission bits are limited to `0o7777`. Any other file type refuses
the record.

| Data fork format | Value | Contents |
| --- | ---: | --- |
| Empty | 0 | nothing; bytes used is 0 |
| Extents | 1 | at most two mapping items, each an 8-byte key followed by its payload |
| Tree | 2 | root address `u64`, root level `u8`, 7 zero bytes |
| Inline data | 3 | the symlink target; bytes used equals the size |

A symlink target up to the data fork size, 112 bytes without an attr
fork, stays in the inode. A longer target uses one written block at
logical block 0. That block carries a digest when `INTEGRITY` is set.
Linux limits a target to 4,095 bytes.

The kernel accepts device majors below 4,096 and minors below 2^20. A
larger stored value makes that inode fail with an error. It does not
fail the mount.

### Attribute fork reservation

POSIX2 defines the attribute fork. Format 2 reserves:

- attr fork format 1, inline entries of namespace `u8`, name length `u8`,
  value length `u16`, name and value;
- attr fork format 2, a tree root using `AFS2XATT` slotted leaves keyed
  like directory entries;
- value extents with digests for values that do not fit in a leaf;
- limits of 255 bytes per name, 65,536 bytes per value and 1 MiB of names
  and values per inode;
- the quota tree root in the anchor and the project ID in the inode.

POSIX ACLs are stored as `system.posix_acl_*` attributes. Until POSIX2,
the attr fork format and project ID must be zero.

## Directories

Each directory has its own tree of `AFS2DIRT` blocks. An empty directory
has an empty data fork. The parent inode for `..` is in the type word, and
`.` is synthesized. The root directory is its own parent.

### Entry keys

```text
H   = SipHash-2-4(directory hash key, name)       64 bits
key = ((H >> 9) << 7) | c                         c in 0 ..= 127
```

The 55-bit hash selects a bucket of 128 keys. Insertion takes the lowest
free `c` in the bucket. A full bucket fails the insertion with `ENOSPC`.
Lookup scans at most one bucket and compares the stored names. A key is
below 2^62, so `key + 3` is a valid positive 63-bit `readdir` cookie.
Offsets 1 and 2 belong to `.` and `..`. An entry keeps its key for its whole
life, so cookies stay valid across insertions and removals.

The hash key comes from the volume header. Without the key, a local user
cannot predict which names share a bucket. With the key, the worst case is
still 128 name comparisons per lookup.

### Entry payload

```text
Offset  Size  Field        Rule
0       8     inode        1 ..= 2^56 - 1
8       1     type         Linux d_type: 1 FIFO, 2 CHR, 4 DIR, 6 BLK, 8 REG, 10 LNK, 12 SOCK
9       1     name length  1 ..= 255; payload length = 10 + name length
10      L     name         no 0x00 or 0x2f bytes; not "." or ".."
```

A lookup checks that the target's type matches the entry. FSCK and scrub
recompute every key from the name.

## File mappings

Each regular file and long symlink maps logical blocks through inline
extent items or an `AFS2EXTT` tree. Holes have no item. Delayed allocation
exists only in memory.

```text
Offset  Size  Field                   Rule
0       8     physical block          p >= data start; p + n <= group end
8       4     block count n           1 ..= 2^21; 1 ..= 64 for written items with INTEGRITY
12      1     state                   1 written, 2 unwritten
13      1     flags                   0
14      2     reserved                zero
16      8     allocation generation   1 ..= the leaf's generation
24      8     data generation         written: allocation generation ..= the
                                      leaf's generation; unwritten: 0
32      8n    digests                 only for written items with INTEGRITY:
                                      LE64 XXH64 values (C8, A1)
```

The key is the logical block `l`. Items in one leaf satisfy
`l(i) + n(i) <= l(i+1)` and `l + n <= 2^51`. The payload length is
`32 + 8n` for a written item with `INTEGRITY`, otherwise 32. Two adjacent
items merge only when they are contiguous, have the same state and share
both generations.

**Capacity with 8-byte digests.** [A1](#a1-review-follow-up) doubles the
digest from the first draft's `32 + 4n` bytes. Inline, each item also needs
its 8-byte key. A 112-byte data fork therefore holds one item of up to 9
blocks, or two items of up to 4 blocks together; the first draft allowed 18
and 8. A data fork shortened to `8a` bytes by an attribute fork at offset
`a` holds one item of up to `a - 5` blocks, or two items of up to `a - 10`
blocks together. A file that needs more moves to a tree. In a slotted leaf
a 64-block item takes 556 bytes with its 12-byte slot, so seven fit in the
4,028-byte body instead of 13. They use 3,892 bytes. The remaining 136
bytes hold one more item of up to 11 blocks, 132 bytes, so the densest leaf
of written items uses 4,024 of the 4,028 body bytes and maps 459 blocks.
Splitting an item adds 44 bytes, a payload header and a slot, whatever the
digest size. An item's logical cost is its payload and slot, `44 + 8n`
bytes. The space a leaf allocates is the whole 4 KiB block, shared by the
blocks its items map ([space accounting](#space-accounting)). These are
calculations.

The allocation generation is the sequence of the transaction that
allocated the blocks. The data generation is the sequence of the
transaction that last wrote them. A write into a hole and a copy-on-write
overwrite set both to that transaction. Converting unwritten blocks sets
the data generation and keeps the allocation generation. A split keeps
both values in each part. A write into part of an item splits it, so the
data generation covers only the blocks written. Writers set the data
generation in both commit orders. Replay uses it only for
[data-check commits](#data-check-commits).

Items may lie beyond the file size. Reads stop at the size.
Preallocation beyond the end is unwritten. A truncate frees whole blocks
past the new size. Extending a file over a partial tail block first
rewrites that block with zeros past the old size.

### Mapping query

```text
map(inode, byte offset, length, intent) ->
    kind     Data | Unwritten | Hole | Eof    (Delalloc in memory only)
    offset   start of the returned range, at or below the requested offset
    length   bytes up to the first gap, state change, end of file or leaf limit
    physical first device block for Data and Unwritten
    sequence the inode's mapping sequence number
```

One answer spans adjacent items that are contiguous both logically and
physically and share a state. It stops only at a gap, logical or physical,
at a state change or at the end of file. Item boundaries do not stop it,
so the 64-block limit on items with digests does not cap a mapping at
256 KiB. Digests stay per item, and the read path checks each block against
its own item. To bound the work done under the mapping lock, a query
visits at most 16 leaves after the first. It then returns what it has, and
the caller asks again from there. The limit counts leaves, 17 in all. It is
not a byte cap. Seventeen leaves of seven 64-block items map 7,616 blocks,
so such an answer can reach 29.75 MiB. Seventeen of the densest leaves map
7,803 blocks, about 30.48 MiB. Leaves with fewer or smaller items reach
less. With 4-byte digests the first example was 55.25 MiB, from 13 items of
300 bytes per leaf. These are calculations. A caller may trim the answer to
its own range.

Under FUSEIOMAP1, each new mapping is a round trip from the kernel to the
server. A query that stopped at item boundaries would cost one round trip
per 256 KiB of a file with digests.

The intent is read, write, zero or report. A write intent may reserve
delayed allocation or unwritten blocks. Each mapping change, including an
in-memory reservation, increments the sequence while holding the inode's
mapping lock. A caller that caches a mapping revalidates it against the
sequence, as iomap does with its validity cookie. The sequence is volatile.
The server keeps an inode until the kernel forgets it, so the sequence
never restarts while a mapping could be cached
([D12](#d12-mapping-sequence)).

## Free space

Each group has an allocation bitmap with one bit per group block. Bit
`i` of bitmap block `k` covers group block `k * 32,224 + i`. A set bit
means allocated. The bits for the anchor, journal, bitmap and summary are
set. Bits past the group end are set. Each bitmap block carries the
envelope with count 0.

```text
Summary entry i (4 bytes, 1,007 per block)
Offset  Size  Field                Rule
0       2     free blocks          <= 32,224; recomputed from bitmap block i
2       2     longest free run     <= free blocks
```

**Envelope count (S1, confirmed 2026-12-22).** A summary block's count is
the exact number of bitmap blocks it covers. For the zero-based summary
block `j` of a group with `M` bitmap blocks:

```text
S = ceil(M / 1,007)                 summary blocks in the group
j < S                               checked first
count = min(1,007, M - 1,007 * j)
```

The index check comes first, so the subtraction never goes below zero. Any
other count is refused, and every byte from `64 + 4 * count` to the checksum
is zero. The count comes from the geometry and is not a choice of the
writer. The bitmap envelope keeps count 0.

| `M` | Counts of the summary blocks |
| --- | --- |
| 1 | 1 |
| 1,006 | 1,006 |
| 1,007 | 1,007 |
| 1,008 | 1,007 and 1 |
| 2,014 | 1,007 and 1,007 |
| 2,015 | 1,007, 1,007 and 1 |

Summary blocks are derived data and are never logged. A checkpoint
writes them with the homes. Replay recomputes the entries of every bitmap
block it installs. An allocation reads the summary, then one bitmap block.

**Repair (decided 2026-12-22).** Online checking is read-only. A summary
entry that disagrees with its bitmap block is reported with zero writes and
zero flushes, and never decides whether space is free. A checkpoint or replay
refreshes the entries of the bitmap blocks that it installs, and no others in
a valid summary block. Explicit repair of the untouched entries belongs to
the offline [FSCK](#fsck-and-repair), with a preview by default and an
explicit apply ([details](format2-trees.md#summary-damage)).

The anchor's reserve is withheld from ordinary allocation. It guarantees
space for COW overwrites in flight, tree growth and deletion. The default is
1/128 of the group, between 512 and 262,144 blocks, and at most half of the
dynamic area. This value is an estimate, based on two maximal write chunks
per CPU plus a full set of tree splits. META2 must tune it.

## Orphans

The orphan tree tracks inodes that need further work after a commit.

```text
Offset  Size  Field     Rule
0       8     inode     key; an inode record exists
8       1     kind      1 unlinked, 2 truncate, 3 both
9       7     reserved  zero
16      8     cursor    first logical block still to free; 0 if only unlinked
24      8     reserved  zero
```

A record is required when the link count reaches 0 while the file is
open, and for every truncate that spans more than one transaction.
[META2c.4](format2-orphans.md#on-disk-and-in-memory) also writes one for a closed file
that still holds blocks when its last name goes, so that an inode with link count 0
always has a record.
`O_TMPFILE` inodes start as orphans. A writable mount reclaims orphans after
replay in bounded background transactions. A read-only mount leaves them
in place and reports them.

## Journal version 5

Each group has its own journal. Blocks `s+1` and `s+2` hold tail records A and
B. Blocks `s+J-1` and `s+J` hold their mirrors, away from the primaries. The
ring holds transactions in the `R = J - 4` positions `s+3` to `s+J-2`, and
positions wrap. The mirrors and the shorter ring were decided on 2026-12-25
([Q6 and Q7](q6-q7-outcome.md)). The format is provisional and no public
`mkfs` writes it, so the header and journal versions did not change. A
transaction is one descriptor followed by `n` images in consecutive ring
positions.

### Tail record

```text
Offset  Size  Field              Rule
0       64    envelope           AFS2JTAL; the block's own address: s+1 or
                                 s+J-1 for A, s+2 or s+J for B;
                                 generation = checkpoint sequence c
64      8     publication count  k >= 1; A holds even k, B holds odd k
72      8     next position      ring position of descriptor c + 1
80      4     chain              C5: checksum of descriptor c; 0 when c = 1
84      4     flags              bit 0 clean, under the T1 rules below;
                                 all other bits reserved
88      8     epoch e            0 at format; only a final recovery tail
                                 advances it, by exactly 1
96      8     install floor a    0: no installation pending; otherwise
                                 c < a <= c + floor(R / 2)
104     3988  reserved           zero
4092    4     CRC32C             C2
```

The epoch and the install floor are `LE64` values in bytes that were
reserved before the [decisions of 2026-12-21](#a1-decisions). A tail with
both at zero has the same bytes as before, so the
[existing fixtures](format1-crc.md#fixtures) keep their values. C2 covers
both fields, as it covers every byte before the checksum. A floor above the
bound cannot be valid: every transaction takes at least two ring blocks.

A decoder tests a nonzero floor as `a > c` and
`a - c <= floor(R / 2)`. It never computes `c` plus the bound, which can
exceed `2^64 - 1` while the floor itself is valid. With `J = 1,024` and
`c = 2^64 - 101`, the floor `2^64 - 51` is valid. When `c` is `2^64 - 1`, no
nonzero floor is valid.

**Publications.** Every tail write is a publication. It takes `k + 1`, where
`k` is the selected tail's count, and goes to the slot whose parity `k + 1`
names, as two copies in the same flush: the primary and its mirror. The copies
differ only in the envelope address and C2. That slot never holds the selected
tail. Each publication is flushed before the next one starts. There are three
kinds:

| Kind | Written by | `c`, next position, chain | Epoch | Floor |
| --- | --- | --- | --- | --- |
| Floor record | A checkpoint or recovery, before its first home write | Unchanged from the selected tail | Unchanged | The newest sequence it will install |
| Checkpoint tail | A checkpoint, after its homes are durable | The newest installed transaction | Unchanged | 0 |
| Final recovery tail | Every writable recovery, last | The newest accepted transaction, or unchanged | `e + 1` | 0 |

Format writes B with `k = 1`, `c = 1`, next position `s + 3`, chain 0, epoch
0, floor 0 and flags 0 as both copies, and zeroes both blocks of A. All
transactions up to `c` are installed at their homes. The parity of the
sequence `c` cannot select the slot: a floor record keeps `c`, and two
checkpoints in a row may both end on an even sequence. Only `k` selects.

#### The clean flag

**T1, confirmed 2026-12-22.** Bit 0 of the flags, CLEAN, describes the
checkpointed homes at `c`. A set bit asserts that the summaries and the
anchor's free count are durable and exact for the state installed through
`c`. A clear bit gives no assurance. Neither value shows that the tail is
fresh, that the ring is empty or that the last shutdown was clean, and
neither lets a writable open skip recovery.

| Publication | CLEAN |
| --- | --- |
| Format | 0 |
| Floor record, including a raised floor | 0, whatever the selected tail holds |
| Checkpoint tail that completes an installation at the same epoch | 0 or 1 |
| Final recovery tail, with or without installation | 0, whatever the selected tail holds |

- A writer may set the bit only after the exact summary and anchor values
  for `c` are durable. Without that evidence it writes 0.
- A codec checks only which tails and publications may carry the bit. The
  writer's proof belongs to META2b.
- The bit causes no transition of its own, no extra publication and no extra
  flush. The rules for `k`, the epoch, the chain and the floor do not change.
- A later commit leaves the tail as it is. The bit keeps describing the
  homes at `c`, and the ring then holds newer transactions.
- **Local condition.** CLEAN set implies floor 0 and `c > 1`. The checkpoint
  that may set it clears a floor `a`, so its `c` is `a`, and `a` is above an
  older `c >= 1`.
- **Clean contradiction.** A slot that passes every other check and breaks
  this condition contradicts itself, either because its floor is active or
  because no checkpoint has completed at `c = 1`. Replay refuses, even if the
  other slot is blank, invalid or valid, and even if this slot is the stale
  one. It does not treat the slot as missing, because that could expose an
  older tail. A slot that also fails another check is invalid as before.
- **Limits.** The condition is necessary, not sufficient. The pair rules still
  refuse a final recovery tail with CLEAN set at any `c`. A sole tail with
  `c > 1`, floor 0 and CLEAN set stays a valid candidate, because nothing
  shows which publication wrote it.

#### Selecting a tail

Replay reads all four tail blocks. Each is in one of four states:

| State | Test | Treatment |
| --- | --- | --- |
| Blank | All 4,096 bytes are zero | Absent |
| Invalid | Not blank, and fails C2, the envelope, the parity of `k`, a reserved byte or the floor bound | Absent and reported |
| Clean contradiction (T1) | Passes every other check, with CLEAN set and either a nonzero floor or `c = 1` | Replay refuses, whatever the other blocks hold |
| Valid | Passes every check | Candidate |

- **A clean contradiction in any block.** Replay refuses before it applies any
  row below ([the clean flag](#the-clean-flag)).
- **No valid block.** If all four are blank the group is not formatted.
  Otherwise replay refuses.
- **Selection.** The largest `k` of the valid blocks is selected. Two valid
  copies of that `k` must hold the same logical fields. So must two valid
  copies of `k - 1`. The comparison leaves out the address and C2. Copies
  that differ refuse.
- **Predecessor.** A valid `k - 1` and the selected tail must be one of the
  [adjacent publications](#adjacent-publications). Any other pair is
  contradictory, and replay refuses.
- **Without a predecessor.** The selected tail is used alone. This is the
  state after format, after a torn publication and after a lost older block.
- **Older copies.** A valid copy below `k - 1` is ignored. A lost write can
  leave one, and the next publication of its parity replaces it.
- **Tail repair.** A copy of the selected tail that is blank, invalid or
  older is lost. A writable recovery restores it
  ([step 9](#commit-and-selection)). A read-only check reports it.
- **Exhausted.** Neither `k` nor the epoch wraps. Phase 1 knows how many
  publications recovery needs: two with a floor record and a final tail,
  one otherwise. The tail repair is no publication. A writable recovery whose
  publications would need `k` or the epoch above `2^64 - 1` refuses after
  phase 1 and before the fence, writes nothing and names the field. A
  read-only check proceeds and reports it. A writer that cannot complete a
  checkpoint, which needs two publications, stops committing and reports it.

A refusal here writes nothing. The [vectors](format1-crc.md#epoch-and-install-floor-vectors)
give valid and contradictory pairs.

#### Adjacent publications

Valid publications `k` and `k - 1` are acceptable only if the selected slot
`N`, with count `k`, is the next publication after the stale slot `S`, with
count `k - 1`, in the protocol. Three transitions exist. Each lists every
field that changes, and every other field is equal, except CLEAN. Under T1,
`N` has CLEAN clear in every row but one: a completion at the same epoch may
carry 0 or 1 ([the clean flag](#the-clean-flag)). `S` may hold either value
where its floor is 0 and its `c` is above 1.

| Transition | `S` | `N` | Relation | Written by |
| --- | --- | --- | --- | --- |
| Floor record | any, floor `f >= 0` | floor `a > f` | `c`, next position, chain and epoch equal `S`'s | A checkpoint or an installing recovery, before its first home write |
| Completion of an installation | a floor record, floor `a` | floor 0 | `c = a`. The epoch equals `S`'s for a checkpoint tail, or exceeds it by 1 for a final recovery tail. The next position and chain follow descriptor `a` | A checkpoint after its homes are durable; an installing recovery |
| Recovery without installation | floor 0 | floor 0 | `c`, next position and chain equal `S`'s. The epoch exceeds `S`'s by exactly 1 | A recovery that accepts nothing new, with or without a discard |

Every other pair is contradictory and replay refuses. The rejected cases
include:

- two zero floors with an advancing `c`. A same-epoch advance of `c` goes
  through a floor record, so this pair skips F1. The Discard tail in B
  (`k = 3`, `c = 5`, epoch 1) with the Recovery tail in A (`k = 4`, `c = 6`,
  epoch 1) is such a pair ([vectors](format1-crc.md#epoch-and-install-floor-vectors));
- two zero floors with an equal `c` and an unchanged epoch, or an epoch
  advanced by more than 1;
- a floor record that changes `c`, the next position, the chain or the
  epoch, or whose floor does not exceed the stale floor;
- a floor-clearing slot with `c` other than `a`, or an epoch advanced by
  more than 1;
- a final recovery tail with CLEAN set. A floor record, or a tail with
  `c = 1`, that has CLEAN set never reaches the pair rules (T1).

**Clearing a floor.** The floor `a` is the newest sequence the installation
will reach, and the tail that clears it names the newest installed
sequence, so `c = a`. A smaller `c` would clear the protection before the
covered transactions are named installed. A larger `c` would name a
transaction that no floor record covered, which the protocol raises the
floor for first. Replay never needs `c` above `a` to accept a floor: it
accepts every transaction through `a`.

**What two tails can show.** The transition table needs only the two
slots, so a decoder checks it without reading the ring: the parity and
adjacency of `k`, the three transitions, equal fields, `c = a`, the
epoch step and the floor bound. It establishes that the transition between the two logical states is
permitted, and nothing about the ring. Physical slot addresses, `k` and the
checksums follow their own rules. The ring never has to reconstruct
descriptor `c`: its position may already have been reused
([predecessor chain](#predecessor-chain)), and the selected tail's chain
anchors descriptor `c + 1`. What the ring must show is narrower:

- the live prefix, the descriptors from `c + 1` on, validates under the
  [decision table](#decision-for-a-transaction);
- any active floor is honoured: every transaction through `a` is present
  and its images pass, or the recovery refuses.

A descriptor of a later epoch can contradict a candidate pair, under the
stated assumptions, and the recovery then refuses. The absence of
contradicting evidence cannot show that the pair is the latest durable
state.

**Consistency is not freshness.** A pair that passes is consistent. Neither
slot shows that no newer slot existed. The tail-fallback design test ([T3 and
T3b](format1-model.md#decided-rules-2026-12-21)) reverts the newest slot to a
consistent older one with the bytes of an acknowledged transaction. Two copies
close that case for one lost block ([tail fallback](#tail-fallback)).

**Reachable histories.** From format, the slots hold these publications.
Block addresses and counts follow the rules above, with `s` the group's
first block:

Each row writes both copies.

| Step | Slot | `k` | `c` | Next | Chain | Epoch | Floor |
| --- | --- | ---: | ---: | --- | --- | ---: | ---: |
| Format | B | 1 | 1 | `s + 3` | 0 | 0 | 0 |
| First writable open: nothing to accept, fence, final recovery tail | A | 2 | 1 | `s + 3` | 0 | 1 | 0 |
| Commit sequence 2 at `s + 3` with two images, flushed and acknowledged | none | | | | | | |
| Checkpoint through 2: floor record, before any home | B | 3 | 1 | `s + 3` | 0 | 1 | 2 |
| Homes through 2, flushed | none | | | | | | |
| Checkpoint tail | A | 4 | 2 | `s + 6` | C2 of descriptor 2 | 1 | 0 |
| Crash after commit 3. Recovery installs it: floor record | B | 5 | 2 | `s + 6` | C2 of descriptor 2 | 1 | 3 |
| Recovery tail, after the homes | A | 6 | 3 | `s + 9` | C2 of descriptor 3 | 2 | 0 |

Each adjacent pair in the table is one of the three transitions. The
fixtures in the [vectors](format1-crc.md#epoch-and-install-floor-vectors)
are isolated arithmetic. A tail with `k = 2` and `c = 5` is not
reachable from format, because the second publication has `c = 1`.

### Descriptor

```text
Offset    Size  Field       Rule
0         64    envelope    AFS2JDSC; address = ring position;
                            generation = transaction sequence; count n = 1 ..= 250
64        4     chain       C5: checksum of descriptor t - 1; for the first
                            descriptor after the tail, the tail's chain
68        2     flags       bit 0 data check, only with DATA_CHECK; other bits zero
70        2     data count  with bit 0: 1 ..= 256 data blocks to verify; else 0
72        8     epoch       the epoch of the tail that admitted the writer
80 + 16i  8     home i      anchor, bitmap or dynamic area; unique in the transaction
88 + 16i  4     image CRC   kind 1: the image's canonical checksum (C6);
                            kind 2: CRC32C of image [0, 4096) (C7)
92 + 16i  1     kind        1 metadata image, 2 data image
93 + 16i  3     reserved    zero
4092      4     CRC32C      C2
```

The epoch takes bytes that were reserved, so a descriptor with epoch 0 has
the same bytes as before, and C2 covers it. The writer stamps every
descriptor with the epoch of the final recovery tail that admitted it.
Checkpoints keep the epoch, so the writer's descriptors share one epoch
until the next writable recovery
([discarded history](#discarded-history)).

A metadata image passes the [image check](#journal-checksums) first: its
recomputed canonical checksum equals both its stored checksum and the
entry. It must also pass the envelope check. Its address must equal the
home and its generation must equal the transaction sequence. Its group
must be this group and its magic must be a loggable type: anchor, bitmap
or tree node. Its body must pass the checks of its type, including every
record CRC and the zero rule in an inode leaf. A data image has no
envelope. Its entry covers all 4,096 bytes (C7), and its digest is in an
extent item logged in the same transaction. Kind 2 exists only for the
hybrid policy in [O1](#o1-overwrite-guarantee). Under
[A1](#a1-review-follow-up) it requires `INTEGRITY`, and the transaction must
log exactly one written item block that maps the image's home and names the
transaction as its data generation. Replay verifies that item's XXH64
digest against the image whether or not `DATA_CHECK` is set. A descriptor
that passes C2 and carries kind 2 without `INTEGRITY`, or without exactly
one such item in images that pass their checks, contradicts its own
transaction, so replay refuses.

**Order of evaluation for a hybrid transaction.** The checks run in two
steps, and the [decision table](#decision-for-a-transaction) applies to each.

The outcome never depends on the order of the entries in the descriptor or
of the items in a leaf.

1. **Every image first.** A kind-1 image passes C6, the envelope and its
   body. A kind-2 image passes C7. A failure, including a kind-2 image that
   is missing, torn or stale because the commit did not complete, is an
   *image failure*. The table judges it by whether `t` is covered, followed
   or newest.
2. **Only when every image passed, the binding.** `INTEGRITY` must be set,
   exactly one written item must name the image's home and the transaction
   as its data generation, and the item's XXH64 digest must match the image
   (C8, mandatory with or without `DATA_CHECK`). A digest mismatch is an
   image failure like step 1. Missing or duplicate items in a *complete*
   validated set contradict the transaction's own binding, and every
   column of the table refuses.

   A checker therefore compares the digest of *every* kind-2 image that has
   exactly one item before it reports a contradiction. A failed C8 anywhere
   in the set is an image failure and outranks a missing or duplicate item of
   another image, as the rows of the decision table already order them. An
   image without exactly one item has no digest to compare. It is never
   reported as verified.

A torn newest image set therefore is not a contradiction. A descriptor may
persist while its matching mapping image does not, and the mapping image
then fails or is missing in step 1: a newest, unfollowed, uncovered `t` is
discarded, a followed or covered one refuses as an image failure. A
contradiction needs a complete set whose images all pass and which still
disagrees with its binding, a writer fault or damage after the flush. C8
verification stays mandatory in the same transaction. Replay never skips it
because C7 passed.

### Predecessor chain

The chain links each descriptor to the one before it. Replay uses it to
tell a successor from a block left by an earlier lap of the ring or by an
abandoned history.

- **Value.** The chain of descriptor `t` is the C2 checksum of descriptor
  `t - 1`: the CRC32C of its bytes `[0, 4092)`, as verified when that
  descriptor was written or read (C5). It is never the CRC32C of a whole descriptor,
  which is `0x48674bc7` for every sealed descriptor.
- **Tail.** A tail record with checkpoint sequence `c` stores the checksum
  of descriptor `c`. The first descriptor after the tail, sequence `c + 1`,
  stores the same value. Replay compares that descriptor with the tail's
  chain and never rereads descriptor `c`, whose ring position may already
  hold newer blocks. Format writes `c = 1` with chain 0, so the first
  descriptor, sequence 2, stores 0.
- **Positions.** Let `R = J - 4` and `r = address - (s + 3)`. A descriptor
  at index `r` with `n` images keeps image `i` at index `(r + 1 + i) mod R`.
  The next descriptor is at index `(r + 1 + n) mod R`. The tail's next
  position is the expected position of descriptor `c + 1`. For example,
  with `s = 2` and `J = 1024`, a descriptor at block 1023 with two images
  keeps them at blocks 1024 and 5, and the next descriptor is at block 6.
- **Valid successor.** A block is a valid successor of descriptor `t` when
  it passes C2 and the descriptor's envelope and body checks, was read at
  the expected position after `t` and holds that address, names this volume
  and group, carries the selected tail's epoch and sequence `t + 1`, and
  stores `t`'s verified checksum as its chain. For the first descriptor
  after the tail, the tail supplies the expected position, the sequence `c
  + 1` and the chain. The test does not include the successor's images.
- **Ring reuse.** Positions before the tail's next position may hold blocks
  from earlier laps. Replay reads forward from the tail. It takes each
  expected chain from the tail or from the descriptor it verified just
  before. A descriptor from an earlier lap carries a smaller sequence or an
  earlier epoch and ends the scan. So does a descriptor from an abandoned
  history, left behind when an earlier replay stopped before it: the final
  recovery tail of that replay advanced the epoch.
- **Writer.** The writer keeps the checksum of its newest descriptor in
  memory for the next chain. A checkpoint through sequence `c` writes
  descriptor `c`'s checksum into the tail. The tail that replay writes
  stores the checksum of the newest accepted descriptor. If replay accepts
  none, the chain stays the tail's chain.

**Chain conflict.** The first correction treated a descriptor at the
expected position with sequence `t + 1` but another chain like any failing
descriptor: replay stopped there and counted `t` as the newest. Decided
2026-12-21 ([A1 decisions](#a1-decisions)): such a block is a chain
conflict when it carries the current epoch. It passes C2 and the
descriptor's envelope and body checks, names this volume and group, holds
the expected address and carries the selected tail's epoch and the expected
sequence, but stores another chain. Replay then returns a typed chain
conflict and refuses the group. The report names the position, the
sequence, the expected chain and the stored chain. A block with an earlier
epoch is retired history, and one with a later epoch refuses as a future
epoch.

**Qualification for hybrid images (open, [Q6/Q7](#open-review-items)).** The
rows below and the chain-conflict rule assume that a block which carries a
valid descriptor's fields at the expected position is a descriptor or a
damaged ring. A kind-2 hybrid image is file content, 4,096 bytes without an
envelope, and the position can hold such an image from an earlier lap.
Variable-length transactions can bring the cursor back to a position that
still holds one ([raw images at the expected cursor](#raw-hybrid-images-at-the-expected-cursor)).
The fixed-stride layout never leaves a hybrid image at the cursor, so it
does not reach this case. Wherever the text below says that such evidence
means damage, read: *means damage when the position cannot hold file
content*. The typed response stays reserved for genuine chain conflicts.

- Replay checks the position after each descriptor before it decides that
  the descriptor is the newest, and before it installs anything. The whole
  classification ends before recovery's first write
  ([commit and selection](#commit-and-selection)). The same
  rule applies to the first descriptor after the tail, whose expected chain
  is the tail's, and across a ring wrap.
- The conflicting descriptor proves neither that its predecessor was
  followed nor that the ring may safely end there. Replay therefore neither
  installs nor discards on its evidence.
- On refusal, replay, `check` and `repair` write nothing and issue no
  flush. Repeated checks and writable reopens read the same bytes and report
  the same conflict. One caveat: after a kernel crash, a refusal leaves
  unflushed writes in the device cache. If power is then lost, the next
  check can read older bytes and classify them differently.

Other blocks at the expected position keep their own rules:

| Block at the expected position | Outcome |
| --- | --- |
| Zero, an empty slot | End of the ring. The previous descriptor is the newest |
| Fails C2 or the envelope check, a recognizable incomplete end | End of the ring |
| Passes C2 and the whole descriptor envelope, and fails a check of the body (META2a D1) | Refuse: [invalid body](#sealed-descriptor-with-an-invalid-body) |
| Valid descriptor from an earlier epoch | End of the ring: retired history or an earlier lap |
| Valid descriptor from a later epoch | Refuse: future epoch. A newer tail existed and is gone, or the ring was altered. With hybrid images a raw image may resemble it ([qualification](#predecessor-chain)) |
| Valid current-epoch descriptor with a smaller sequence, an earlier lap | End of the ring |
| Valid current-epoch descriptor with a larger sequence | Refuse: larger sequence, decided 2026-12-25. It never occurs without a fault ([gap evidence](#gap-evidence)) |
| Read I/O error | Recovery stops with a typed I/O error, writes nothing and may be retried. It is neither an end of the ring nor a failed check |
| Valid successor whose own images or data later fail | It still proves that its predecessor was followed. The successor is then judged independently under the [decision table](#decision-for-a-transaction): by its own coverage, successor and evidence, and not by the outcome of its predecessor. Example: `t` and `t + 1` are durable, the floor covers `t + 1`, and only `t + 1`'s external `DATA_CHECK` data is damaged. Then `t + 1` installs with the affected reads returning `EIO`. A failed journal image of `t + 1` refuses. If `t + 2` follows `t + 1`, external damage to `t + 1` still installs it with `EIO` |
| Current-epoch chain conflict | Refuse |
| Valid successor that needs more ring positions than are left | *Confirmed by the owner on 2026-12-22:* refuse, [ring overlap](#descriptor-past-the-free-ring) |

The table applies at a valid ring position. A cursor outside `[s + 3, s + J -
1)`, the `R = J - 4` ring positions, or outside the group is an error of the
caller. It is reported as such before the block is judged, even when the block
is zero. With `s = 2` and `J = 1024` the valid positions are 5 to 1024. The
mirrors at 1025 and 1026, the bitmap at 1027 and the summary at 1028 are
outside. A covered gap keeps its own rule: a scan that ends before the floor
refuses ([decision table](#decision-for-a-transaction)).

#### Sealed descriptor with an invalid body

**META2a D1, confirmed 2026-12-22.** This is a codec rule and unrelated to
the decision [D1](#d1-inode-storage) on inode storage. It covers a
metadata-only journal. A
block at the expected position may pass C2 and every envelope check for a
descriptor there, and still fail a check of its
[body](#descriptor): an unknown kind, a duplicate or prohibited home, an
invalid flag or data count, or a nonzero reserved byte. Replay refuses the
group. The refusal is typed and keeps the position, the failing field, the
entry index when there is one and the underlying error.

- Such a block is not a valid successor. It is no evidence that its
  predecessor was followed, and it permits no discard, no installation and no
  scan past it.
- Its epoch, sequence and chain are not compared with the expected values.
  The sequence is the envelope's generation, and the epoch and chain are body
  fields, but all three comparisons wait for a valid body. A valid descriptor of an earlier epoch still retires.
- The refusal writes nothing and flushes nothing, like the other refusals of
  phase 1.
- It is distinct from a chain conflict, a future epoch, an incomplete end and
  a read I/O error.
- A zero block, a failed C2 and a failed envelope keep their rows above.

The rule assumes that a torn descriptor is recognizable: a write that did not
complete fails C2, except for a chance match. A sealed block with an invalid
body then points to a writer fault, damage that
kept the checksum valid, or modification. A matching CRC alone does not
prove where the bytes came from, so the refusal names the evidence and not a
cause.

The rule has no authority over raw hybrid data at the cursor, which the next
section leaves open. Hybrid stays disabled.

#### Descriptor past the free ring

*Confirmed by the owner on 2026-12-22 for provisional format 2, as reviewed
in PR #44 at `6ebd213`. The example follows the ring of 2026-12-25.* Let
`R = J - 4`. Let `U` be the forward offset, in ring
positions, from the selected tail's next position to the descriptor under
check, before any reduction modulo `R`. A descriptor with `n` entries there
needs `1 + n` positions, and `R - U` are left. A block that passed every
rule above, up to epoch, sequence and chain, may still have
`1 + n > R - U`. Its last images would then lie on blocks of the
transactions before it.

`U` is the sum of the declared spans before the descriptor, `1 + n` for
each. It is not the number of blocks that were read. It is also not the
space of the accepted transactions alone: when replay looks ahead, `U`
includes the full span of the transaction still under judgement, even if
one of its images failed. Example with `R = 508`: two transactions of 250
images follow the tail, and an uncovered image of the second one failed.
Only the first is accepted, but the block after the second lies at
`U = 502`. A successor with 6 images needs 7 positions and has 6. Counting
the accepted prefix alone would leave 257 and miss the contradiction.

- The group refuses before the fence, with zero writes and zero flushes. The
  typed refusal names the position, the sequence and the required and
  remaining positions.
- The descriptor itself is read. The check comes before any memory is
  charged for its transaction and before any of its images or data is read.
  Once a scan reaches this descriptor, the result does not depend on the
  memory budget or on whether images are retained. A budget too small for
  an earlier transaction still ends the scan before that.
- It is never read as a failed image, a gap or an end of the ring. A discard
  is not allowed, and the scan does not go past it. Like the other refusals
  of the block after a transaction, it also outranks an uncovered image
  failure of that transaction. A covered image failure refuses before replay
  looks ahead and keeps its own refusal.
- `1 + n = R - U` fills the ring exactly and is valid. At `U = R` no
  position is left, and replay reads no block there.

The writer checks the space before every commit, so an ordinary crash
cannot leave such a descriptor. The rule reads only the count, so the
layout does not change.

#### Raw hybrid images at the expected cursor

*Open. A requirement before hybrid is enabled. It also covers
[gap evidence](#gap-evidence), which file content could imitate at any ring
position. The example uses the ring length of before 2026-12-25.* The
[model note](format1-model.md#hybrid-ring-wrap)
tests this abstractly. In a ring of 510 blocks, a 3-block transaction
leaves a raw kind-2 image at index 2. Then 253 two-block transactions and
one three-block transaction advance the cursor by 509 blocks and bring it
to index 2 again, with checkpoints along the way and the epoch unchanged.
At that position the ring still holds the first transaction's raw image,
and replay reads it as the expected descriptor.

No current rule excludes this. C2 rejects a raw image except by chance, so
the usual result is "fails C2, end of the ring", which is correct. File
content is not under the filesystem's control, though. Content that
passes C2 and carries a valid-looking descriptor header, with an earlier,
current or later epoch, a larger or smaller sequence or a conflicting chain,
would take the same rows as a descriptor and could cause a chain conflict,
a future-epoch refusal or an end that discards history. Whether an
unprivileged writer can steer the cursor and the content to that point is
not evaluated here. The requirement before enabling hybrid: either a rule
that excludes raw images at positions the cursor can reach, such as a layout
that keeps hybrid images apart from descriptor positions, or a proof that
none of the rows above can be reached by file content. Until then, the claim
that this evidence implies damage holds for metadata-only journals and is
not claimed for hybrid. The typed chain-conflict response stays reserved
for genuine chain conflicts.

**Abandoned history.** With honest flushes, abandoned history is at most
the one transaction that replay discarded as the newest. The writer issues
descriptor `t + 2` only after the flush of `t + 1` returns, so nothing valid
lies beyond a transaction that replay may discard. That discarded
descriptor carries the next sequence and the tail's chain. The final
recovery tail retires it by advancing the epoch
([discarded history](#discarded-history)). A chain conflict
therefore needs damage after a flush, a device that broke its flush
promise, a writer fault or deliberate modification. With hybrid images,
file content at a reused position may also look like one, so the claim
holds for the fixed-stride layout and is open for hybrid
([qualification](#predecessor-chain)). The
[restart model](format1-model.md) found no conflict without damage, and
found conflicts after one damaged or lost descriptor. The cost of refusing
is availability: the group cannot be mounted writable or repaired
automatically, and its transactions after the tail, possibly acknowledged,
stay inaccessible until an offline salvage, which is later work.

### Commit and selection

A transaction is committed when its descriptor and all images are
durable, and for a data-check transaction its new data blocks too. The
writer issues them together and then flushes once. It writes the next
transaction only after that flush returns.

Every writable open of a group runs recovery, whether or not the group was
unmounted cleanly. Recovery decides first and writes afterwards. A
read-only check, the repair preview and FSCK run only the first phase.

**Phase 1, classification.** It reads and never writes.

1. Select the tail ([selecting a tail](#selecting-a-tail)).
2. From the next position, read descriptors in order and classify the
   block at each expected position ([predecessor chain](#predecessor-chain)),
   by its envelope and body, then epoch, then sequence and chain. Each
   accepted descriptor is a valid successor of the previous one, or of the tail for the first. Every
   image must pass its [image check](#journal-checksums) and its own
   checks. For a data-check transaction, verify its new data blocks
   ([data-check commits](#data-check-commits)).
3. Check every image of a transaction with a valid descriptor before any
   data block or binding. A failed image is judged by the
   [decision table](#decision-for-a-transaction): discard if the
   transaction is newest, unfollowed and uncovered, refuse otherwise.
4. Only when every image passed, check the hybrid binding and then the new
   data blocks of a data-check transaction. A failed external data block is
   judged by the same table: install with the damaged blocks reported if
   the transaction is followed or covered, discard it otherwise.
5. Stop after `R` ring blocks in any case. Refuse if the data counts of
   the transactions read so far exceed `J - 2`. Refuse on a chain conflict,
   a larger sequence of the current epoch, a descriptor from a later epoch or
   a sealed descriptor with an
   [invalid body](#sealed-descriptor-with-an-invalid-body).
6. If the selected tail has floor `a`, the accepted transactions must reach
   `a`. A scan that ends before `a` refuses: covered history is missing.
7. Inspect every ring position that the accepted prefix does not own and that
   the scan has not read. Refuse on [gap evidence](#gap-evidence).

#### Gap evidence

**Decided 2026-12-25 ([Q6](q6-q7-outcome.md)).** The writer issues transaction
`t + 2` only after the flush of `t + 1` returned, and descriptors of a new
epoch only after the flush of the tail that starts it. An honest crash
therefore leaves no valid descriptor that is newer than the one the scan ends
at. If one exists, the ring or a tail lost a block.

- **Positions.** Every ring position outside the accepted prefix counts, also
  the image positions of a transaction that would be discarded. The scan reads
  each ring position at most once in all, and the position where it ended is
  not read again.
- **Test.** The block passes C2, the descriptor's envelope for its own
  position and every body check. It is evidence if its epoch is later than the
  selected one. It is also evidence if its epoch is the selected one and its
  sequence is above the newest that the scan examined, which includes a
  transaction that would be discarded. Its chain is not compared.
- **Outcome.** The group refuses. The refusal names the position, the epoch
  and the sequence found, the newest sequence examined and the end of the
  scan. Nothing is written or flushed. Evidence never authorizes a replay
  across the gap.
- **Order.** A missing covered transaction refuses first and keeps its own
  refusal. Everything that refuses at the expected position does too.
- **Blocks that are no evidence.** Zero blocks, images, torn blocks, earlier
  laps and earlier epochs.
- **Reads.** Every open now reads the whole ring, `R` blocks, instead of the
  live part and one block more ([recovery bounds](#recovery-bounds)).

#### Decision for a transaction

This table is the only statement of the outcome for a transaction `t` whose
descriptor is otherwise valid: at the expected position it passes C2, the
envelope and every body check, and then matches the epoch, the sequence and
the chain. The sequence is an envelope field, but its comparison, like those
of the epoch and the chain, waits for a valid body. A missing descriptor is
not such a case, because there is nothing to judge. The missing-descriptor
row below gives the outcome for a gap separately. It applies only when the
[expected-position table](#predecessor-chain) ends the ring there. A typed
refusal, such as an invalid body, a future epoch or a chain conflict, refuses
the group and never becomes a gap, covered or uncovered.
Errors that do not concern a transaction stay distinct: a chain conflict, a
future epoch, an invalid body and a read error each have their own typed response
([predecessor chain](#predecessor-chain)). `t` is *followed* when a
valid successor descriptor follows it ([predecessor chain](#predecessor-chain)),
and *covered* when the selected tail's install floor `a` satisfies `t <= a`.
A later block beyond a gap cannot establish a verified successor across
it: only a valid descriptor at the expected position can. The checks run
in this order, and the first failing row decides:

| Evidence about `t` | Covered, with or without a successor | Followed, not covered | Neither: the newest `t` |
| --- | --- | --- | --- |
| Descriptor, images and new data all pass | Accept | Accept | Accept |
| *Missing descriptor.* The scan ends at the expected position for `t` | A covered gap (`t <= a`): refuse, covered history missing | Not applicable: a successor needs the descriptor | An uncovered gap: the scan ends before `t`, and nothing after it is replayed. With [gap evidence](#gap-evidence) the group refuses. Without it, a lost newest `t` is the accepted window ([journal damage](#journal-damage-after-acknowledgement)) |
| A journal image fails: a kind-1 image, or a kind-2 image failing C7 or C8 | Refuse: covered image failure | Refuse: image failure with a valid successor | Discard `t` and report it. A torn commit cannot be told from damage here, which is the accepted Q6 window. [Gap evidence](#gap-evidence) still refuses |
| Every image passes but the set contradicts its hybrid binding ([descriptor](#descriptor)) | Refuse: binding contradiction | Refuse: binding contradiction | Refuse: binding contradiction |
| Metadata valid, and a new external data block fails its digest (`DATA_CHECK`) | Install `t`, report each damaged block, and fail reads of it with `EIO` | Install `t`, report each damaged block, and fail reads of it with `EIO` | Discard `t` and report it. This is the data-check window |

A failed image outranks a failed data block, because the data is not
verified until the images pass. An active floor never lets `t <= a` be
discarded or left as Old: it is accepted, installed with its damaged blocks
reported, or refused with a typed error. The successor that follows `t`
proves `t`'s flush returned even if the successor's own images fail later;
those are judged as a transaction of their own. The accepted window
([journal damage](#journal-damage-after-acknowledgement)) applies to
the last column.

The decision is a refusal, or an accepted prefix, possibly empty, with at
most one discarded newest transaction and a list of damaged blocks. A
refusal, a read-only check and a repair preview issue zero writes and zero
flushes. On the same bytes they repeat the same classification. A read
I/O error stops recovery with a typed error and no write. It may be
retried.

**Phase 2, writes.** Only a writable recovery that phase 1 accepted runs
it. Let `t` be the newest accepted transaction and `e` the selected epoch.

8. **Fence.** First check that the counters allow the publications phase 2
   needs ([selecting a tail](#selecting-a-tail)) and that the memory
   [recovery needs](#recovery-bounds) is reserved, fallibly and for this
   group alone. A failure here is a preflight refusal, a typed resource
   error for memory: it writes and flushes nothing and never falls back to
   rereading. Then flush before any
   write. This makes every block that phase 1 read durable, including
   blocks that a device returned from its volatile cache after a kernel
   crash. If the fence fails, recovery stops before any write, keeps the
   error and admits no writer.
9. **Tail repair.** Rewrite each lost copy of the selected tail, then flush.
   `k` and every other field stay as they are, so this is no publication. With
   both copies intact nothing is written or flushed. Without this step an
   interrupted tail flush would leave the newest epoch in one block, and
   losing that block later would bring discarded history back
   ([evidence](q6-q7-outcome.md#the-model-in-the-repository)).
10. **Floor.** If `t` is newer than `c` and the selected floor is not
   already at least `t`, publish a floor record with floor `t`, then
   flush. It keeps `c`, the next position, the chain and the epoch `e`. If
   it advanced the epoch, the covered descriptors would carry an earlier
   epoch than the tail and end the scan, and a crash before the homes
   would leave a floor whose history replay can no longer find. The
   [restart model](format1-model.md#decided-rules-2026-12-21) shows that
   refusal, without any fault.
11. **Install.** Write the images of every accepted transaction in order,
   recompute the summaries of the installed bitmap blocks, then flush.
12. **Final recovery tail.** Publish `c = t`, or the selected `c` if
    nothing was accepted, with the next position and chain after it,
    epoch `e + 1` and floor 0, then flush. This retires every descriptor of
    epoch `e` at or after the new next position
    ([discarded history](#discarded-history)).
13. **Admit the writer.** Only now may the writer reuse ring positions or
    blocks. It stamps new descriptors with `e + 1`.

A discard with nothing to install skips steps 10 and 11.

**Failure after the fence.** A preflight refusal, in phase 1 or before the
fence, writes and flushes nothing. A failed flush or write at step 8 or
later is an I/O failure with uncertain durability. Recovery stops, keeps
the initiating error, issues no further write and admits no writer. The
next open classifies the bytes it finds. It does not replay the failed
run's plan, and the bytes can differ from what that run read:

- after a failed fence, input that existed only in the device cache may be
  lost, so a transaction the failed run planned to install can be absent;
- after a failed final-tail flush, the old tail or the new tail may be
  durable, or a torn slot;
- after a structure error at step 11 the floor is durable, and home writes
  may have been issued without a flush. It arises only when a torn summary
  needs a bitmap home that fails its own check. It is not a refusal, since
  bytes have changed. Recovery stops at that read, with no later flush or
  final tail, and the next open meets the same error until that home is
  repaired;
- the same bytes always give the same phase-1 classification. Different
  bytes may give another result, and any result the
  [decision table](#decision-for-a-transaction) and the rules allow for
  those bytes is correct.

#### Crash classification

| Interrupted | Durable state | Next open |
| --- | --- | --- |
| Phase 1, or before the fence returns, including a failed fence | Nothing written by this recovery | The classification of the durable bytes. Blocks that existed only in a device cache may be gone, so a transaction the failed run planned to install can be absent. That is an allowed result |
| Tail repair, before its flush | The selected tail in one block. The other copy is lost, torn or restored | The same tail is selected and the repair repeats if needed |
| Floor record, before its flush | The selected tail in both copies. Each block of the target slot holds its old content, a torn block or the floor record | No copy of the floor record: the same tail is selected. One or both: as the next row, after the tail repair |
| Install, with a floor record or an earlier floor covering `t` | Some homes may hold accepted images | The floor is selected. Its covered transactions still carry epoch `e` and are installed again. A missing or failed covered transaction refuses; covered damaged data installs with the blocks reported |
| Final recovery tail, before its flush, including a failed flush | Homes through `t` are durable | Either outcome is allowed. Without a whole copy, the floor record or the earlier tail is selected and installation repeats. With one or both, the final tail is selected, its lost copy is restored, and it retires |
| After the final tail's flush | Complete | The writer runs. A later crash is classified from this tail |

No writer runs before step 13, so the same durable bytes always give the
same classification. Interruptions can change the bytes, by losing cache-only
input or leaving the old or the new tail, and the next open then applies
the rules to the bytes it finds. Each completed recovery advances the epoch
once.

The first flush is part of [A1](#a1-review-follow-up). After a kernel crash
the device may still hold unflushed blocks in its cache, and replay may
read them. Without the first flush, replay could overwrite homes with
images that exist only in that cache. If power then fails before the next
flush, the following replay can discard the transaction whose images are
already in the homes. The [restart model](format1-model.md#results) found
this mixture without any damage. The flush makes every block replay read
durable before replay acts on it.

A transaction `t` is followed when its descriptor has a
[valid successor](#predecessor-chain), with sequence `t + 1` and `t`'s
checksum as its chain. That descriptor alone is the evidence,
even if its own images fail later: the writer issued it only after `t`'s
flush returned.

Replay never trusts a home block. It overwrites homes with complete
images. Repeating an interrupted replay applies the same images again. It
reads data blocks only to verify them and never copies them. The fence
also makes verified data blocks durable, because a device may have
returned them from a volatile cache.

Replay reports every discarded transaction with its sequence and the image
or data block that failed. It also reports every accepted transaction with
damaged data: its sequence and each damaged inode, logical block and
physical block. Neither a discard nor installed damage is ever silent.

#### Discarded history

When replay discards the newest transaction, its descriptor stays in the
ring at the tail's next position, and the writer reuses that sequence,
that position and the blocks the transaction named. If a later write made
the discarded transaction's check pass, it would again be a valid
successor. The [restart model](format1-model.md#results) found this with
honest flushes and no damage:

1. A data-check transaction for file A commits a descriptor and all
   metadata images, but its new data at block P does not persist. Replay
   discards it and reports the discard.
2. File B allocates P and writes the same bytes that A intended. A
   collision is not needed: A's item verifies under its own binding.
3. Power fails before B's descriptor persists. The next replay finds A's
   descriptor again, verifies P and installs A, which was reported
   discarded.

**Decided 2026-12-21: R2, an epoch** ([Q4](#open-review-items)). The final
recovery tail advances the epoch. Every descriptor at or after its next
position then carries an earlier epoch and ends the scan as retired
history. That covers the discarded transaction, history hidden beyond a
failed descriptor, and earlier laps. The final tail is flushed before the
writer is admitted, so nothing reuses a position or block of retired
history first. Retirement adds no write of its own: every writable
recovery publishes the final tail anyway. That tail write and its flush,
with the fence, are the cost, once per writable open and group. They are
counted at mount, apart from commits and checkpoints. A crash before the
final tail is durable leaves the earlier tail, and the next recovery
reaches the same decision, because no writer ran. The discarded bytes stay
in the ring as evidence until it overwrites them.

| Descriptor epoch versus the selected tail | Outcome |
| --- | --- |
| Earlier | End of the ring: retired history or an earlier lap |
| Equal | The sequence and chain rules decide |
| Later | Refuse: a newer tail existed and is gone, or the ring was altered |

Rejected on 2026-12-21: R1, which zeroes the discarded descriptor. It adds
a write per discard, destroys the evidence and cannot retire history beyond
a damaged descriptor. Skipping the discarded positions was rejected
earlier: the sequence stays the same across discards, so an old discarded
descriptor passes again once the next position wraps back to it. The model
reached this after two discards in a row in a ring of six blocks
([case 6](format1-model.md#counterexamples)).

R2 relies on the newest tail. Two copies and the tail repair keep it when one
block is lost ([tail fallback](#tail-fallback)).

#### Journal damage after acknowledgement

**Decided 2026-12-25 ([Q6 and Q7](q6-q7-outcome.md)).** This replaces the
policy of 2026-12-21, which asked for one fault in every restart interval and
which no tested mechanism met.

- **Fault scope.** One ring block or one tail block becomes garbage or returns
  to its previous durable content, a lost write. At most one such fault
  happens between two completed recoveries. A recovery completes when its
  final tail flush returns. A refusal and an interrupted recovery do not
  count as completed. Any number of ordinary crashes with honest flushes may
  occur.
- **Promise.** Within the scope recovery never returns a discarded
  transaction, never leaves mixed homes and never silently loses more than
  the newest acknowledged transaction. After a fault a typed refusal is
  allowed. It keeps the evidence.
- **Ordinary crashes** never cause a refusal.
- **Accepted window.** The newest acknowledged transaction can be lost if its
  own descriptor or images are damaged before the next commit or checkpoint
  makes it provable. What is left is the complete state before it, because the
  blocks that it freed [keep their content](#reuse-of-freed-blocks) until then.
  The data-check window for its external data stays
  separate and visible ([data-check commits](#data-check-commits)).
- Faults outside the scope carry no guarantee. Damage to homes is detected by
  C1 to C3 and FSCK, and damage to file data is the data-check window or
  `EIO`. Neither is part of Q6.

| Case | An ordinary cut before the acknowledgement leaves it | Outcome after a lost write or garbage |
| --- | --- | --- |
| Missing newest descriptor | Yes, when the commit flush did not complete | The bytes are identical. The scan ends and the transaction is lost: the accepted window. Refused once a floor covers it |
| Missing newest image | Yes | The same, reported as a discard |
| Missing middle descriptor with later history | No | Refuse: [gap evidence](#gap-evidence) |
| Missing middle image | No | Refuse: image failure with a valid successor |
| One block of any tail publication | Yes, after a torn publication | The other copy is selected, and the lost one is restored |

Where the bytes are identical, no rule that reads only those bytes can keep
ordinary power cuts usable and also keep acknowledged history. That is why the
window stays. On an idle group it can last long. A checkpoint after an idle
interval would close it. The owner [chose one](#decisions-of-2026-12-25) for
META2c.7, after 5 seconds, and the [Linux
mount](format2-mount.md#how-it-works) runs it.

A search past a gap supplies evidence for a refusal and never authority to
replay across it: replay cannot verify the missing descriptor's chain or
images. Raw kind-2 payloads can resemble descriptors, so hybrid images stay
disabled.

##### Reuse of freed blocks

**Decided 2026-12-26.** Blocks that the newest acknowledged transaction of a
group freed take no direct file data until the next commit in that group has
returned successfully, or a checkpoint has completed.

- The rule applies in both commit orders, with and without `INTEGRITY`, and to
  every freed block: file data, tree blocks and all others.
- Any commit ends it, also one that only logs metadata. A refused, failed or
  interrupted commit does not.
- A `DATA_CHECK` commit with new data [holds more, and for
  longer](#data-check-commits). That does not change.
- An image for such a block may go to the ring. Only a checkpoint writes it
  home, and its floor record is durable first. From then on the loss of the
  transaction refuses instead of falling back.
- The writer enforces the rule. The allocator avoids the blocks. They count as
  free, so if only they are left, the operation asks for a checkpoint. It never
  reports a full group for them.
- A future discard or TRIM follows the same rule or a stricter one: a block may
  be discarded when its freeing transaction can no longer be lost, so after the
  next successful commit or a completed checkpoint, and not while a data-check
  transaction holds it.

*Why.* Recovery can fall back to the state before the newest transaction as
long as nothing proves that transaction. That state still uses the freed
blocks. Before this rule the next transaction could write its data there
first. One power cut and one lost ring block then left an older state with
foreign contents or a broken tree
([record](q6-q7-outcome.md#correction-of-2026-12-26-reuse-of-freed-blocks)).
A durable next commit is proof, so the hold needs no more than that.

##### Evidence

The [decision record](q6-q7-outcome.md#evidence-before-the-change) gives the
searches and their bounds, and the
[simulator tests](../platform/simulator/tests/format2/limits.rs) run these
cases on the real engine.

#### Tail fallback

**Decided 2026-12-25 ([Q7](q6-q7-outcome.md)).** An older or sole tail may be
used only when no block holds a newer valid copy. Selecting it is correct
after a torn publication. After a lost write it could be wrong, so every
publication has two copies and recovery restores a lost one before it builds
on the tail. One fault then never hides the newest completed publication.

The history below is what one block per publication allowed. It lies outside
the fault boundary of the first model, which damaged no tail. The [restart
model](format1-model.md#decided-rules-2026-12-21) reproduces it:

1. Data-check transaction A at position `p` commits its descriptor and
   images, but its new data at P does not persist. Recovery discards A,
   publishes the final recovery tail with epoch `e + 1` and flushes.
2. B reuses P and writes the bytes A intended. Power fails before B's
   descriptor persists.
3. Under the new tail, A carries epoch `e` and ends the scan. A stays
   retired.
4. One lost write reverts the newest tail slot to its previous content.
   The older tail, with epoch `e`, is selected. A is a valid successor
   again, its data check passes, and replay installs A, which it had
   reported discarded.

The surviving bytes then equal, block for block, those left when A was
acknowledged and power failed before any checkpoint. A replay that sees
only those bytes must accept A, or it would lose an acknowledged A in the
other case. A sole older tail proves what it names: when it was published,
the transactions through its `c` were installed, or for a floor record
that their installation through `a` may have begun. It cannot prove that
no later tail existed. A descriptor of a later epoch proves that one did.
Its absence proves nothing.

The model found two more cases with one tail fault and one block per
publication:

- **An older tail selected.** An ordinary crash tears the newer slot
  during a publication. One lost write then reverts the older slot to its
  own previous content. Replay selects a tail two publications old. Its
  next position holds a current-epoch descriptor with a larger sequence
  than expected, which ends the scan. The homes then hold a newer state
  than the tail claims, and acknowledged transactions disappear. No run
  without a fault found a larger sequence at an expected position, so that
  block is also evidence of a lost tail.
- **A stale slot reverted.** One lost write reverts the stale slot to its
  own previous content. The pair then breaks the rule that the stale slot
  holds `k - 1`, and replay refuses, although the selected slot is intact.

Today the first case selects the copy that survives, and the larger sequence
refuses. In the second case the old block is ignored, because it is below
`k - 1` or its twin still shows `k - 1`. If both copies of the newest tail are
lost, which is outside the scope, an older tail is selected. A descriptor of
the later epoch then refuses, and without one nothing shows the loss.

### Data-check commits

With `DATA_CHECK`, a transaction may commit together with its new data.
The writer issues the data blocks, the descriptor and the images together
and flushes once. The new data is therefore not known to be durable when
the descriptor is, so replay checks it.

- **Marking.** Descriptor flag bit 0 marks a data-check transaction. The
  data count is the number of distinct data blocks that replay verifies, at
  most 256 (1 MiB). A larger write uses several transactions, or two-flush
  order for the rest.
- **Which blocks.** Replay finds the written items whose data generation
  equals the transaction's sequence. It looks in the transaction's mapping
  leaf images and in the inline items of its inode leaf images. Every block
  of those items is checked. The number of distinct blocks must equal the
  data count, or replay refuses the volume as corrupt. Items whose data an
  earlier transaction wrote are not read again, even when their leaf was
  logged.
- **Binding.** Replay builds each [binding](#digest-and-binding) from the
  image alone. A mapping leaf supplies the inode number and generation in
  its envelope's owner fields. An inode record supplies its own.
- **Hybrid data images.** When the same transaction holds a data image for
  the block, replay checks the image instead of the home
  ([O1](#o1-overwrite-guarantee) B). A data image that matches its entry
  (C7) but fails its digest is a failed image, judged by the
  [decision table](#decision-for-a-transaction). A missing or duplicate
  binding item in a complete validated set is a contradiction and refuses
  ([order of evaluation](#descriptor)). Under [A1](#a1-review-follow-up) the digest
  check of a data image is mandatory with or without `DATA_CHECK`.
- **Data failure in a followed transaction.** The
  [decision table](#decision-for-a-transaction) governs every case below.
  A valid following descriptor
  proves that `t`'s flush had returned, so its new data was durable when
  `t` was acknowledged. A failed block is therefore damage after the
  acknowledgement. Replay installs `t` and reports each damaged inode,
  logical block and physical block. Those blocks fail reads with `EIO`, as
  in two-flush order. Replay neither refuses the volume nor drops `t`.
- **Data failure in the newest transaction.** The crash may have come
  before `t`'s flush, so replay discards `t` and reports the discard,
  unless the install floor of the selected tail covers `t`
  ([install evidence](#install-evidence)). A covered `t` is installed with
  its damaged blocks reported, as if it were followed. Only a newest,
  unfollowed, uncovered `t` can be discarded for a data failure.
- **Image failure.** A failed journal image, including a kind-2 image
  failing C7 or C8, is not a failed data block. Replay discards the
  transaction only if it is the newest, unfollowed and uncovered. It refuses
  if a valid successor follows it or the install floor covers it.
- **Reuse.** A block that a data-check transaction writes or frees
  receives no new content until a checkpoint moves the tail past that
  transaction. This covers reallocation, a later data image and its
  installation. Replay therefore reads exactly the bytes the transaction
  wrote, so a block that fails is damaged, not overwritten by later
  content. A discarded transaction leaves the old blocks intact. The rule
  needs only in-memory tracking.
- **Ring bound.** The data counts of all transactions after the tail sum
  to at most `J - 2`. The writer checkpoints before a transaction would
  exceed that, and replay refuses a ring that does. Per group, replay
  therefore reads at most `R` ring blocks, four tail blocks and `J - 2` data
  blocks. The cap stays `J - 2`, above `R`, so that the ring layout of
  2026-12-25 changes no write path.
- **Unwritten conversion.** Writing into unwritten blocks sets the data
  generation to the transaction and keeps the allocation generation. If
  replay discards the conversion, the item stays unwritten and the range
  still reads as zeros.
- **Copy on write.** New blocks take the transaction as both allocation
  and data generation. If replay discards the transaction, the old item
  and the old blocks remain.
- **Exclusions.** `NOCOW` files have no digests and always use two-flush
  order. Without `INTEGRITY` nothing has digests, so a header with
  `DATA_CHECK` but not `INTEGRITY` is refused, and so is a kind-2 image. A
  transaction without new data needs no flag. POSIX2 must apply the same
  rule to attribute value extents.

A data block damaged after the acknowledgement fails verification just
like one that was never written. Only a following descriptor, or a durable
floor that covers `t` (F1, [install evidence](#install-evidence)), tells
the two apart. Once `t` is followed or covered, the outcome
matches two-flush order: the transaction stands, and reads of the damaged
blocks fail with `EIO`. The
damage stays detectable after the tail moves past `t`, because the stored
digests no longer match. Every read of those blocks fails, and
`check --data` finds them again. If a later accepted transaction already
replaced the range, no read reaches the damaged block, and overwriting the
range later replaces it as in two-flush order.

The rule also covers a device that acknowledges a flush without
persisting the data. Replay sees the same evidence and gives the same
outcome: a followed or covered transaction installs with its damaged blocks
reported, and the newest uncovered one is discarded. A device that also
loses metadata images of a followed or covered transaction still causes a
refusal.

One risk remains. An acknowledged transaction is lost only while it is the
newest in its group. Its new data must be damaged before the group's next
commit or checkpoint, and the system must restart before either happens.
Replay then discards it, as if the crash had come before its flush,
together with every operation that shared it. The [risks](#risks) record
this window. A checkpoint closes the window only once its floor record is
durable ([install evidence](#install-evidence)). Before that, the newest
transaction can still be discarded, and no home has been written yet. The
floor does not close the window for transactions committed after it.

### Install and checkpoint

Installation is deferred and batched. A checkpoint through the newest
committed sequence `a`, with `a` newer than the tail's `c`:

1. publishes a floor record with floor `a`, then flushes;
2. writes the homes of all committed transactions through `a`, including
   summaries, then flushes;
3. publishes a checkpoint tail for `a`, with that descriptor's checksum as
   the chain, the same epoch and floor 0, then flushes.

Ring space before the new tail becomes reusable only after the last
flush. A crash before the floor record is durable leaves the earlier tail
and no home written. After it, the floor covers every transaction through
`a`. A torn checkpoint tail falls back to the floor record, whose ring
contents are still intact. A checkpoint runs when the ring passes half
full, at `syncfs`, at unmount, when pinned memory reaches its budget, and
before the data counts after the tail would exceed `J - 2`.

A block whose image is still in the live ring cannot receive direct file
data until a checkpoint moves the tail past that image. Otherwise replay
could overwrite newer file data with an older image. The rule needs only
in-memory tracking, so the journal has no revoke records.

#### Install evidence

A redo journal keeps only new images. Once a checkpoint or replay has
overwritten any home of transaction `t`, Old for `t` can no longer be
rebuilt. Without evidence, the selection rules could still discard `t`
afterwards: a data-check failure while `t` is the newest, or a failed image
or descriptor of `t`, discards it or ends the scan before it. Homes would
then hold part of `t` while replay reports Old. With honest flushes, a
checkpoint installs only committed transactions, whose blocks are durable,
so a plain power cut cannot cause this. Damage after the acknowledgement
can. The [restart model](format1-model.md#results) showed it for this case:

- the newest transaction is acknowledged;
- a checkpoint has written its mapping home but not its bitmap home, and
  the old tail stands;
- a new data block of that transaction is damaged before the restart.

Ignoring the transaction cannot restore the old mapping home. The same
holds for a replay interrupted after it installed some homes.

**Decided 2026-12-21: F1, an install floor in the tail record**
([Q5](#open-review-items)).

- **Content.** A floor record keeps the selected tail's checkpoint
  sequence, next position, chain and epoch, and sets the floor `a`, the
  newest sequence the checkpoint or recovery will install. It covers the
  accepted prefix through `a`. The floor must satisfy
  `c < a <= c + floor(R / 2)`.
- **Order.** The floor record is flushed before any home is written.
- **Protection.** No publication clears or lowers a floor while it is
  needed. Only the tail with `c = a` clears it ([adjacent
  publications](#adjacent-publications)), and only after the homes through
  `a` are durable. A later floor record may only raise it.
- **Covered transactions.** Replay treats them as accepted, as the
  [decision table](#decision-for-a-transaction) states. Missing covered
  history, or a covered image that fails, refuses with a typed error
  naming the floor and the sequence where the scan stopped. A covered
  transaction whose metadata is valid and whose data blocks fail is
  installed, and those blocks are reported and fail reads with `EIO`.
- **Data-check window.** A floor closes the window for a transaction only
  once the floor record that covers it is durable. Before that, damaged
  data of the newest transaction still discards it.

F1 adds one tail write and one flush to every checkpoint, and to every
recovery that installs. `syncfs` and unmount each run a checkpoint, so
each waits for one more flush and one more 4 KiB write. The deterministic
limits count synced operations, not checkpoints, and stay unchanged.
META2b reports checkpoint, recovery, `syncfs` and unmount writes and
flushes separately from commits. Within its bounds, the
[restart model](format1-model.md#decided-rules-2026-12-21) found no mixed
homes with this rule unless a tail slot was damaged.

F2, which installs only followed transactions, remains unevaluated.
Accepting the residual was rejected: it breaks the rule that replay never
claims Old when Old cannot be rebuilt.

## Data writes

With the default copy on write, data never passes through the journal.
Format 2 has three write paths.

| Target range | Path | Published in the commit |
| --- | --- | --- |
| Hole or past the end | Write fresh blocks | Written items, digests, bitmap, size |
| Unwritten | Write the blocks in place | Conversion to written, digests |
| Written | Copy on write to fresh blocks | New items, digests, bitmap; old blocks freed |

Format 2 defines two commit orders, and both are part of the frozen
format ([O5](#o5-journal-flushes-and-log-items)). META2 prototypes both,
and the [guardrails](#choosing-the-commit-order) choose the default.

- **Two flushes.** The writer submits the data and flushes. It then
  commits the mapping and digests with a second flush.
- **One flush with `DATA_CHECK`.** The writer issues the data blocks, the
  descriptor and the images together and flushes once. Replay verifies the
  new data blocks against their digests
  ([data-check commits](#data-check-commits)). This order requires
  `INTEGRITY` and never applies to `NOCOW` files.

A synced operation with new data therefore costs two flushes, or one with
`DATA_CHECK`. An operation without new data, such as a rename, costs one
flush in either order. Freed blocks stay busy in memory until the freeing
transaction is durable. New file data waits for one more commit or a
checkpoint ([rule](#reuse-of-freed-blocks)), and longer under the data-check
reuse rule. A
partial-block write reads the block, merges the bytes and writes a complete
block. Direct I/O must be aligned to 4 KiB.

`fdatasync` cannot skip the commit after an overwrite. When an overwrite
changes no allocation and no size, XFS and ext4 can skip their log, so
`fdatasync` costs one data write and one flush. Under copy on write every
overwrite of a written block needs a commit, because the new block needs a
new item, digest and bitmap change. A 4 KiB overwrite and `fdatasync`
therefore writes the data, a descriptor, a mapping leaf and a bitmap block,
with two flushes, or one with `DATA_CHECK`. Writes into holes and unwritten
blocks need a commit in all three filesystems.

A write larger than one transaction budget becomes a sequence of chunks,
and each chunk is atomic. After a crash, a prefix of the chunks may survive.
A completed `fsync` covers every chunk.

### Effects of copy on write

- **Overwrite atomicity.** Every block in one transaction switches from
  old to new together. This keeps today's per-transaction guarantee,
  which currently relies on data redo. The owner chose this default
  ([O1](#o1-overwrite-guarantee)). Reserved `NOCOW` files would be the only
  exception.
- **`fdatasync` after an overwrite.** Every overwrite needs a commit, as
  described above. XFS and ext4 need only the data write and one flush when
  an overwrite changes no allocation or size. Format 2 needs two flushes,
  or one with `DATA_CHECK`, and three more blocks.
- **Fragmentation.** Random small overwrites split extents. In the worst
  case a file has one item per block. Allocation prefers the block next to
  the logical neighbors. Writeback clusters adjacent dirty blocks.
  Defragmentation is later work.
- **Free space.** An overwrite needs a free block until its transaction
  commits. A full group fails overwrites with `ENOSPC` unless the reserve
  covers them. Deletion uses the reserve.
- **Write amplification.** Large writes no longer write data twice. A
  small overwrite logs three metadata blocks and a descriptor for `fsync`,
  or two and a descriptor for `fdatasync`. See the
  [guardrails](#performance-guardrails) for the estimates.
- **Crash contract.** In two-flush order two new barriers appear, a data
  flush and a ring commit. With `DATA_CHECK` they merge into one. Install
  and checkpoint move out of the operation. See [crash states](#crash-states).

### Larger pages

Blocks stay 4 KiB with 16 KiB or 64 KiB pages. A folio then spans 4 or 16
blocks.

- iomap tracks uptodate and dirty state per block within a folio. A
  buffered write dirties only the blocks it touches.
- A store through `mmap` dirties the whole page. Writeback then copies
  every block of that page, 16 blocks for a one-byte store on 64 KiB pages.
- A page may mix holes, unwritten and written blocks. The mapping query
  returns each range separately. `page_mkwrite` reserves space for every
  unallocated block in the page.
- Verification stays per block. A damaged block fails the read of its
  whole folio through the page cache. Direct I/O can still read the
  undamaged blocks of that page.
- Truncate and hole punching zero partial pages and free whole blocks only.

## File data integrity

This section answers each point of the
[GROUP1 requirement](group1.md#file-data-integrity-remains-open). It
applies when `INTEGRITY` is set. New images set it by default once the
INTEGRITY1 guardrails pass, and `mkfs --no-integrity` leaves it clear
([O2](#o2-integrity-default)).

### Digest and binding

```text
digest = XXH64(binding || block), seed 0           block is all 4,096 bytes;
                                                   stored as LE64 (C8)

binding (64 bytes)
Offset  Size  Field
0       16    volume ID
16      4     group ID
20      4     "AFSD"
24      8     inode number
32      8     inode generation
40      8     logical block
48      8     physical block
56      8     allocation generation
```

The binding and the whole block form one 4,160-byte message. Every
digest-bearing path uses the same rule: inline and tree mappings, reads,
publication, `DATA_CHECK` replay, hybrid images, offline checks and scrub.

The allocation generation is the sequence of the transaction that
allocated the physical range. A block read under the wrong inode, offset,
physical address, volume or allocation fails its digest. The reader always
computes with the binding it expects now, even when the device returns old
bytes. A lost data write leaves older bytes in the block: free space, data
from an earlier allocation, or the previous content of this one. Those
bytes were digested under another binding or for other content, so they
fail, unless they equal the new bytes or collide by chance, with
probability about 2^-64. Lost data writes are therefore caught on read, or
during replay with `DATA_CHECK`. This is detection of accidental damage,
not authentication and not an absolute guarantee. Files without digests,
under `--no-integrity` or `NOCOW`, get no such check
([O8](#o8-lost-metadata-writes)).

**Codeword-shaped content, resolved by A1.** The first draft and the
coverage correction used `CRC32C(binding || block)`. CRC32C is linear
([inode leaf checksum](#inode-leaf-checksum)), so two blocks that differ
only inside a CRC32C codeword at the same offset and length got the same
digest under one binding. A file whose 4 KiB blocks each end with their own
CRC32C, such as an AstraFS image kept in a regular file, had one digest per
binding for all such blocks. A lost or stale write between two such
versions passed verification on read and in `DATA_CHECK` replay, and a
hybrid image of such content passed both C7 and its digest. The
[vectors](format1-crc.md#codeword-shaped-file-data) keep these CRC32C
values as regression controls. XXH64 is not linear: the same blocks get
unrelated digests ([XXH64 vectors](format1-crc.md#xxh64-data-digests)). C7
stays CRC32C, so two such hybrid images still share C7, and the mandatory
digest check tells them apart ([Q2](#open-review-items)).

### Publication

The digest is stored in the extent item. The item, its digest and the
bitmap change are in the same transaction. In two-flush order that
transaction commits only after the data flush. With `DATA_CHECK` it
commits in the same flush. Replay discards the newest transaction unless
its data matches, a valid successor follows it or a durable install floor
covers it. A followed or covered transaction installs, and any damaged
blocks fail reads with `EIO` ([decision table](#decision-for-a-transaction)). This
also covers overwrites, which today skip catalog publication in version 3.
On a device that keeps its flush promises, a crash in either order never
exposes a digest without its data.

### Holes, tails and reuse

- Holes and unwritten blocks have no digest and read as zeros without
  device I/O.
- The digest covers the whole block, including bytes past the end of
  file. Truncating inside a block keeps the digest. Extending over a
  partial tail rewrites that block with zeros and a new digest.
- A reused block gets a new allocation generation, so old digests can
  never match it.

### Reads, replay and offline checks

- **Verify on read.** Every read of a written block checks its digest
  before any byte reaches the caller. A mismatch returns `EIO` for that
  block and records the inode, logical block and physical block. The
  read path never writes.
- **Replay.** Replay installs metadata images, including digests. In
  two-flush order their data was flushed before the commit. With
  `DATA_CHECK`, replay first verifies the new data blocks of each
  data-check transaction ([data-check commits](#data-check-commits)). It
  discards the newest transaction if its data fails, unless a floor covers
  it. It installs a followed or covered one and reports its damaged blocks,
  which then fail reads with `EIO`. A data image of the hybrid policy is installed with its digest.
- **Offline check.** `check --data` verifies every written block through
  its mapping. Without `--data`, the check verifies that items, digest
  counts and allocation generations are structurally valid.
- **Scrub.** A later online scrub reads at a bounded rate through the
  same mappings and reports damaged ranges.
- **fuse-iomap.** Under FUSEIOMAP1 the kernel reads file data without
  the server. Reads through that path would skip verification. That
  milestone must keep reads through the server for verified files, or
  state the gap. See the [risks](#risks).
- **Kernel driver.** A native driver must verify before a folio is up to
  date and needs stable pages during writeback
  ([data checksums in the kernel](#data-checksums-in-the-kernel)).

### Algorithm and CPU cost

Metadata checks keep CRC32C, rows C1 to C7. CRC32C has hardware support
on x86 and arm64 and is already used in the core. It uses 4 bytes per
block. It detects every burst error of up to 32 bits and misses random
damage with probability 2^-32 per block. It is linear, so it does not
resist deliberate forgery.

Data digests use XXH64 under [A1](#a1-review-follow-up). It uses 8 bytes
per block and misses random damage with probability about 2^-64. It is not
linear, so codeword structure in the data does not cancel. It is not a
cryptographic hash either: anyone can compute a matching digest.
Authentication stays out of scope.

The core's bytewise table CRC needs about 6 µs per 4 KiB block at
3 GHz. This is an estimate: one dependent table load per byte at roughly
4–5 cycles. It would add about 4% to the 158.42 µs mounted first read in
[PERF3](perf3.md). That was the basis of the first-read expectation while
the data digest was CRC32C. The kernel's `crc32c()` uses hardware
instructions. INTEGRITY1 [measured the XXH64 path](integrity1.md#xxh64) on a shared virtual machine.

INTEGRITY1 keeps two benchmarks apart. The first is a faster CRC32C in safe
Rust with no new dependency, such as slicing-by-8, measured against the
bytewise table for metadata ([O2](#o2-integrity-default)). Slicing-by-8
replaces eight dependent table loads with eight independent loads per 8
bytes, so it should be several times faster. That is an estimate from the
instruction pattern, not a measurement. The second is the XXH64 data digest,
measured against the read and write guardrails. Neither result stands in
for the other, and A1 claims no speedup. The XXH64 code must be safe Rust,
usable without `std`, with bounded buffers. A new dependency needs the
review that the [agent rules](AI_AGENT_RULES.md#rust-and-platform-boundaries) require. The crate-level unsafe ban
stays in force.

**The first benchmark is done.** [AFS-METAPERF1](metaperf1.md#crc32c) replaced the bytewise loop by a safe one with 16 bytes
for each step, in the shared primitive. Block coverage, masks and stored values are the same. The second, XXH64, is
[measured apart from it](integrity1.md#xxh64). The timed guardrails need the registered machines and stay open.

### Space accounting

Digests count as metadata and are charged to the file's `blocks`. Two
measures differ. The logical cost of an item is its payload and slot,
`44 + 8n` bytes with 8-byte digests ([A1](#a1-review-follow-up)). The
allocated cost divides the whole 4 KiB leaf, with its envelope, trailer and
unused bytes, among the blocks it maps. Per 4 KiB data block:

| Layout | Logical, 8-byte | Allocated, 8-byte | Logical, 4-byte draft | Allocated, 4-byte draft |
| --- | ---: | ---: | ---: | ---: |
| 64-block items | 8.69 B (0.21%) | 9.14 B (0.22%), seven items per leaf | 4.69 B (0.11%) | 4.92 B (0.12%), 13 items per leaf |
| One item per block | 52 B (1.27%) | 53.19 B (1.30%), 77 items per leaf | 48 B (1.17%) | 49.35 B (1.20%), 83 items per leaf |

The densest 8-byte leaf, 459 blocks, allocates 8.92 B per data block. All
are calculations for full leaves. Half-full leaves double the allocated
cost.

Large writes log more mapping leaves. A sequential gibibyte of 64-block
items fills 586 leaves of seven items, about 2.29 MiB of leaf writes at
checkpoint, or 572 densest leaves. With 4-byte digests it filled 316
leaves, about 1.23 MiB. A write chunk still touches at most 32 mapping
leaves ([budgets](#budgets)). With seven full items per leaf they span 56
MiB, and densest leaves span at most 57.375 MiB, instead of 104 MiB with 13
full items per leaf in the draft. Large writes therefore need about twice
as many chunks. The logged-block bounds per chunk do not change. Small
synced writes log the same blocks as before: one item of a 4 KiB write fits
in the mapping leaf it already logs. These are calculations, not
measurements.

### Repair policy

A digest proves damage. It is not a replacement source. Repair never
rewrites data from a digest and never silently replaces bytes with
zeros. The supported outcomes are a report, continued `EIO` on the damaged
blocks, and restoration from an external copy. An explicit operation that
detaches damaged ranges is later work.

## Concurrency and memory

### Single-writer structures

| Structure | Writer | Reason |
| --- | --- | --- |
| Group journal | one appender per group | Commit order defines the restart state. Compound transactions let many operations share one commit. |
| Group anchor | the committing thread | Counters and roots change only at commit, from per-operation deltas. |
| Rightmost inode leaf | inode creators | Monotonic numbers append to one leaf. Per-CPU number ranges can spread creates later without a format change. |
| Directory tree | one writer per directory | Matches the VFS directory lock for create, unlink and rename. |
| Mapping tree and inode record | one writer per inode | Matches the VFS inode and invalidation locks. |
| Bitmap block | one writer per block | Allocation goals spread writers across blocks. |
| Orphan tree | short critical sections | Touched only on the last unlink, on large truncates and during reclamation. |

Different inodes share no single-writer structure except the journal,
the anchor and the shared tree blocks of the inode, orphan and bitmap
structures. Operations on those shared blocks join the same running
transaction.

### Memory

- Metadata blocks live in a cache with a configured budget.
- Blocks logged but not installed stay pinned in memory. There are at most
  `R` per group and, by the `J * N` rule, at most 65,536 blocks
  (256 MiB) per volume. A checkpoint starts when the pin budget is reached,
  usually long before that.
- The data-check reuse rule tracks the blocks of live data-check
  transactions, at most `J - 2` per group, as ranges. The [rule for freed
  blocks](#reuse-of-freed-blocks) adds the ranges that the newest transaction
  freed, at most one list per group.
- One operation holds at most its transaction budget, 250 blocks, plus the
  path buffers of the trees it uses.
- Open inodes are bounded by the inodes the kernel references. Format 2
  has no fixed inode or open-file table.
- A writable recovery retains every validated image of the accepted
  transactions through the fence, at most `R - T` blocks per group for
  `T` accepted transactions, and so at most the pinned bound above
  ([recovery bounds](#recovery-bounds)), as decided in
  [Q8](#open-review-items). The earlier wording, one transaction of at most
  251 blocks or two buffers, held for a one-pass replay, which the two-phase
  rules replace.
  Data-check verification reads one data block at a time.
- FSCK reports `resource_limit` when its budget is too small. Its ownership
  map needs one bit per group block.

## Limits

| Item | Limit |
| --- | --- |
| Block size | 4,096 bytes |
| Volume size | at most 2^52 - 1 blocks, just under 16 EiB |
| Groups | 1 ..= 64 |
| Group size | at least `1 + J + M + S + 64` blocks |
| Journal per group | 512 ..= 65,536 blocks, default 1,024 |
| Journal per volume | `J * N <= 65,536` blocks, 256 MiB; refused at probe |
| Replay reads per volume | 65,536 ring blocks, plus 65,536 data blocks with `DATA_CHECK`, counting every read, rereads included ([recovery bounds](#recovery-bounds)) |
| Data-check blocks | 256 per transaction; `J - 2` after the tail per group |
| File size | 2^63 - 1 bytes |
| Extent item | 2^21 blocks; 64 blocks for a written item with `INTEGRITY` |
| Mapping query answer | not limited by items; at most 17 leaves visited |
| Inode numbers per group | 1 ..= 2^56 - 1, never reused |
| Inodes per group | limited by space, about 273 bytes per inode in full leaves |
| Name | 1 ..= 255 bytes, no NUL or `/`, not `.` or `..` |
| Entries per hash bucket | 128 |
| Symlink target | 1 ..= 4,095 bytes; inline up to the data fork size |
| Hard links | 2^32 - 1 |
| Tree height | 8 levels |
| Timestamps | signed 64-bit seconds and nanoseconds |
| uid, gid, project ID | 32 bits |
| Extended attributes | reserved: 255-byte names, 65,536-byte values, 1 MiB per inode |

## Transactions

### Budgets

An operation reserves its worst case before it changes anything. The
reservations assume a height of `h = 8`. A tree insertion changes at most
`2h + 1` blocks and allocates at most `h + 1`. A deletion changes at most
`2h` blocks and frees at most `max(1, 2h - 2)`: a chain of `h - 1` blocks, the
root, and `h - 2` nodes of the chain that remains
([worst case](format2-namespace.md#budgets)). Freed tree blocks are not logged,
so the limits below hold with it. Each new or freed range touches at most two
bitmap blocks. These are bounds, not measurements.

| Operation | Logged blocks at most |
| --- | ---: |
| Create, mknod, mkdir or inline symlink | 54 |
| Long symlink | 56, plus one data block outside the log |
| Link | 28 |
| Name for an `O_TMPFILE` inode (`linkat`), [decided](#decisions-of-2026-12-25), not implemented | 41 |
| Unlink or rmdir | 53 |
| Rename that replaces a target in another directory | 81 |
| Attribute change | 1 |
| Write, fallocate or unwritten conversion chunk | 98 |
| Truncate or orphan reclamation step | 195 |
| Final inode removal | 49 |
| Extended attribute change, reserved for POSIX2 | 60 |

A write chunk shrinks until it touches at most 32 mapping leaves and 48
bitmap blocks. A data-check chunk also writes at most 256 new data blocks. A truncate step frees until it touches at most 32 leaves and
128 bitmap blocks. Operations join a running transaction while the sum of
their reservations stays at or below 250. The ring holds at least two
maximal transactions because `J >= 512`.

### Recovery bounds

**Decided 2026-12-21 ([Q8](#open-review-items)): retention.** The owner
chose that a writable recovery retains the exact validated images of the
accepted prefix through the fence and until installation no longer needs
them. The rules:

- The retained bytes are the bytes that passed validation, and they stay
  immutable while any step may need them. Two transactions can log the same
  home. Each logged version is a separate retained image, and installation
  writes them in transaction order. A version that a later accepted image
  supersedes may be released only after the homes it precedes are durable.
- Groups recover one at a time. A mount of several groups [follows the same
  rule](#groups-of-a-mount-recover-one-after-the-other).
- Every resource is reserved fallibly before the fence ([step
  8](#commit-and-selection)). An insufficient budget returns a typed resource
  error. That group's recovery issues zero writes and zero flushes. Any
  earlier group whose recovery completed stays recovered. The caller may retry
  with a larger budget.
- There is no automatic fallback to rereading. Rereading stays a possible
  future option, which needs its own owner decision and a raised read cap.
- The existing read and pin limits, the `J * N` rule and every guardrail are
  unchanged. Q6, Q7, hybrid eligibility and the layout freeze stay open.

A writable recovery needs the images of the accepted transactions in both
phases. Phase 1 validates every image before the first write, and phase 2
writes the same images to their homes after the fence. The bounds count
block reads, rereads included, and not distinct addresses.

Per group, with `R = J - 4` ring positions, `T` accepted transactions,
`I` accepted images (`I <= R - T`; a full ring holds at least
`ceil(R / 251)` transactions, because a transaction has at most 250
images) and `D` damaged data blocks (`D <= J - 2`). The ring lengths follow the
layout of 2026-12-25:

| Item | Retaining recovery (decided) | Rereading recovery (not adopted) |
| --- | --- | --- |
| Tail reads | 4, counted apart | 4, counted apart |
| Ring reads, phase 1 | `R`: the live part, the block that ends it and the rest for [gap evidence](#gap-evidence). Fewer only in a refusal | `R` |
| Ring reads, phase 2 | 0 | at most `I` |
| Ring reads in all | at most `R` | at most `R + I`, at most `2R - T` |
| Data reads with `DATA_CHECK` | at most `J - 2`, one block at a time | at most `J - 2` |
| Images held through the fence | `I` pages of 4 KiB, `I <= R - T` | one page at a time |
| Destination information | 16 bytes per image (home, kind, checksum) and 64 bytes per transaction | the same, plus each image's ring position |
| Damage reports | 24 bytes per damaged data block, `D <= J - 2` | the same |
| Fixed buffers | two tail pages, one descriptor page and one data page | the same |
| Summary pages | at most one held at a time | the same |
| Validation scratch | at most one page, in addition to the retained images; images are validated in place | the same |

Each ring position is read at most once in phase 1, for classification, the
lookahead and gap evidence together. A lookahead at a position already
read reuses the fields kept from that read. The retaining variant therefore
keeps the cap of `R` ring reads and `J - 2` data reads per group, and
65,536 ring blocks and 65,536 data blocks per volume.

**Summary I/O.** Replay recomputes the free summary of each bitmap block it
installs ([free space](#free-space)). It reads, patches and writes one summary
page at a time, so at most one page is held. Let `H` be the number of
summary pages that cover at least one installed bitmap block, so
`H <= min(bitmap images, S)` with `S = ceil(M / 1,007)`. A successful
installation reads and writes exactly `H` summary pages.

*Correction confirmed by the owner on 2026-12-22 for provisional format 2,
as reviewed in PR #44 at `6ebd213`.* The earlier text gave only that count.
A summary is not logged, so an interrupted installation can leave a torn
page, which cannot be patched. It is rebuilt from the bitmap.
Let `m_j` be the number of bitmap blocks that page `j` covers and `u_j` the
number of distinct ones that this installation writes. The rebuild takes
those `u_j` from the retained images, the newest version of each, and reads
the other homes. The additional reads are the sum of `m_j - u_j` over the
damaged pages among the `H`. A touched page has `u_j >= 1`, so this is at
most 1,006 reads for each. A damaged page that no installed bitmap block
touches is neither read nor repaired. A bitmap home that fails its check
during a rebuild stops recovery in phase 2
([what the next run sees](#decision-for-a-transaction)). The check needs no table: one page
holds the summary, one the bitmap home, and one bit per entry fits in the
fixed pages.

The optional CLEAN proof of a checkpoint is separate and adds its own
`S + M + 1` reads.

All of this is home I/O. It is charged apart from the ring and
`DATA_CHECK` read caps, as the other homes' writes are. A checkpoint
installs in the same way.

**Cost of the whole ring.** Before 2026-12-25 a scan read the live part and one
block more. An idle group then took one ring read. It now takes 1,020 at the
default journal, 4 MiB, and 508 at `J = 512`. The bound for a volume, 65,536
blocks and 256 MiB, does not change: every open now reaches what only a full
ring reached before.

**Example, counting every read.** `J = 512` gives `R = 508`. Two
transactions of 250 distinct, non-overlapping images each take
`2 * 251 = 502` ring positions, descriptors and images together, so
`I = 500`. A power cut after the second commit and before a checkpoint
leaves both to install. The next position ends the prefix, and the five after it
hold no evidence:

| Recovery | Ring reads | Over the cap of 508 |
| --- | ---: | ---: |
| Retention (decided) | 508 | no |
| Rereading, keeping at most 251 images | at least 757 | at least 249 |
| Rereading all 500 images | 1,008 | 500 |

Add the four tail reads in every row.

**Memory in that example.** The 500 retained images are 2,048,000 bytes.
Other state, at the sizes in the table and before summary pages, validation
scratch, damage reports or allocator overhead:
`500 * 16 + 2 * 64 + 4 * 4096 = 24,512` bytes. Reusing a buffer, such as
validating a descriptor in place of a separate copy, may count fewer pages
and must be stated by the implementation. With the summary page (4,096), the
validation scratch page (4,096) and up to 510 damage reports (12,240), the
working memory is at most 2,092,944 bytes (1.996 MiB).

**Total working memory.** Two bounds apply, and they are not the same:

- The *image ceiling* is the pin bound: `I <= R - T` pages per group.
  `J * N <= 65,536` keeps it at 256 MiB per volume. The ring holds at most
  `I = 505` images at `J = 512` (2,068,480 bytes), 1,015 at `J = 1,024`
  (4,157,440 bytes) and 65,270 at `J = 65,536` (254.96 MiB).
- The *total* for the listed buffers and records is
  `4112 I + 64 T + 24 D + 24,576` bytes, including the image pages.
  For peak accounting include the transaction under validation and its
  staged images, even if the decision later discards them. Let
  `K = ceil(R / 251)`. Each image consumes one ring position, as does each
  descriptor, and a descriptor names at most 250 images. Thus `I + T <= R`,
  `I <= 250 T` and `I <= R - K`. With `D <= J - 2`, the total is
  bounded by `4048 I + 64 (I + T) + 24 D + 24,576 <=
  4112 R - 4048 K + 24 (J - 2) + 24,576`.
  This gives 2,113,568 bytes at `J = 512`, 4,223,104 at `J = 1,024` and
  270,004,400 at `J = 65,536` (about 2.02, 4.03 and 257.50 MiB).
  Reserve the required storage from the cache budget before the fence.
  Account for any allocator overhead or alignment separately. The formula
  counts live records. Separate tables sized for the worst case of every
  kind at once take more, so an implementation must also fit what it
  provisions. A caller cannot know the mixture before the scan. Image and
  transaction records can share one table of `R` slots, since `I + T <= R`,
  and one reservation then holds every legal ring
  ([layout and sizes](format2-journal.md#fixed-reservation)). Insufficient
  budget is a resource error. The 256 MiB pin limit applies to image pages.

Retained images are cache pages. The writer is admitted only after the
final recovery tail, so recovery's retained images and the writer's pinned
images are never held together. Groups recover one at a time, so the volume
peak is that of the largest group. Recovering groups in parallel multiplies
it, and is not allowed under this decision. Memory therefore scales with
the configured `J` and not with volume size or file count.

**Rereading, for the record.** A rereading recovery keeps one image page and
rereads each image at step 11. It adds up to `I` ring reads per group and up
to about 512 MiB of ring reads per volume beside up to 256 MiB of data reads,
768 MiB in all, above the 512 MiB cap. It was not adopted. Were it ever
adopted, each reread image would be revalidated against its stored checksum
and entry, and a read error after the fence would stop recovery with no
further write. The floor record is durable by then, so the next open
reclassifies the bytes, and a damaged image is a covered image failure that
refuses ([decision table](#decision-for-a-transaction)). A mixed variant
retains up to `K` images and rereads the rest, reading `R + max(0, I - K)`
ring blocks.

**Diagnostics.** A read-only check, the repair preview and FSCK run phase 1
only. They may release an image once it is validated, but must keep enough
to honour the evaluation order of a transaction without rereading it
([order of evaluation](#descriptor)):

- per accepted image, its home, kind and checksum, 16 bytes;
- per kind-2 image, its XXH64 digest over the binding and the block, and its
  home, 24 bytes more;
- per external `DATA_CHECK` block awaiting verification, keep the inode
  number, inode generation, logical block, physical block, allocation
  generation and expected digest. These six 64-bit fields take 48 bytes.
  The group context supplies the first 24 bytes of the
  [binding](#digest-and-binding). A transaction needs at most
  `48 * min(256, R)` bytes for these records, reusable after each transaction.
  Keep damage reports separately, up to `24 (J - 2)` bytes, with the sequence
  and report range recorded per transaction.

Each list has at most `J - 2` entries. Budget the transaction records, tail and
descriptor buffers, one image page and one data page as well. Reads stay
within `R` ring blocks and `J - 2` data blocks per group.

**Deferred.** Matching a kind-2 image to its mapping item needs the item
records extracted from the mapping images. Their bound depends on the hybrid
item layout. It is left open until hybrid is eligible
([requirement](#raw-hybrid-images-at-the-expected-cursor)). A diagnostic that
cannot bound that state must retain the mapping images or refuse hybrid
transactions.

**Writes and flushes.** A writable recovery writes at most one floor
record, the homes of the accepted images, `S` summary blocks and one final
recovery tail, each tail as two blocks, and issues at most four flushes: the
fence, one after the floor record, one after the homes and one after the final
tail. A recovery with nothing to install issues two, the fence and the final
tail's. A lost copy of the selected tail adds one write and one flush. In-scope
damage and an interrupted tail flush lose at most one. A
refusal, a preflight failure, a resource error or a read-only check writes
and flushes nothing. A mount then reads `S` summary blocks for the free
count. For the default journal, that is about 4 MiB of ring reads per group,
plus up to about 4 MiB of data reads with `DATA_CHECK`, before summaries.
Orphan reclamation is not part of mount.

The header rule `J * N <= 65,536` turns the read bound into a bound for the
whole volume: at most 65,536 ring blocks (256 MiB), plus at most 65,536 data
blocks (256 MiB) with `DATA_CHECK`, so 512 MiB of replay reads in all. The
probe checks the rule before it reads any journal block and refuses with
both values. Without the rule, an image with 64 groups and the largest
journal would ask for 16 GiB of ring reads, and 32 GiB with data checks.

### Crash states

The table uses the [restart contract](crash-contract.md#what-can-survive)
for one synced overwrite. O is the old file and N the new file. A volume
uses the two-flush rows or the `DATA_CHECK` row for each transaction,
according to the descriptor flag.

| Barrier | None of this barrier's writes persist | All persist | Interrupted persistence |
| --- | --- | --- | --- |
| Reopen: replay, then tail | Old or Redo, as found | Installed | Repeated replay yields the same state |
| Two flushes: data to fresh or unwritten blocks | Old | Old | Old. Free and unwritten blocks may hold any bytes |
| Two flushes: ring commit, descriptor and images | Old | Redo | Old if any image of the newest, unfollowed, uncovered transaction fails. A failed image of a followed or covered transaction refuses ([decision table](#decision-for-a-transaction)). Refuse if a valid transaction follows a discarded one |
| `DATA_CHECK`: data, descriptor and images, one flush | Old | Redo | Old if any image or new data block of the newest, unfollowed, uncovered transaction fails its check. If a valid descriptor follows or a floor covers it, a failed image refuses, and a failed data block installs the transaction with those blocks reported and failing reads with `EIO` ([decision table](#decision-for-a-transaction)). A covered transaction is never Old |
| Floor record, before any home | Redo from the selected tail | Redo, with the floor covering the transactions | Torn: the earlier tail is selected, and no home was written. Recovery's fence precedes it ([crash classification](#crash-classification)) |
| Install homes (deferred) | Redo | Redo | Redo overrides any mixture. A durable floor covers every transaction whose homes may be written ([install evidence](#install-evidence)) |
| Tail repair | The selected tail | The selected tail | The selected tail, from its other copy |
| Checkpoint tail | Redo from the floor record | Installed | One whole copy: installed, and the other is restored. None: redo from the floor record |
| Final recovery tail | Redo from the floor record or the earlier tail; the bytes found are classified again | Installed, the epoch advanced and discarded history retired | One whole copy: installed and retired. None: redo from the older tail; the same decision repeats ([discarded history](#discarded-history)) |
| Caller sync | Installed or Redo | Installed or Redo | No barrier remains for an operation already committed |

An operation is acknowledged after the ring commit flush, which is the
only flush with `DATA_CHECK`. A failed data or commit flush stops the group
writer, as today. With `DATA_CHECK`, a new data block damaged after the
acknowledgement yields Old only while its transaction is the newest,
unfollowed and uncovered. Once a valid descriptor follows or a durable
floor covers it, replay installs the transaction, reports the
damaged blocks and lets them fail reads with `EIO`, as in two-flush order
([data-check commits](#data-check-commits)). The same holds when a device
acknowledged the flush without persisting the data. Redo can now cover many
transactions. META2 derives a new [regression gate](crash-contract.md#regression-gate)
count from this table and the operation set in the [verification plan](#verification-plan).

## Untrusted images

Every structure above lists its checks. These rules apply to all of
them.

- Check the checksum before any field and the envelope before the body.
  Magic and level are read first only to select the coverage
  ([selecting the coverage](#selecting-the-coverage)). Check every live
  inode record's CRC and the zero rule even when the leaf checksum passes.
- Size every buffer from fixed per-block maxima, never from an on-disk
  count. Multi-block structures use fallible reservation and fail with a
  resource error.
- Count every step. Use the bounds in [traversal bounds](#traversal-bounds)
  and an admission limit for FSCK memory.
- Check `J * N <= 65,536` at probe, before any replay. Check the feature
  bits and the algorithm byte against the
  [allowed combinations](#feature-flags) at probe. Check the data counts
  against 256 per transaction and `J - 2` per ring before reading any data
  block.
- Check the state of all four tail blocks, the agreement of copies, the parity
  of `k`, the floor bound and the pair rules before reading the ring
  ([selecting a tail](#selecting-a-tail)). Refuse a publication that would
  need `k` or the epoch above `2^64 - 1`; neither wraps. Refuse a descriptor
  from a later epoch.
- Finish classification before any write. A refusal writes and flushes
  nothing.
- Return a typed error. Mounts stop writing to a group after a metadata
  error. Data digest errors fail only the affected reads, including damaged
  blocks that replay installs.

| Structure | Fuzz target |
| --- | --- |
| Volume header and group rows | `format2_header` |
| Group anchor | `format2_anchor` |
| Internal node | `format2_node` |
| Inode leaf with its masked checksum, records, forks and zero slots | `format2_inode` |
| Directory leaf | `format2_dir_leaf` |
| Mapping leaf and inline items | `format2_extent_leaf` |
| Orphan leaf | `format2_orphan_leaf` |
| Bitmap and summary | `format2_bitmap` |
| Tail records, descriptors, image checks, chains, replay selection and data-check verification | `format2_journal` |
| Multi-block lookups, scans and parent walks | `format2_tree_walk` |
| Attribute leaf and inline entries, reserved | `format2_xattr` |

The targets are in [fuzz](../fuzz/fuzz_targets). `format2_migrate` was planned here too and is
[cancelled](#o6-legacy-cutover). The six targets of the older formats left with them.

## FSCK and repair

[FSCK](fsck.md) stays read-only and keeps its exit codes. For format 2
it checks:

- both header copies, group rows and feature bits;
- tail records and the ring, reporting clean, replay required or refusal.
  All four tail blocks are reported with their state, `k`, `c`, epoch and
  floor. A contradictory pair, copies that differ, a lost copy and an active
  floor are named. Each descriptor is
  checked as a [valid successor](#predecessor-chain), and each image
  against its entry ([image check](#journal-checksums)). A chain conflict is
  a refusal that names the position, sequence, expected chain and stored
  chain. A descriptor from a later epoch, and covered history that is
  missing, are refusals that name the position and the values. So is a newer
  descriptor past the end of the scan ([gap evidence](#gap-evidence)).
  Repeated checks report each case identically.
  For data-check transactions it applies replay's selection. Damaged
  blocks that replay would install are listed and exit with `corrupt` (4),
  as for `--data`. A newest transaction that replay would discard is
  reported with `replay_required`;
- each anchor, then every tree with its height, key ranges, counts and
  envelopes;
- every inode leaf against its masked checksum (C3), every live record
  against its own CRC (C4), unused slots and padding against zero, and
  every inode against the type table and fork rules;
- every directory entry: key from the name, type, target, link counts,
  directory parent and reachability from the root without recursion;
- the orphan tree against link counts and truncate cursors;
- mapping items for ranges, states, digest counts, and allocation and
  data generations;
- exclusive ownership of every group block by a fixed region, a tree
  block, an extent or the free bitmap, reporting leaks and double use;
- summaries and the free count against the bitmap;
- with `--data`, every data digest; damage exits with `corrupt` (4).

[Repair](repair.md) keeps preview by default and `--apply`. Format 2 adds:

- header restoration from the valid copy, with the copy address corrected;
- validated replay through journal version 5. The preview runs phase 1
  only and writes and flushes nothing. It lists the transactions replay
  would discard and the damaged data blocks it would install. `--apply`
  runs both [phases](#commit-and-selection) as replay does: the fence, the
  floor record, the homes and the final recovery tail. On any refusal,
  including a chain conflict, the preview reports it and `--apply` refuses
  without writing or flushing;
- summary and free count rebuild from the bitmap, only with `--apply`. The
  preview lists each difference;
- bitmap rebuild from ownership, only when every tree validates;
- offline orphan reclamation.

**State on 2026-12-25.** [META2c.5](format2-fsck.md) implements the check with
all of its points, and the rebuild of summaries. The free count is reported
and stays, because it is advisory and the anchor is not derived data. Header
repair, replay, the free count, the bitmap rebuild and orphan reclamation have
entries in the [checklist](TODO.md).

Rebuilding damaged trees from typed blocks, reconnecting unreachable
inodes and detaching damaged data are later work. The envelope's type,
owner and generation fields make that salvage possible.

## Migration

> **Cancelled by the owner on 2026-12-30**, together with [O6](#o6-legacy-cutover) as decided on 2026-12-18. AstraFS is experimental and no
> images of the older formats have to be supported. There is no `astrafs migrate`, no read-only period and no legacy mount, and none is
> planned. [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the older engine. A header of version 0, 1 or 3 and above is
> refused with its number, before any write or flush. The [rest of this section](#existing-versions) is the plan as it was, for the record.

### Existing versions

This inventory follows the code in [header.rs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/header.rs),
[group.rs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/group.rs), [record.rs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal/record.rs),
[catalog.rs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/catalog.rs) and [pages.rs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/pages.rs).

```text
Header v0: blocks 0 and 1, identical copies
  0 "ASTRAFS\0"  8 version 0  12 block size 4096  16 blocks  24 volume ID
  40 generation (nonzero)  48 feature mask (must be 0)  56..4092 zero
  4092 CRC32C

Header v1, group directory: same prefix with version 1 and generation 1
  56 group count 2..64  60 capacity  64.. rows of 48 bytes:
  ID, start, end, root, 0, 0

Journal records 1-4: checkpoint and commit control blocks
  single root: blocks 2 and 3; groups: s and s+1
  0 tag 0xa5 (even) or 0x5a (odd)  1 "AFSJRNL"  8 version u16
  10 role (2 checkpoint, 3 commit)  12 capacity  14 entries  16 volume ID
  32 blocks  40 binding  48 metadata blocks  56 sequence
  64.. 16-byte entries: home, CRC, kind (1 metadata, 2 data)
  v2 checkpoint: root CRC at 64. v3 and v4: root and prior bindings at 4064
  4091 CRC32C  4095 repeated tag; at most 251 images

Compact catalog 1: one block, "AFSCAT01", sequence, volume ID,
  eight counters, packed inodes, entries, mappings and free runs, CRC32C

Paged catalogs 2, 3 and 4: "AFSROOT2/3/4" root with at most four
  "AFSPAGE2/3/4" pages; 3 and 4 add page generations
```

### Treatment

| Existing image | Format-2 software | Legacy software after cutover | Path forward |
| --- | --- | --- | --- |
| Header v0, nonzero feature mask | Refuse: "unsupported legacy features 0x…" | Refuse, as today | None |
| Header v0, compact catalog 1, journal 1 | Refuse writes: "legacy image (header 0, catalog 1) is read-only; run `astrafs migrate`" | Inspect, check and copy out | Offline migration |
| Header v0, paged catalog 2, journal 2 | Same refusal, naming catalog 2 | Read-only | Offline migration |
| Header v0, incremental catalog 3, journal 3 | Same refusal, naming catalog 3 | Read-only | Offline migration |
| Header v1 groups, catalog 4, journal 4 | Same refusal, naming catalog 4 | Read-only, per group | Offline migration of all groups |
| Any legacy image with replay pending | Refuse migration: "replay required; run `astrafs repair COPY --replay` on a copy" | Check reports `replay_required` | Migrate after explicit replay |
| Any legacy image with one bad header copy | Refuse migration: "degraded header; run `astrafs repair COPY --header` on a copy" | Degraded read-only | Migrate after repair |
| Contradictory journal controls | Refuse | Refuse | None |
| Header version 2, unknown incompat bits | Refuse, naming the bits | Not readable | Newer software |
| Header version 2, unknown ro_compat bits | Read-only | Not readable | Newer software |
| Header version 3 or later | Refuse: "header version N is newer than this build" | Not readable | Newer software |

Nothing upgrades silently. Migration copies into a new format-2 image
and opens the source with a shared read-only lock. It preserves:

- group count, group IDs and inode numbers;
- names, hard links, sizes, bytes and holes.

Legacy images have no POSIX attributes. Migration assigns:

- mode 0o700 for directories and 0o600 for files, as the legacy mount
  reports today;
- the migrating user's uid and gid, as the daemon reports today;
- the migration time for every timestamp. The legacy mount reports the
  epoch, which would mislead tools that compare times.

Digests start at migration. Legacy bytes were never covered after
checkpoint. A compare mode checks names, bytes and holes after the copy.
In-place conversion is rejected because the regions overlap and would need
their own crash contract. Legacy images are small, at most 335 inodes per
group.

Legacy images become read-only one release after `astrafs migrate` and
META2 pass their gates ([O6](#o6-legacy-cutover)). Until then legacy writes
remain supported. A kernel driver never supports legacy formats.

## Decision log

### D1 Inode storage

**Chosen:** inode B+ tree keyed by a monotonic inode number, 256-byte
records in fixed-record leaves.

- Fixed inode table (ext4): rejected. It fixes the inode count at format
  time and wastes space.
- Location-encoded inode chunks (XFS): rejected. Lookup is O(1), but
  numbers depend on placement. Chunk allocation and its index add a
  second structure. A cached tree of height 3 or 4 covers 10^6 to 10^8
  inodes.
- Inodes as items in a shared namespace tree (btrfs): rejected. Mixed item
  types make validation harder and one tree serializes unrelated inodes.
- One inode per block: rejected. It uses 16 times the space.

### D2 Directory indexing and hashing

**Chosen:** a tree per directory keyed by a 55-bit keyed SipHash-2-4
bucket and a 7-bit collision slot.

- The current sorted in-memory table: rejected. It loads every name at
  mount.
- Linear directories and ext4 htree: rejected. Lookup is linear, or depth
  is limited and collisions spread across blocks.
- Name-ordered trees: rejected. Variable keys and unstable 63-bit
  `readdir` cookies.
- Unkeyed hashes such as CRC32C or FNV: rejected. Anyone can generate
  collisions. Keyed SipHash makes buckets unpredictable without the key,
  and the 7-bit slot caps every bucket structurally. That holds even for
  an image built with the key.
- xxHash: rejected for names. It is not designed as a keyed function.

### D3 Extent representation

**Chosen:** per-inode mapping trees with slotted leaves. Each item has a
32-byte extent and per-block digests. Up to two items fit inline in the
inode.

- Fixed 32-byte items plus a separate digest store: rejected. Every write
  would log one more block.
- Indirect block maps: rejected. Metadata grows with file size.
- One mapping tree for all inodes (btrfs): rejected. It conflicts with
  per-inode concurrency.
- Unlimited extent length with digests: rejected. Item size would be
  unbounded.

The 64-block limit on items with digests does not limit mapping length.
The [mapping query](#mapping-query) merges adjacent items that are
contiguous and share a state, so iomap sees one mapping per contiguous run
rather than one per 256 KiB.

**Amendment accepted 2026-12-21 ([A1](#a1-review-follow-up)):** digests
grow to 8 bytes, so a written item takes `32 + 8n` bytes. The choice of
per-inode trees and inline items stands, and so does the 64-block limit.
Inline forks hold one item of up to 9 blocks or two of up to 4 together,
and a leaf holds seven full items. One mapping answer over 17 leaves of
seven 64-block items reaches 29.75 MiB instead of 55.25 MiB. The query
still visits at most 17 leaves, and densest leaves reach about 30.48 MiB
([mapping query](#mapping-query)).

### D4 Checksum granularity and placement

**Chosen:** CRC32C per 4 KiB block, bound to its context and stored inline
in the extent item.

- One digest per extent (bcachefs): rejected. A random 4 KiB read would
  read and verify the whole extent.
- Per-page digests: rejected. Page size varies by host.
- A checksum tree keyed by physical address (btrfs): rejected. It needs a
  second lookup on a cold read and logs another leaf per write.
- A fixed digest table indexed by physical block: rejected for the same
  extra block per write. It was the simplest option to validate.
- Digests in parent pointers (ZFS): rejected. Every write updates the path
  to the root.
- Cryptographic hashes by default: rejected. They cost more CPU and space
  and belong to authentication.

Binding to inode and logical address rules out shared blocks. A future
reflink or snapshot feature would need a new incompat digest mode bound
only to the physical address and allocation generation.

**Amendment accepted 2026-12-21 ([A1](#a1-review-follow-up)):** the
per-block digest becomes XXH64 of the
same binding and block, stored as 8 bytes in the item. Granularity,
binding and inline placement stand. The CRC32C choice above is superseded
for data because CRC32C digests fail systematically on ordinary
CRC-sealed file contents ([Q2](#open-review-items)). Metadata keeps CRC32C.

### D5 Data write strategy

**Chosen:** copy on write for written blocks, in place for unwritten
blocks and fresh blocks for holes. Data is flushed before the commit, or
with it under `DATA_CHECK` ([O5](#o5-journal-flushes-and-log-items)).

Every overwrite of a written block therefore needs a commit. XFS and ext4
skip their log for an overwrite that changes no allocation or size, so
their `fdatasync` costs one data write and one flush. Format 2 accepts
two flushes, or one with `DATA_CHECK`, plus a descriptor, a mapping leaf
and a bitmap block ([O1](#o1-overwrite-guarantee)).

- Data redo for every write (current): rejected as the only path. It
  writes data twice and limits a transaction to 32 data blocks on Linux.
  It remains a measured option for small overwrites ([O1](#o1-overwrite-guarantee) B).
- In-place overwrite with digest intents: rejected ([O1](#o1-overwrite-guarantee) C).
- In-place overwrite without digests: reserved as `NOCOW` behind its
  incompat bit ([O1](#o1-overwrite-guarantee) D).

### D6 Metadata updates

**Chosen:** homes updated in place through a redo journal of whole-block
images. This keeps the CORE5 replay model and the restart states.

- Copy-on-write metadata (btrfs, ZFS): rejected for now. It detects lost
  writes through parent generations. But every change rewrites the path
  to the root, and reclamation is harder.
- Logical or byte-range logging (XFS): deferred. It writes the fewest log
  bytes. But replay then depends on home contents. Feature bit
  `DELTA_LOG` is reserved ([O5](#o5-journal-flushes-and-log-items)).

### D7 Journal

**Chosen:** a ring of descriptors and checksummed images per group. Each
commit uses one flush. With `DATA_CHECK`, new data shares that flush.
Install and checkpoint are batched.

- The current two control blocks: rejected. They need four flushes per
  transaction and install every transaction at once.
- A separate commit block: rejected. With image CRCs in the descriptor, it
  adds a block and, without FUA, a flush.

### D8 Free space

**Chosen:** a bitmap per group with derived summaries.

- Free-extent trees by address and size (XFS): rejected. Recording a free
  can need new blocks, records can overlap and must be validated, and each
  allocation touches more blocks.
- Rebuilding free space at mount: rejected. Mount work would grow with
  volume size.

### D9 Block envelope and parent pointers

**Chosen:** a 64-byte envelope with magic, own address, volume ID, group,
owner, owner generation, level and generation. CRC32C stays at byte 4092 as in all current
formats. Parent pointers hold only addresses.

- CRC at the start of the block (XFS): rejected for consistency with the
  existing code.
- Child generation or CRC in the parent: rejected. Every change would log
  the path to the root. The cost is that a whole lost metadata write is
  not detected on read.

### D10 One layout for one or many groups

**Chosen:** a volume always has groups, and a plain volume has one.
A separate ungrouped mode would double the decoders and tests.

### D11 Inode number reuse

**Chosen:** never reuse numbers, and store a generation anyway. NFS
handles stay safe, and 2^56 numbers last more than 2,000 years at a million
creates per second.

### D12 Mapping sequence

**Chosen:** a volatile sequence per inode, as XFS uses. A persisted value
would add a field and logging without protecting a cache that outlives the
inode. One sequence covers the whole inode, so a merged answer that spans
many items stays valid until any of them changes.

### D13 Checksum coverage

**Proposed 2026-12-21. Accepted 2026-12-21 with both corrections in
[A1](#a1-review-follow-up)** ([A1 decisions](#a1-decisions)): the table in
[checksum coverage](#checksum-coverage). Ordinary blocks keep CRC32C over
`[0, 4092)` at byte 4092, as D9 chose. Inode leaves mask the record CRC
fields in their checksum input. Kind-1 journal entries and chains store
canonical checksums. The entry began as a specification correction, not an
owner decision, and changes no field size or offset. Its C8 row is
superseded by A1's XXH64 digest.

The text first written had three structural gaps. The
[vectors](format1-crc.md#negative-cases) reproduce each one.

- A kind-1 entry held the CRC32C of the whole sealed image. Under that
  wording every block was sealed over `[0, 4092)`, so the value was
  `0x48674bc7` for every sealed block, and any valid metadata block matched
  any entry. Under the corrected rules the constant applies only to blocks
  sealed with C1 or C2 (corrected 2026-12-21 in review).
- A chain held "the CRC32C of the previous descriptor". Read as the whole
  descriptor, it is the same constant for every descriptor, and the chain
  check passes vacuously.
- An inode leaf checksum over `[0, 4092)` cannot see a changed record whose
  own CRC was recomputed.

Options considered:

- **Whole-block CRC with another initial value, a prefix or a suffix.**
  Rejected. The constant changes, but every sealed block still shares it.
- **Excluding only the leaf's last four bytes.** Rejected for inode leaves.
  Each record's own CRC still cancels.
- **Dropping the record CRCs.** Rejected. It changes the record layout, and
  a later journal needs them to log single records.
- **Accepting either candidate checksum.** Rejected. A leaf sealed with the
  unmasked value would again accept a changed record with a recomputed CRC.
- **Copying the stored trailer into the entry and comparing only the two.**
  Rejected. A damaged body under an intact trailer would pass. Replay
  recomputes the checksum.
- **Another algorithm.** Out of scope. [O3](#o3-digest-algorithms) chose
  CRC32C.

**Review direction 2026-12-21, accepted 2026-12-21
([A1](#a1-review-follow-up)):** retain this entry for metadata and chains,
rows C1 to C6, including the fixed mask of all 15 record CRC fields,
mandatory C4 checks for every live slot, the zero rule for unused slots and
padding, and C5 chains from the verified descriptor checksum or the tail.
Keep C7 for raw kind-2 images under the Q2 restriction and replace C8 with
XXH64. Two corrections follow from review. The constant whole-block residue
holds only for ordinary C1 and C2 blocks; a C3 leaf's checksum input is
masked, so its whole-block CRC32C need not equal the residue. The "first
after format" fixture names bitmap A at generation 5 while it is itself
generation 2. It stays as isolated arithmetic with its hash, and the
[vectors](format1-crc.md#fixtures) add a valid generation-2 pair.

## Decisions

The owner recorded these decisions on 2026-12-18. Each entry gives the
choice, the rejected options with their reasons, and what follows from it.
An implementation must not change them silently. A change needs a new owner
decision recorded here. [A1](#a1-review-follow-up) records the owner's
direction of 2026-12-21. The owner accepted it the same day with the
clarifications in [A1 decisions](#a1-decisions), which also record the
choices for Q4 and Q5 and the policy for Q6. Each entry A1 changes keeps
its original text and carries a dated note below it.

### O1 Overwrite guarantee

**Decided 2026-12-18:** A, copy on write always, is the default.

- **A. Copy on write always.** Chosen. Every block in a transaction
  switches from old to new together. Random overwrites fragment files.
- **B. Hybrid.** Kept as an option that META2 measures. Synced overwrites
  of at most a few blocks would go through the journal as data images with
  their digests. This avoids fragmentation for small writes and pays a
  deferred home write. Because no data is written outside the ring, such an
  overwrite commits with one flush even without `DATA_CHECK`.
  **Amendment accepted 2026-12-21 ([A1](#a1-review-follow-up)):** a hybrid
  image requires `INTEGRITY` and exactly one matching XXH64 digest in the
  same transaction, which replay always verifies, with or without
  `DATA_CHECK`. C7 stays a CRC32C of the raw block.
- **D. `NOCOW` files without digests.** Kept reserved behind incompat bit 2
  as the future escape hatch for databases and virtual machine images.
  Those files would have no digests and no atomic overwrite. A later owner
  decision defines and enables it.
- **C. In place with digest intents.** Rejected. Blocks in flight may tear,
  so a crash leaves blocks that fail their digests instead of an old or new
  state, and the scheme needs an extra flush.

Every overwrite of a written block needs a commit under A. When an
overwrite changes no allocation or size, XFS and ext4 can skip the log, so
`fdatasync` costs one data write and one flush. Under A, a 4 KiB overwrite
and `fdatasync` costs two flushes, or one with `DATA_CHECK`, and also writes
a descriptor, a mapping leaf and a bitmap block. The
[guardrails](#performance-guardrails) count and time this case. See also
[data writes](#data-writes) and [D5](#d5-data-write-strategy).

### O2 Integrity default

**Decided 2026-12-18:** integrity is on for new images once the INTEGRITY1
guardrails pass. `mkfs --no-integrity` turns it off. Until then, format-2
images are created without `INTEGRITY`. If the guardrails fail, the
default stays off until a later change passes them. [INTEGRITY1](integrity1.md#verdicts) found one
deterministic limit missed and no registered machine for the timed ones, so it is off.

- **On for new images.** Chosen. It is consistent with mounting untrusted
  media safely. It costs CPU per block and about 0.1–1.2% of space.
- **Opt-in.** Rejected. The default would be faster, but most images would
  then have no detection of data damage.

INTEGRITY1 must add a faster CRC32C in safe Rust with no new dependency,
such as slicing-by-8, and measure it ([algorithm and CPU cost](#algorithm-and-cpu-cost)).
An image made with `--no-integrity` cannot use `DATA_CHECK` and does not
detect lost data writes.

**Amendment accepted 2026-12-21
([A1](#a1-review-follow-up)):** the default stands. With 8-byte digests the
space cost is about 0.2–1.3%. The faster CRC32C now serves metadata only,
and INTEGRITY1 measures the XXH64 data digest separately against the same
guardrails. `--no-integrity` keeps two-flush external data writes, with no
`DATA_CHECK` and no hybrid images. `NOCOW` stays reserved.

### O3 Digest algorithms

**Decided 2026-12-18:** CRC32C only. The algorithm byte at header offset
105, together with a new incompat bit, can add another algorithm later.

- **Reserve an 8-byte algorithm now, such as xxHash64.** Rejected. It
  would double the digest space and add a second implementation to test.
  Its lower miss rate does not buy authentication, which stays out of
  scope.

**Amendment accepted 2026-12-21
([A1](#a1-review-follow-up)):** data digests use XXH64, algorithm 2 at
offset 105 with incompat bit 5 `DATA_XXH64`. Algorithm 1 is reserved for the
superseded CRC32C draft, which never shipped. Metadata keeps CRC32C. The
rejection above weighed space and a second implementation against a lower
miss rate. The new evidence is different in kind: CRC32C digests fail
systematically on ordinary CRC-sealed file contents, and no CRC variant
removes that ([Q2](#open-review-items)). The space cost doubles as the
rejection predicted, and authentication stays out of scope.

### O4 Directory hash key

**Decided 2026-12-18:** one SipHash-2-4 key per volume, stored in the
header.

- **One key per directory.** Rejected. It limits a leaked key to one
  directory but costs 16 bytes per directory. The 7-bit slot already caps
  every bucket at 128 name comparisons, even with a leaked key.
- **Unkeyed hash.** Rejected. Anyone could compute collisions and fill a
  bucket, so that chosen names fail with `ENOSPC`.

### O5 Journal flushes and log items

**Decided 2026-12-18:** define `DATA_CHECK` now. The format freezes with
both commit orders defined: two flushes, and one flush with `DATA_CHECK`.
META2 prototypes both. The [guardrails](#choosing-the-commit-order) choose
the default once INTEGRITY1 provides digests on the Linux path.

**Amended 2026-12-18:** a data block that fails its digest discards its
transaction only when that transaction is the newest. In a transaction
that a valid descriptor follows, it is damage after the acknowledgement.
Replay installs the transaction, reports each damaged inode, logical block
and physical block, and lets those blocks fail reads with `EIO`. Failed
images still discard and refuse as before
([data-check commits](#data-check-commits)).

- **Two flushes.** Defined: data, then commit. It is the only order for
  images without `INTEGRITY` and for `NOCOW` files.
- **One flush with `DATA_CHECK`.** Defined in
  [data-check commits](#data-check-commits). It requires `INTEGRITY`. The
  writer issues data blocks, descriptor and images together and flushes
  once. Replay reads the new data blocks named by logged written items and
  verifies their digests. A failing block discards the newest transaction.
  In a followed transaction it is reported as damage, as amended above, and
  so in a covered one ([decision table](#decision-for-a-transaction)).
- **Freeze with two flushes and leave `DATA_CHECK` undefined.** Rejected.
  This was the first recommendation. Defining both orders now lets META2
  prototype them against the frozen format and lets measurements choose.
- **Byte-range items (`DELTA_LOG`).** Not part of the freeze. They write
  the fewest log bytes, but replay would depend on home contents. The bit
  stays reserved and undefined ([D6](#d6-metadata-updates)).
- **Discard on any data failure, and refuse when a transaction follows.**
  The first rule, replaced by the amendment. A following descriptor
  proves that the data was durable at the acknowledgement. The old rule
  therefore refused the whole volume, or dropped acknowledged operations,
  for damage that two-flush order reports as `EIO` on the damaged blocks
  alone.

**Amendment accepted 2026-12-21 ([A1](#a1-review-follow-up)):** a
transaction that durable [install evidence](#install-evidence) covers is
never discarded. A data failure installs it with the damaged blocks
reported, and a failed image refuses. The mechanism is F1, an install
floor in the tail record, chosen for [Q5](#open-review-items) on the same
day. F2 remains unevaluated. One-flush commits stay experimental until the
simulator and the performance gates pass, and two-flush order stays the
control.

The definition adds a data generation to mapping items, an owner generation
to the envelope, a flag and a data count to the descriptor, a crash-state
row and a replay bound. Replay may read twice as many blocks as before
([recovery bounds](#recovery-bounds)). Damage to new data after the
acknowledgement differs between the orders only while its transaction is
the newest in its group ([risks](#risks)).

### O6 Legacy cutover

**Decided 2026-12-30, in place of the decision below:** the older formats are retired at once. Header versions 0 and 1,
journal versions 1 to 4, catalog versions 1 to 4, the fixed catalogs and their grouped variant leave the source, and so do all
promises of migration and compatibility. AstraFS is experimental and has no older images that anybody relies on. There is no compatibility
crate, feature switch, conversion, fallback or read-only mount, and the history is in Git. Format 2 stays experimental,
unfrozen and an explicit choice for creation and mounting. Its header stays version 2 and its journal version 5, and all images of format 2 stay
readable, also those whose roots are owned by 0:0. [Done](kcore1.md#kcore1c1-format-2-alone) in AFS-KCORE1c.1.

**Superseded, decided 2026-12-18:** legacy images become read-only one release after
`astrafs migrate` and META2 pass their gates. A kernel driver never
supports legacy formats.

- **Keep legacy writes indefinitely.** Rejected. Two writable engines
  would each need maintenance, tests and a crash contract.
- **Read-only as soon as migration ships.** Rejected. The one-release delay
  leaves a release in which users can migrate while legacy writes still
  work.

### O7 Inode record size

**Decided 2026-12-18:** 256 bytes. The header field allows 512 behind a
later incompat bit.

- **512 bytes.** Rejected. It leaves room for inline ACLs and security
  labels, but holds 7 records per leaf instead of 15, which about doubles
  inode tree blocks and scan reads. Attributes that do not fit inline use
  the attribute fork or tree.

### O8 Lost metadata writes

**Decided 2026-12-18:** FSCK alone detects lost metadata writes, as in XFS
and ext4. Revisit after POWER1.

- **Parent generations, logging every path to the root.** Rejected. Each
  small synced change would log every internal node above the changed
  leaf ([D9](#d9-block-envelope-and-parent-pointers)), against the
  guardrails.

Lost data writes are different. Digests catch them, because stale content
fails its binding ([digest and binding](#digest-and-binding)). Reads return
`EIO`. With `DATA_CHECK`, replay discards the newest transaction, or
installs an earlier one and reports its damaged blocks. Files without
digests, under `--no-integrity` or `NOCOW`, have no such check.

**Amendment accepted 2026-12-21
([A1](#a1-review-follow-up)):** the rationale above did not hold for the
CRC32C digest. Stale codeword-shaped content passed its binding
([Q2](#open-review-items)). With XXH64 it holds except for a chance
collision, about 2^-64 per check, and except when the old bytes equal the
new ones. The decision on metadata stands.

### A1 Review follow-up

**Proposed 2026-12-21 on the owner's direction. Accepted 2026-12-21 with
clarifications** ([A1 decisions](#a1-decisions)). After the coverage
correction the owner gave a direction on Q1 to Q3. This entry applies it
to the specification. Acceptance does not freeze the format. The decisions
above keep their original text and dates, and each entry A1 changes
carries a dated note. The owner chose R2 for Q4 and F1 for Q5. Q6 has a
decided policy and an open mechanism. Q6 and the tail-fallback policy, Q7,
gate the freeze.

| Item | Direction | Supersedes or changes |
| --- | --- | --- |
| Q1 coverage | Retain D13 for metadata and chains, rows C1 to C6. Keep C7 for raw kind-2 images under the Q2 restriction. Two corrections: the residue statement and the "first after format" fixture | D13 text only. No field changes |
| Q2 data digest | C8 is `LE64(XXH64(binding \|\| block))`, seed 0, 8 bytes per block, on every digest path. Algorithm 2 at offset 105 and incompat bit 5 `DATA_XXH64`. Kind 2 only with `INTEGRITY` and a verified digest. Metadata keeps CRC32C | [O3](#o3-digest-algorithms), [D4](#d4-checksum-granularity-and-placement), the item size in [D3](#d3-extent-representation), the space figures in [O2](#o2-integrity-default), the rationale in [O8](#o8-lost-metadata-writes), and the first correction's C8 |
| Q3 chain | A chain conflict refuses ([predecessor chain](#predecessor-chain)) | The first correction's rule that replay stops there |
| First flush | Replay flushes before its first write ([commit and selection](#commit-and-selection)) | Step 6 of the restart rules |
| Retirement | Replay durably retires discarded history before any reuse ([discarded history](#discarded-history)) | New rule. Mechanism R2, decided 2026-12-21 |
| Install evidence | Durable evidence before any installation that makes rollback impossible ([install evidence](#install-evidence)) | Discard rules for covered transactions ([O5](#o5-journal-flushes-and-log-items)). Mechanism F1, decided 2026-12-21 |

A1 leaves these unchanged: the legacy formats, metadata checksums C1 to C6
and their offsets, the binding, the 64-block item limit, every guardrail
threshold, the two-flush control and the experimental status of one-flush
publication. The evidence is arithmetic and a model: the
[XXH64 and generation-2 vectors](format1-crc.md#xxh64-data-digests) and the
[restart model](format1-model.md). Neither replaces the codec, crash and
FSCK tests that META2a, META2b and META2c own
([verification plan](#verification-plan)).

### A1 decisions

**Recorded 2026-12-21 on the owner's instruction.** The owner authorized
recording these choices as owner decisions, dated the day of the
instruction. Merging the change that proposed A1 did not accept it. These
decisions close Q1 to Q5 and the policy part of Q6. They do not freeze the
format ([implementation plan](#implementation-plan)).

1. **D13 and A1 are accepted.** [D13](#d13-checksum-coverage) is accepted
   with both corrections in A1. The whole-block residue applies only to C1
   and C2 blocks, not to masked C3 leaves. The "first after format" fixture
   stays as isolated arithmetic beside the valid
   [generation-2 pair](format1-crc.md#xxh64-data-digests). A1 is accepted
   with these clarifications:
   - C1 to C7 stay CRC32C, with the C3 mask and the independent C4 and
     zero-rule checks.
   - C8 is classic XXH64 with seed 0, stored as `LE64`. Its input is the
     64-byte binding followed by all 4,096 data bytes.
   - Algorithm 2 and `DATA_XXH64` stay. A hybrid kind-2 image needs a C8
     check in the same transaction, with or without `DATA_CHECK`.
   - C8 offsets are relative to the start of the mapping item's payload
     ([checksum coverage](#checksum-coverage)).
   - The checks detect accidental damage only
     ([what the checks provide](#what-the-checks-provide)).
2. **A current-epoch chain conflict refuses with a typed error**
   ([predecessor chain](#predecessor-chain)). Classification finishes,
   reading only, before recovery's first write. A refusal or a diagnostic
   check issues zero writes and zero flushes. A writable replay that must
   write first flushes the inputs it read from the cache. If that fence
   fails, recovery stops before any write. If a later flush fails, recovery
   stops with the error and admits no writer. The next open decides again
   from the durable bytes ([commit and selection](#commit-and-selection)).
3. **R2 for Q4 and F1 for Q5.** An epoch in the tail and in every
   descriptor retires discarded history
   ([discarded history](#discarded-history)). An install floor in the tail
   covers every installation ([install evidence](#install-evidence)). F2
   remains unevaluated. Two-flush publication stays the control, and
   `DATA_CHECK` stays experimental. F1 adds a tail write and a flush to each
   installing checkpoint or recovery. These are counted separately,
   including their effect on `syncfs` and unmount. The acceptance
   thresholds do not change ([performance guardrails](#performance-guardrails)).
4. **Q6 blocks the format freeze.** The policy is decided and the
   mechanism is open
   ([journal damage after acknowledgement](#journal-damage-after-acknowledgement)).
   Within the single-fault scope, a successful automatic rollback must not
   lose acknowledged journal history. Where safe recovery is impossible, a
   specific refusal that preserves the evidence is allowed. Ordinary power
   cuts with honest flushes must still yield a usable state. The newest
   transaction's data-check window stays separate and visible. F1 does not
   close it before its floor is durable.

**Superseded clauses.** Each earlier entry keeps its text. These clauses no
longer apply:

| Earlier clause | Where | Now |
| --- | --- | --- |
| "CRC32C only", and the rejection of an 8-byte algorithm, for data digests | [O3](#o3-digest-algorithms) | XXH64 for C8, algorithm 2 and `DATA_XXH64`. Metadata keeps CRC32C |
| "CRC32C per 4 KiB block" for data | [D4](#d4-checksum-granularity-and-placement) | XXH64 per block, with the same binding, granularity and placement |
| The first correction's C8, `LE32(CRC32C(...))` at `[32 + 4j, 36 + 4j)` | [D13](#d13-checksum-coverage) | `LE64(XXH64(...))` at item payload `[32 + 8j, 40 + 8j)` |
| Item size `32 + 4n` and the capacities derived from it | [D3](#d3-extent-representation), [file mappings](#file-mappings) | `32 + 8n`, with the recalculated capacities |
| Space cost "about 0.1–1.2%" | [O2](#o2-integrity-default) | About 0.2–1.3% ([space accounting](#space-accounting)) |
| "Digests catch them", where the digest is CRC32C | [O8](#o8-lost-metadata-writes) | Holds for XXH64 except for a chance collision or equal bytes |
| The constant whole-block value "for every sealed block" | D13 | Only blocks sealed with C1 or C2 |
| "It is not an owner decision" | D13 | Accepted 2026-12-21 |
| A wrong chain ends the scan like any failing descriptor | Q3, first correction | A current-epoch chain conflict refuses |
| "Before its first write, flush. Retire any discarded transaction ... Install ... write the next tail record" | Step 6 of the restart rules in A1 | Phase 1 and phase 2, now steps 1 to 13 ([commit and selection](#commit-and-selection)) |
| Retirement "before the new tail record", sharing replay's install flush | A1 retirement | The final recovery tail is the retirement, published after the homes are durable |
| "Each replay that writes a tail increments the epoch" | R2 as proposed | Only the final recovery tail advances the epoch. Floor records and checkpoint tails keep it |
| "Each checkpoint increments `k`" | Tail record | Every publication increments `k`, the floor record included |
| Tail bytes `[88, 4092)` and descriptor bytes `[72, 80)` reserved zero | Tail record, descriptor | Epoch at tail `[88, 96)` and descriptor `[72, 80)`. Floor at tail `[96, 104)` |
| A checkpoint writes the homes, then the tail | Install and checkpoint | Floor record, homes, then the checkpoint tail, each flushed |
| Mechanisms open for Q4 and Q5 | [A1](#a1-review-follow-up), open review items | R2 and F1 |

**Open at that time, gating the freeze:** a reviewed Q6 mechanism, a
documented tail-fallback policy with restart evidence (Q7), and codec and
golden-vector evidence for the layout. Q6 and Q7 were decided on 2026-12-25.
Q8, the choice between retaining and rereading images during recovery, was
decided on 2026-12-21: retention ([recovery bounds](#recovery-bounds)). It
changes no layout. META1, META2a and production readiness stay open.

### Decisions of 2026-12-25

The owner decided Q6 and Q7 that day ([record](q6-q7-outcome.md)) and then the
points below. META2c.7 implements points 1, 3 and 5 in the [Linux
mount](format2-mount.md). **The code for point 2 is not written yet.**

1. **Idle checkpoint: yes, in META2c.7.** The mount runs one checkpoint in a
   group after 5 seconds without activity, and only if the group has live
   transactions. The interval is configurable. META2c.7 measures the writes and
   flushes this adds. It shortens the accepted window for the
   [newest transaction](#journal-damage-after-acknowledgement) on an idle group
   and changes no bytes on disk.
2. **`linkat` for `O_TMPFILE`: 41 images.** The [budget](#budgets) comes with
   the system call. An ordinary link keeps 28.
3. **`Chunk` is `EIO` in the Linux mount.** The refusal in
   [trees of 8 levels](format2-mappings.md#the-largest-first-step) stays, with 98
   images for a chunk.
4. **Freeze: no earlier than META2c.6, META2c.7 and a tested POSIX1.** Extended
   attributes, quotas and hybrid images may change behind their
   [feature bits](#feature-flags) until their first use. `XATTR` and `QUOTA`
   have a bit. Hybrid images have none so far, so they need a new incompat bit
   before their first use.
5. **No public formatter by default.** Until the freeze, no public command
   formats a version 2 volume without an explicit experimental option.

### Decision of 2026-12-26

The owner approved the [reuse rule for freed blocks](#reuse-of-freed-blocks)
after [META2c.6](format2-crash.md) had found the gap. It is implemented in the
writer. It changes no layout and no byte on disk. Symlink creation, short and
long, becomes the first step of META2c.7, before the mount.

#### 64-bit targets only

The owner decided on the same day that AstraFS supports 64-bit targets only. The
core has a compile-time check. This replaces earlier requests to test on i686, and
results from there stay in the records as history. The disk format did not change.
Offsets above 4 GiB keep their tests, and conversions stay checked.

#### Groups of a mount recover one after the other

Also on 2026-12-26, for [META2c-FIX2](format2-mount.md#recovery-limits). The mount of META2c.7 had promised to
examine all selected groups before its first write. That took a second scan of each ring, which the
[recovery bounds](#recovery-bounds) do not allow. The owner decided:

- What costs little and concerns the whole mount is checked before any recovery writes.
- The selected groups recover one after the other, in a fixed order, each with one retained
  classification. The images of the journal are never read again.
- No request is served before all selected groups have recovered.
- A failure ends the mount. Recoveries that were completed before stay valid and durable, there is no
  rollback across groups, and the groups behind are not started.
- A refusal or a shortage before the fence issues no write and no flush for its group. After the fence the
  rules are as before.
- The mount says which groups are complete, which one failed and which were not processed. It says
  that nothing was written only if that is true for all of them.

This replaces only the promise of the mount. Q8 and its limits are unchanged.

### Open review items

The [checksum coverage](#checksum-coverage) correction of 2026-12-21
raised Q1 to Q3. The owner gave a direction on each the same day, recorded
in [A1](#a1-review-follow-up). Applying that direction raised Q4 to Q6.
The owner decided Q1 to Q5 and the policy for Q6 on 2026-12-21
([A1 decisions](#a1-decisions)). Recording them raised Q7, and the review
of PR #40 raised Q8. The text of each item is kept as it was raised. O1 to O8 above stand as recorded, with
the dated notes, until the owner decides otherwise.

- **Q1 Coverage correction.** Accept, change or reject
  [D13](#d13-checksum-coverage). META2a starts after this review.
  **Direction 2026-12-21:** retain D13 for metadata and chains, with two
  corrections ([A1](#a1-review-follow-up)).
  **Decided 2026-12-21:** D13 accepted with both corrections.
- **Q2 Codeword-shaped file data.** The data digest is CRC32C over the
  binding and the block ([O3](#o3-digest-algorithms),
  [D4](#d4-checksum-granularity-and-placement)). Under one binding it gives
  every block that ends with its own CRC32C the same digest
  ([exception](#digest-and-binding)). This conflicts with the rationale
  recorded in O8: "Lost data writes are different. Digests catch them,
  because stale content fails its binding." No CRC32C variant removes the
  case. A prefix, suffix, initial value or final XOR does not change the
  digest difference between two such blocks. A CRC with another generator
  polynomial would move the same case to files sealed with that CRC. The
  options include documenting the limit, or adding another digest algorithm
  later through the header's algorithm byte and an incompat bit, which O3
  allows. Any other construction needs its own review. The kind-2 image
  check (C7) has the same limit for hybrid data images.
  **Direction 2026-12-21:** change C8 to XXH64 before format 2 freezes,
  keep CRC32C for metadata, and allow kind 2 only with a verified digest
  ([A1](#a1-review-follow-up)).
  **Decided 2026-12-21:** as directed, with classic XXH64, seed 0, over
  the binding followed by the block.
- **Q3 Wrong chain.** A descriptor at the expected position with the next
  sequence and a valid checksum, but another chain, ends the scan like any
  failing descriptor ([predecessor chain](#predecessor-chain)). Its
  predecessor then counts as the newest transaction. This is the correct
  outcome for a descriptor left by an abandoned history. A writer fault or
  a device that broke its flush promise could also produce one. Whether
  replay should refuse instead, as it does when a valid successor follows a
  discarded transaction, is open.
  **Direction 2026-12-21:** refuse with a typed chain conflict
  ([predecessor chain](#predecessor-chain)). With honest flushes, the writer
  and replay rules leave no valid descriptor beyond a discarded one, so
  they cannot produce a conflict. The [restart model](format1-model.md#results)
  found none without damage.
  **Decided 2026-12-21:** a current-epoch chain conflict refuses, with
  zero writes and zero flushes.
- **Q4 Retirement mechanism.** Replay must retire discarded history
  durably before reuse ([discarded history](#discarded-history)). R1 zeroes
  the descriptor: no format change, one write per discard, no evidence kept,
  and history beyond a damaged descriptor can return if the new history
  repeats an identical descriptor. R2 adds an epoch to the tail and
  descriptors: a format change, no extra I/O, evidence kept, and that case
  covered. Choose before META2a, because R2 changes two record layouts.
  **Decided 2026-12-21: R2.** Only the final recovery tail advances the
  epoch ([discarded history](#discarded-history)).
- **Q5 Install evidence mechanism.** Replay must never claim Old after a
  partial installation ([install evidence](#install-evidence)). F1 adds an
  install floor to the tail and one flush per checkpoint. F2 installs only
  followed transactions and needs a sealing commit. Accepting the residual
  leaves the rule broken after damage. Only F1 was modelled. Choose before
  META2a, because F1 changes the tail layout.
  **Decided 2026-12-21: F1.** The floor record keeps the epoch and is
  flushed before any home. F2 remains unevaluated, and accepting the
  residual was rejected ([install evidence](#install-evidence)).
- **Q6 Journal damage after acknowledgement.** Replay cannot tell a
  descriptor or metadata image damaged after its acknowledgement from a
  torn commit. In both commit orders, damage to the newest transaction's
  descriptor or image discards it, as damaged data does in the data-check
  window. A descriptor damaged in the middle of the ring ends the scan
  there and loses every later transaction in the group. Replay reports the
  stop but cannot report what lay beyond it. The
  [restart model](format1-model.md#results) shows both. This predates A1.
  Options include documenting the risk, keeping a second copy of each
  descriptor, or letting FSCK search past a failed descriptor. Whether it
  blocks the freeze is the owner's decision.
  **Policy decided 2026-12-21. Mechanism open. It blocks the freeze.** No
  automatic rollback may lose acknowledged journal history within the
  single-fault scope. A specific refusal that preserves the evidence is
  allowed where safe recovery is impossible, and ordinary power cuts must
  stay usable. The four cases and the observations no rule can tell apart
  are in [journal damage after acknowledgement](#journal-damage-after-acknowledgement).
  A separate evaluation in the [work checklist](TODO.md) compares
  independent durable commit evidence with redundancy. The
  [Q6 and Q7 decision paper](q6-q7-decision.md) delivers it. No tested
  candidate meets the accepted policy under faults in two restart intervals.
  The mechanism choice stays with the owner.
  **Decided 2026-12-25:** a new policy, with [gap evidence](#gap-evidence),
  mirrored tails and a tail repair ([record](q6-q7-outcome.md)).
- **Q7 Tail fallback.** Selecting the older tail is right after a torn
  publication and can be wrong after a lost write. Under R2, a lost write
  that reverts the newest tail can bring retired history back, with bytes
  identical to an acknowledged transaction followed by a power cut. The
  model also found an older tail selected after a torn newer slot and a
  lost write, and a pair refusal after a stale slot was reverted
  ([tail fallback](#tail-fallback)). Open. A documented policy, with
  restart evidence, gates the freeze. It must say when an older or sole
  tail may be used and which evidence refuses. The Q6 evaluation covers it,
  and the [decision paper](q6-q7-decision.md#34-q7-the-tail-fallback-policy-for-each-candidate)
  proposes a fallback table for each candidate.
  **Decided 2026-12-25:** two copies of each publication and the
  [tail repair](#commit-and-selection) ([record](q6-q7-outcome.md)).
  Raw hybrid images at the expected cursor
  ([open requirement](#raw-hybrid-images-at-the-expected-cursor)) stay a
  precondition for enabling hybrid.
- **Q8 Recovery memory against reads.** Writable recovery needs each
  accepted image in phase 1 and again in phase 2
  ([recovery bounds](#recovery-bounds)). *Retain* every validated image
  through the fence, at most `J - 2 - T` pages per group, inside the pin
  bound and with no reads beyond `J - 2` per group. *Reread* at install: one
  page of memory, up to `J - 2 + I` ring reads per group, which exceeds the
  approved 512 MiB combined replay cap. **Decided 2026-12-21, by the owner's
  instruction: retention.** The exact validated images stay immutable
  through the fence and until installation needs them, including distinct
  versions of a repeated home. Groups recover one at a time. All resources
  are reserved fallibly before the fence, and an insufficient budget is a
  typed resource error with zero writes and zero flushes for that group's
  recovery. There is no automatic fallback to rereading. No limit was
  raised. Q6, Q7, hybrid eligibility and the freeze stay open.
- **S1, T1 and META2a D1 Codec rules.** Writing META2a's codecs raised three
  readings that this page did not settle, and a review recommended a rule for
  each. **Confirmed 2026-12-22, by the owner's instruction**, for the
  provisional codecs:
  - S1, the exact [summary count](#free-space) from the geometry;
  - T1, the [clean flag](#the-clean-flag), with the owner's addition that a
    tail with CLEAN set must have floor 0 and `c > 1`;
  - META2a D1, the refusal of a
    [sealed descriptor with an invalid body](#sealed-descriptor-with-an-invalid-body).
    It is unrelated to [D1 on inode storage](#d1-inode-storage).

  The [codecs](format2-codecs.md#confirmed-rules) follow them. The rules are
  approved. The format stays provisional: they decide neither Q6 nor Q7,
  enable no hybrid and freeze nothing.

## Verification plan

The milestones that implement format 2 add these checks. FORMAT1 adds no
code tests. The coverage correction ran [arithmetic checks](format1-crc.md#checks-run)
in temporary programs outside the repository. They confirm checksum values
only. They do not show that a codec, replay or FSCK behaves correctly, and
they cannot establish crash safety. The review follow-up added XXH64
vectors and a [restart model](format1-model.md), also outside the
repository. The model checks rules in a small abstract state space. It is
evidence for the design, not a test of any implementation. The decisions
of 2026-12-21 extended it with the epoch, the install floor and tail faults
([decided rules](format1-model.md#decided-rules-2026-12-21)), and added
[tail vectors](format1-crc.md#epoch-and-install-floor-vectors).

- **Crash matrix.** In the simulator, interrupt each barrier with none,
  all and every prefix and torn subset. Cover create, write into a hole,
  COW overwrite, unwritten conversion, rename with replacement, unlink
  while open, truncate steps, mkdir and a long symlink. Run every case in
  both commit orders. Interrupt replay repeatedly. Compare every outcome
  with [crash states](#crash-states).
- **Data-check cases.** Drop, tear or damage each new data block of a
  data-check transaction, before and after the acknowledgement. Two cases
  are required:
  - Damaged data in an earlier transaction, followed by a valid
    descriptor, installs that transaction. Replay reports each damaged
    inode, logical block and physical block. Reads of exactly those blocks
    fail with `EIO`, and the rest of the transaction reads back.
  - Damaged data in the newest, unfollowed, uncovered transaction discards
    it, and replay reports the discard. Under a durable floor that covers
    it, the transaction installs with its damaged blocks reported.

  Run the whole [decision table](#decision-for-a-transaction) as a matrix.
  Vary independently: a successor or none; no floor, a durable floor, and a
  durable floor with a partly installed home set; and no failure, an
  external data failure, an image failure, including a kind-2 image failing
  C7 or C8, and a missing descriptor. Immediately before and after the floor
  becomes durable, no active floor may permit Old. A refusal and a
  diagnostic check issue zero writes and zero flushes, counted by the
  simulated device. Also check that a simulated device that acknowledges a
  flush without persisting data gives the same outcomes. Check that a reused block never receives
  new content while its transaction is live, and that a block which the newest
  transaction freed takes no file data before the next commit or a checkpoint.
- **Restart cases from A1.** Each runs in both commit orders where it
  applies, with every crash point and repeated replay:
  - discarded history: a discarded data-check transaction whose block is
    reallocated and written with the intended bytes before a crash never
    returns, including when retirement itself is interrupted;
  - partial installation: the checkpoint and replay cases in
    [install evidence](#install-evidence), with damage after the
    acknowledgement, never yield mixed homes or a claim of Old;
  - kernel crash before replay: replay that reads unflushed blocks and is
    then cut by power loss never leaves homes from a transaction that the
    next replay discards;
  - chain conflict: the specific conflict is reported twice, by check and
    by writable reopen, with unchanged bytes and no write or flush.

  Retirement and install evidence are counted apart from normal commits.
- **Restart rules of 2026-12-21.** In the simulator, with every crash
  point and repeated recovery:
  - tail selection: blank, invalid, sole, stale and contradictory slots,
    and the floor bound, each with its required outcome. Run every
    [adjacent publication](#adjacent-publications) and every rejected pair,
    including two zero floors with an advancing `c`, and the reachable
    history from format. Exhaust `k` and the epoch where recovery needs one
    and two publications. The refusal comes before the fence and writes
    nothing;
  - recovery memory and reads: two transactions of 250 images each in a
    `J = 512` ring, cut before a checkpoint. Expect 508 ring reads and 500
    retained images, plus four tail reads.
    Count every block read and all retained storage against the
    [recovery bounds](#recovery-bounds). An insufficient budget returns a
    typed resource error before the fence, with zero writes and zero
    flushes, and never rereads. Also test repeated homes, which keep
    distinct retained versions, and a group-at-a-time order. Fail resource
    reservation in the second group after the first has completed and
    check each group's result separately. Compare a diagnostic that
    releases mapping images with one that retains them. Vary inode and
    allocation generations independently and require identical C8 results
    for each input without rereads.
  - each phase-2 step: a crash before, during and after the fence, the
    floor record, the homes and the final recovery tail, classified as in
    [crash classification](#crash-classification), including a crash right
    after the floor record and before any home;
  - a failed fence or later flush: the initiating error kept, no further
    write, no writer admitted. Reopen reclassifies the bytes it finds. The
    same bytes give the same phase-1 classification, and the result must be
    one the rules allow for those bytes, which may differ from the failed
    run's plan. Cover a commit that exists only in the cache and is lost
    after a failed fence, and both outcomes of an uncertain final-tail
    flush, the old tail and the new tail. Keep a preflight refusal, which
    writes nothing, apart from a later I/O failure;
  - epochs: descriptors from an earlier, the current and a later epoch,
    across a ring wrap, after a discard with nothing to install, and after
    repeated recovery;
  - refusals and diagnostic checks: zero writes and zero flushes, counted
    by the simulated device.

  The [tail-fallback](#tail-fallback) history and the
  [Q6 cases](#journal-damage-after-acknowledgement) are pass conditions since
  2026-12-25: garbage and the previous content in each tail block, in the
  newest and a middle descriptor and in their images, with a crash at every
  barrier of the recovery that follows.
- **Fault injection.** Inject I/O errors and failed flushes at each
  barrier. Add torn writes at 512-byte granularity, misdirected writes,
  dropped data writes, stale ring blocks from an earlier lap and bit flips
  in every structure. Add data counts that disagree with the items and
  rings whose counts exceed `J - 2`.
- **Probe limits.** Images with `J * N` above 65,536 are refused before any
  journal read, and the message names both values.
- **Fuzzing.** Run every target in [untrusted images](#untrusted-images)
  in the test workspace. Check for no panic, bounded allocation, bounded
  steps and typed errors.
- **Model tests.** Compare each tree kind with an ordered map through
  splits and merges. Compare allocation with a bitmap model and the
  namespace with a model of links and cycles. Compare mappings with a
  block model covering holes, unwritten blocks, COW and tails. Compare
  mapping query answers with the model, including merges across items and
  the stop after 16 leaves. Show that a digest fails after moving a block
  to another inode, offset or allocation generation.
- **Golden images.** Check in small images: fresh, populated, and each
  feature combination, including `DATA_CHECK` and `--no-integrity`. Record
  expected block bytes and check output.
  A future kernel decoder must accept the same images.
- **Coverage vectors.** META2a encodes every
  [reference fixture](format1-crc.md#fixtures) with the real codecs and
  asserts its bytes and checksums. Each codec decodes every
  [negative case](format1-crc.md#negative-cases) to its required outcome.
  META2a also encodes the [XXH64 vectors](format1-crc.md#xxh64-data-digests),
  the item bytes and the generation-2 pair, and keeps the CRC32C digest
  values as regression controls. META2b replays a substituted metadata
  image, a damaged image body under an intact trailer, a chain conflict, a
  retired descriptor from an abandoned history and a ring wrap, each also
  with repeated replay. It also replays hybrid images whose C7 passes and
  whose digest fails. META2c adds FSCK cases for masked leaves, nonzero
  unused slots, damaged record CRCs, chain conflicts and invalid feature and
  algorithm combinations.
- **FSCK cases.** Violate each decoder rule once. Add double ownership,
  leaks, link count errors, orphan mismatches, wrong keys, cycles,
  digest damage, stale allocation or data generations, summary drift and
  ring contradictions.
- **fstests.** Repeat the FSTESTS1 run and compare with its baseline.

## Performance guardrails

These limits are registered before any implementation. Thresholds do not
change after results arrive. A failed guardrail keeps the change out of the
default.

### Baseline

[PERF1](perf1.md) medians on the software-emulated guest, with the
[XFS review](xfs-review.md) ratios:

| Workload | AstraFS FUSE, v3 | XFS | XFS advantage |
| --- | ---: | ---: | ---: |
| First random 4 KiB read | 1,396.2 IOPS | 5,893.5 IOPS | 4.22× |
| 4 KiB overwrite and `fsync` | 89.8 ops/s | 718.0 ops/s | 8.00× |
| 128 KiB overwrite and sync | 6.52 MiB/s | 53.77 MiB/s | 8.25× |
| Rename and directory sync | 75.7 ops/s | 752.5 ops/s | 9.94× |

PERF1 counted the version 3 traffic. A 4 KiB overwrite writes 16 KiB with
5 flushes. A 128 KiB overwrite writes 264 KiB with 5 flushes. A rename
writes 24 KiB with 5 flushes. [PERF2](perf2.md#five-barriers) found that
flushes take 82.9% of overwrite time and 69.2% of rename time.

PERF1 did not measure `fdatasync`. The v3 FUSE mount ignores the
`datasync` flag ([callbacks.rs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/callbacks.rs)),
so its `fdatasync` takes the `fsync` path. This document assumes the v3
`fdatasync` rate equals its `fsync` rate. [PERF6](perf6.md) measured both
on another guest, whose syncs cost far less than PERF1's. There the v3
`fdatasync` wrote the same blocks and issued the same five flushes per
overwrite as `fsync`. Its 4 KiB rate was 446.7 against 420.0 ops/s, within
the spread of the trials. XFS was 17.0× faster with `fdatasync` and 17.4×
faster with `fsync` in the same runs. Those ratios are a baseline for
that guest, not for the PERF1 guest that the expectations below use.

### Deterministic limits

These run in the simulator, in CI, with integrity on. With integrity off
only the two-flush column applies.

| Synced operation | Flushes, two-flush order | Flushes, `DATA_CHECK` | Bytes at sync time at most | Basis |
| --- | ---: | ---: | ---: | --- |
| 4 KiB COW overwrite and `fsync` | 2 | 1 | 20 KiB | data, descriptor, mapping leaf, bitmap block, inode leaf |
| 4 KiB COW overwrite and `fdatasync` | 2 | 1 | 16 KiB | data, descriptor, mapping leaf, bitmap block; for inline items the inode leaf replaces the mapping leaf |
| 4 KiB hybrid overwrite and `fsync` (O1 B) | 1 | 1 | 16 KiB | descriptor, data image, mapping leaf, inode leaf; no data outside the ring |
| 4 KiB hybrid overwrite and `fdatasync` (O1 B) | 1 | 1 | 12 KiB | descriptor, data image, mapping leaf |
| 128 KiB overwrite and sync | 2 | 1 | 144 KiB | 32 data blocks plus four log blocks |
| Rename in one directory | 1 | 1 | 16 KiB | no data; descriptor, directory leaf, up to two inode leaves |

The rows assume that the allocator finds the new block in the old block's
bitmap block, which the test arranges. Otherwise one more bitmap block is
logged. The rename row assumes a directory of one leaf.

Deferred home writes are counted and reported separately. In the worst
case they add one home write per logged metadata block. Repeated changes to
a hot block share one home write per checkpoint. The hybrid rows add one
deferred home write per data image.

The rows count commits only. Checkpoints, `syncfs`, unmount and mount
recovery are counted and reported separately: their floor records, homes,
tails and flushes. Under F1 an installing checkpoint issues three flushes
and two tail publications ([install and checkpoint](#install-and-checkpoint)).
Each publication is two blocks since 2026-12-25, so a checkpoint writes 16 KiB
of tails. `syncfs` and unmount each wait for one more flush and 8 KiB more
than without the floor. A writable mount adds the fence and the final
recovery tail per group ([commit and selection](#commit-and-selection)).
These counts do not change any threshold here.

[META2c.6 measured these rows](format2-crash.md#deterministic-limits) with real
trees. All are met but one: `fdatasync` of a file with a mapping leaf writes
20 KiB, because the core has no path yet that leaves the inode out.

### Timed limits

Run in the PERF1 guest with both builds, or on PERF5 hardware. Use
matched trials and counters off. Each run measures XFS on the same guest
and reports the XFS ratio for every workload.

| Workload | Must not fall below | Expected versus v3 | Expected XFS advantage | Basis of the expectation |
| --- | --- | --- | --- | --- |
| First random 4 KiB read, integrity off | 0.95 × v3 | about 1.0× | about 4.2× | same read path once the mapping is cached |
| First random 4 KiB read, integrity on | 0.90 × v3 | not estimated | not estimated | XXH64 cost not measured ([A1](#a1-review-follow-up)). The earlier 0.96× and 4.4× assumed about 6 µs of bytewise CRC32C on 158.42 µs |
| 4 KiB overwrite and `fsync`, two flushes | 1.0 × v3 | about 1.99× | about 4.0× | `1 / (0.171 + 0.829 * 2/5)` |
| 4 KiB overwrite and `fsync`, `DATA_CHECK` | 1.0 × v3 | about 2.97× | about 2.7× | `1 / (0.171 + 0.829 * 1/5)` |
| 4 KiB overwrite and `fdatasync`, two flushes | 1.0 × v3 | about 1.99× | not estimated; [PERF6](perf6.md) baseline 17.0× on another guest (`fsync` 17.4×) | same flushes as `fsync`; v3 rate assumed equal to its `fsync` rate |
| 4 KiB overwrite and `fdatasync`, `DATA_CHECK` | 1.0 × v3 | about 2.97× | not estimated; [PERF6](perf6.md) baseline 17.0× on another guest (`fsync` 17.4×) | same flushes as `fsync`; v3 rate assumed equal to its `fsync` rate |
| 128 KiB overwrite and sync | 1.0 × v3 | above 1.0× | below 8.25× | fewer flushes and 45% fewer bytes; no flush share measured |
| Rename and directory sync | 1.0 × v3 | about 2.24× | about 4.4× | `1 / (0.308 + 0.692 * 1/5)`; no data, so one flush in either order |

The expected values are estimates, not results. They assume that the time
per flush does not change, and they ignore changes in bytes written. A1
withdrew one expectation and changed no limit. The
expected XFS advantage divides the XFS review ratio by the expected
speedup, for example `8.00 / 1.99`. PERF1 did not measure XFS
`fdatasync`, so that ratio has no estimate. [PERF6](perf6.md) measured it
on a guest where XFS led 4 KiB `fsync` by 17.4× rather than 8.00×, so its
ratios cannot stand in for PERF1's. XFS can complete an overwrite and
`fdatasync` with one data write and one flush, so its advantage there is
expected to be larger than for `fsync`. That expectation is qualitative.
PERF6 saw it for 128 KiB overwrites, 11.5× against 8.5×, but not for
4 KiB, 17.0× against 17.4×. Format 2 alone is not expected to close the
gap to XFS.

Peak memory with 1,000 versus 1,000,000 files must differ by no more than
the cache budget, because metadata loads on demand. Kernel memory in XFS is
not comparable, so this check has no XFS ratio.

### Choosing the commit order

These rules choose the default order for new images with integrity on.
Images without `INTEGRITY` always use two flushes.

1. Both orders must pass every deterministic limit, the crash matrix and
   the data-check cases.
2. Both orders run the timed workloads in the same matched trials.
3. `DATA_CHECK` becomes the default only if it passes every timed limit,
   and if its median over six matched trials beats two-flush order on both
   4 KiB `fsync` and `fdatasync`, in at least five of the six trial pairs.
   Otherwise two flushes stay the default.
4. Replay time for a full default ring is reported for both orders, with
   and without damaged data blocks.

[INTEGRITY1 applied these rules](integrity1.md#verdicts): the first one fails for both orders at the `fdatasync` row with a
mapping leaf, so two flushes stay the default. The [replay](integrity1.md#replay-of-a-full-ring) is reported there.

## Implementation plan

[FSTESTS1](fstests1.md) set its baseline first. Each stage below is a separate review with its own
tests. No stage changes the default format until its guardrails pass.

1. **META2a: codecs.** Envelope with owner generation, header version 2
   with the `J * N` rule, anchor, nodes, leaves with data generations,
   bitmap, summary, and journal 5 records with data-check fields. Add fuzz
   targets, golden vectors and the [coverage vectors](format1-crc.md),
   including the [tail vectors](format1-crc.md#epoch-and-install-floor-vectors).
   Nothing mounts. The owner accepted the
   [coverage correction](#d13-checksum-coverage) and
   [A1](#a1-review-follow-up), with R2 and F1, on 2026-12-21
   ([A1 decisions](#a1-decisions)). META2a's codecs are provisional until
   the freeze: they may be written and reviewed now, but a later review may
   still change the layout. The [codec notes](format2-codecs.md) map each
   structure to its tests and name the checks left to META2b and META2c.
   The format freezes only when all of these hold:
   - the codecs and golden vectors confirm the layout;
   - a reviewed mechanism meets the Q6 policy (met, 2026-12-25);
   - a tail-fallback policy is documented with restart evidence (Q7) (met,
     2026-12-25);
   - META2c.6 ([done](format2-crash.md)), META2c.7 ([done](format2-mount.md)) and
     a tested POSIX1 are done
     ([decided 2026-12-25](#decisions-of-2026-12-25)).

   The [work checklist](TODO.md) lists what still blocks the freeze.
2. **META2b: journal 5.** Ring commit in both orders, replay with
   data-check verification, deferred install and checkpoint in the
   simulator, with the two recovery phases, the epoch and the install
   floor ([commit and selection](#commit-and-selection)). The
   data-check prototype computes XXH64 digests, from code that meets the
   INTEGRITY1 constraints below or from a dependency reviewed under the
   [agent rules](AI_AGENT_RULES.md#rust-and-platform-boundaries). Crash
   matrix for metadata-only operations, data-check cases, the A1 restart
   cases and the restart rules of 2026-12-21. Format-2 `mkfs`. The
   [record](format2-journal.md) gives the results, the behavior after
   journal damage and the points for review.
3. **META2c: trees and data.** Inode, directory, mapping and orphan trees
   loaded on demand. Copy on write, unwritten blocks and the merging mapping
   query. FSCK for format 2. Linux mount behind an option. Remove the fixed
   tables on that path. Check the deterministic limits in both orders. The
   work has seven parts. The first four, [traversal and
   allocation](format2-trees.md), [inode and directory
   trees](format2-namespace.md), [file mappings](format2-mappings.md) and
   [orphans](format2-orphans.md), run in the simulator. The fifth is the
   [offline check](format2-fsck.md) with golden images, and the sixth the [crash
   matrix with real operations](format2-crash.md). The seventh is
   META2c.7: the [creation of symlinks](format2-namespace.md#symlinks),
   then the [opt-in mount](format2-mount.md).
4. **INTEGRITY1.** Digests and binding on the Linux path, verification on
   read, `check --data`, damage reporting, the integrity flag and
   `mkfs --no-integrity`. Implement XXH64 in safe Rust, usable without
   `std`, with bounded buffers; any dependency needs review. Add a faster
   CRC32C for metadata in safe Rust with no new dependency, such as
   slicing-by-8, and measure it against the bytewise table. Measure the
   XXH64 data digest separately, with CPU and write amplification, against
   the guardrails. Run the timed comparison of both commit orders and set
   the defaults. One-flush commits stay experimental until then. The [record](integrity1.md) gives the
   results and what is open.
5. **POSIX1.** Persist owners, modes, timestamps, birth time and
   generations. Add symlinks, device nodes, FIFOs and sockets. Enforce
   permissions in the mount. The [record](posix1.md) gives the results and
   what is open.
6. **Migration.** [Cancelled](#o6-legacy-cutover) on 2026-12-30. Nothing waits for it.
7. **POSIX2.** Extended attributes, ACLs and quotas within the
   reservations above.

KCORE1 then builds the kernel-facing core on format 2 only. It must settle
stable pages and verification before up-to-date folios
([data checksums in the kernel](#data-checksums-in-the-kernel)).

## Risks

- **Small synced writes.** COW logs more metadata blocks than today's data
  redo. Bytes at sync time may rise from 16 KiB to 20 KiB. If fewer
  flushes do not offset that, the measured options decide: the hybrid
  ([O1](#o1-overwrite-guarantee) B) or one-flush commits
  ([O5](#o5-journal-flushes-and-log-items)).
- **`fdatasync` after overwrites.** XFS and ext4 skip their log when an
  overwrite changes no allocation or size. Format 2 always commits, so it
  cannot match their `fdatasync` cost per overwrite. Only `NOCOW`, which is
  reserved, would remove the commit.
- **Data-check window.** With `DATA_CHECK`, an acknowledged transaction is
  lost only while it is the newest in its group. Its new data must be damaged
  before the group's next commit or checkpoint, and the system must restart
  before either happens. Replay then discards it with every operation that
  shared it, and reports the discard. Two-flush order would return `EIO` on
  the damaged blocks instead. Once a valid descriptor follows or a durable
  floor covers it, the transaction is safe against a data failure: replay
  installs it and reports the damaged blocks. On an idle group the window can
  last until the next `syncfs` or unmount, because no other checkpoint trigger
  fires. A checkpoint after an idle interval would close it. It is
  [decided](#decisions-of-2026-12-25), and the mount [runs
  it](format2-mount.md#checkpoints-mounts-and-recovery).
  The commit-order choice should weigh this window.
- **Fragmentation.** Random overwrites can leave one item per block.
  Large files then cost more metadata and lose sequential read speed until
  defragmentation exists.
- **COW on a full volume.** Overwrites fail without free space. The
  reserve size is an estimate. The data-check reuse rule keeps more blocks
  busy until the next checkpoint. The blocks that the newest transaction freed
  wait for the next commit in both orders.
- **Lost metadata writes.** These are detected only by FSCK
  ([O8](#o8-lost-metadata-writes)) until POWER1 is reviewed.
- **Codeword-shaped file data.** Under a CRC32C digest, blocks that end
  with their own CRC32C share one digest per binding, and lost or stale
  writes between such versions pass. [A1](#a1-review-follow-up), accepted
  on 2026-12-21, uses XXH64 instead. What remains is a chance collision,
  about 2^-64 per check, and no protection against deliberate forgery.
- **Discarded history.** Without durable retirement, a discarded
  transaction can return after a later write makes its check pass
  ([discarded history](#discarded-history)). R2, decided 2026-12-21,
  retires it with the final recovery tail. One lost block of that tail cannot
  bring it back. Losing both copies can ([tail fallback](#tail-fallback)).
- **Partial installation.** Without install evidence, damage after the
  acknowledgement can leave homes from a transaction that replay then
  discards ([install evidence](#install-evidence)). F1, decided 2026-12-21,
  covers installation with a floor record flushed before any home. The
  model found mixed homes only with a damaged tail slot, before tails had two
  copies.
- **Refusals.** A current-epoch chain conflict, a descriptor from a later
  epoch, a contradictory tail pair, gap evidence, missing covered history and a
  failed image in a covered transaction refuse the group. The cost is
  availability: transactions after the tail, possibly acknowledged, stay
  inaccessible until an offline salvage, which is later work.
- **Journal damage after acknowledgement.** A damaged descriptor or image of
  the newest acknowledged transaction can lose that transaction until the next
  commit or checkpoint. On an idle group that can take long. A checkpoint
  after 5 idle seconds, [decided](#decisions-of-2026-12-25) and implemented in the
  mount, shortens it. Damage to
  an older transaction refuses, which costs availability
  ([policy](#journal-damage-after-acknowledgement)).
- **Two lost blocks.** Faults outside the agreed scope, such as both copies of
  one tail, can still lose acknowledged history in silence.
- **fuse-iomap.** Kernel-direct reads bypass digest verification.
  Kernel-direct writes need the server to read data back to compute
  digests. Either way, FUSEIOMAP1 has extra cost or a stated gap.
- **Kernel data checksums.** Stable pages make stores wait for writeback,
  and no precedent for verified buffered reads through iomap was confirmed
  ([data checksums in the kernel](#data-checksums-in-the-kernel)). KCORE1
  must settle both.
- **Digest speed.** XXH64 has no measured cost on these paths. The faster
  safe CRC32C for metadata exists since [METAPERF1](metaperf1.md#crc32c). If
  the data digest misses the guardrails, integrity stays off by default.
- **Pinned memory.** Deferred install keeps up to `R` blocks per group in
  memory unless checkpoints run early.
- **Replay size.** This is now a rule. The probe refuses `J * N` above
  65,536 before replay, which caps replay reads at 256 MiB per volume, or
  512 MiB with `DATA_CHECK`. How long those reads take on slow media is not
  measured.
- **Scope.** This design replaces most of the on-disk code. The staged
  plan keeps every stage reviewable. The older formats are [gone](#o6-legacy-cutover) since 2026-12-30.
