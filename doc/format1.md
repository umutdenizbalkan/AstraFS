# AFS-FORMAT1 · Format 2 design candidate

**This is a design only.** No encoder, decoder, mount path or test
implements it. Existing images keep their current formats and behavior.
This document becomes the format freeze candidate once the owner settles
the [open decisions](#open-decisions). Implementation waits for the
[FSTESTS1 baseline](roadmap.md#mainline-track).

Format 2 stores metadata in on-disk trees that are loaded on demand. It
writes file data outside the journal and adds a digest for every 4 KiB
data block. It also persists POSIX attributes and reserves bounded space
for extended attributes and quotas. It keeps 4 KiB blocks, CRC32C, the redo
journal model, the [restart contract](crash-contract.md) and independent
group roots.

The sections follow the order of a review: scope, layout, behavior,
compatibility, decisions and then verification.

## Goals

- Keep all metadata on disk and load it on demand. Memory depends on
  configured caches and per-operation budgets. It does not depend on
  volume size, file count or directory size.
- Remove the fixed per-mount tables. The Linux mount currently admits
  [512 inodes and 256 open files](../platform/linux/src/workspace.rs).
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
- Authentication. CRC32C detects accidental damage. It does not resist
  forgery. fs-verity and dm-verity remain the route for authenticated data.
- Block sizes other than 4 KiB, big-endian layouts and case-insensitive names.
- Online resize, several devices and an external journal.
- In-place conversion of legacy images. [Migration](#migration) copies.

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

## Conventions

- Integers are little-endian and unsigned unless marked signed. There is
  no endianness flag. Hosts decode fields explicitly.
- A block is 4,096 bytes. Block addresses are absolute `u64` device block
  numbers.
- CRC32C is the [existing function](../core/src/checksum.rs): reflected
  Castagnoli polynomial `0x82f63b78`, initial value and final XOR all ones.
  It maps `"123456789"` to `0xe3069283`.
- Each metadata block stores the CRC32C of bytes 0..4092 at byte 4092,
  as all current formats do.
- Reserved bytes are zero. Decoders reject a nonzero reserved byte. A
  later feature flag can assign meaning to reserved bytes.
- A failed check returns a typed corruption error with the structure,
  block address and field. Arithmetic on decoded values is checked.
- "Generation" means a journal sequence number unless stated otherwise.

## Volume layout

```text
block 0             volume header, copy 0
block 1             volume header, copy 1
block 2 .. B        groups 1 ..= N, boundaries as in GROUP1

group g: start s, end e, size G = e - s
s                   anchor
s+1, s+2            journal tail records A and B
s+3 .. s+J          journal ring, J - 2 blocks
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
8       4     version                   2. 0 and 1 go to the legacy decoders.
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
84      4     journal blocks J          512 ..= 65,536
88      16    directory hash key        any value, random at format time
104     1     metadata checksum         1 (CRC32C)
105     1     data digest algorithm     1 if INTEGRITY is set, else 0
106     2     inode record size         256
108     20    reserved                  zero
128     64    label                     bytes after the first zero byte are zero
192     64    reserved                  zero
256     3072  group rows                64 rows of 48 bytes; rows >= N all zero
3328    764   reserved                  zero
4092    4     CRC32C                    over bytes 0..4092
```

The probe keeps the [v0 rules](v0.md#read-only-probe). It checks the CRC
before any field. A blank or bad-checksum copy allows degraded use of
the other copy. Any other mismatch between valid copies refuses the
image. The comparison skips the copy address and CRC.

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
| incompat | 0 | `INTEGRITY` | Written extent items carry per-block digests |
| incompat | 1 | `XATTR` | Inode attribute forks may be nonzero. Reserved for POSIX2 |
| incompat | 2 | `NOCOW` | Inode flag `NOCOW` is allowed. Reserved for [O1](#o1-overwrite-guarantee) |
| incompat | 3 | `DELTA_LOG` | Byte-range journal items. Reserved, undefined |
| incompat | 4 | `DATA_CHECK` | Journal data-check entries. Reserved, undefined |
| ro_compat | 0 | `QUOTA` | Quota tree and nonzero project IDs. Reserved for POSIX2 |

Format 2 defines no compat bits. Compat bits are for hints that older
code can ignore safely. A reader that finds an unknown incompat bit
refuses with the hexadecimal value of the unknown bits. A reader that finds
an unknown ro_compat bit allows inspection, check and read-only mounts.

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
56      8     reserved      zero
64      4028  body          type-specific
4092    4     CRC32C        over bytes 0..4092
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

A decoder checks the envelope in this order: CRC, magic, address, volume
ID, group, level, flags, count, owner, generation and reserved bytes. It
checks the body only after the envelope passes. The caller states the
expected magic, owner and level. A block that is valid but not the
expected one is corrupt in that position.

Parents do not store child generations or checksums
([D9](#d9-block-envelope-and-parent-pointers)). The envelope detects
misdirected writes, blocks from another volume or group, and torn writes.
It does not detect a lost write of a whole metadata block. FSCK cross-checks
cover that case.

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
120     8     free blocks         advisory; exact after a clean unmount
128     8     reserve blocks      withheld from ordinary allocation; < G
136     3956  reserved            zero
4092    4     CRC32C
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
record space is zero.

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
| Parent walk to the root | at most the anchor's directory count | a longer walk proves a cycle |
| Journal replay | at most J blocks per group | ring size |

An inode tree of four full levels holds 237,198,765 inodes
(`15 * 251^3`). Half-full nodes need five levels for 10^8 inodes. These
figures are capacity calculations, not measurements. An insertion that
would need a ninth level fails with `ENOSPC`.

## Inodes

Inode records are 256 bytes. Each record has its own CRC32C so that a
later journal can log single records.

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
104     8     change counter        increments on every change; NFS change attribute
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
252     4     CRC32C                over bytes 0..252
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
24      8     reserved                zero
32      4n    digests                 only for written items with INTEGRITY
```

The key is the logical block `l`. Items in one leaf satisfy
`l(i) + n(i) <= l(i+1)` and `l + n <= 2^51`. The payload length is
`32 + 4n` for a written item with `INTEGRITY`, otherwise 32. Two adjacent
items merge only when they are contiguous, have the same state and share an
allocation generation.

Items may lie beyond the file size. Reads stop at the size.
Preallocation beyond the end is unwritten. A truncate frees whole blocks
past the new size. Extending a file over a partial tail block first
rewrites that block with zeros past the old size.

### Mapping query

```text
map(inode, byte offset, length, intent) ->
    kind     Data | Unwritten | Hole | Eof    (Delalloc in memory only)
    offset   start of the returned range, at or below the requested offset
    length   bytes, never past an item boundary or the end of file
    physical first device block for Data and Unwritten
    sequence the inode's mapping sequence number
```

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

Summary blocks are derived data and are never logged. A checkpoint
writes them with the homes. Replay recomputes the entries of every bitmap
block it installs. A summary that disagrees with its bitmap block is
rebuilt from the bitmap and reported. An allocation reads the summary, then
one bitmap block.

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
`O_TMPFILE` inodes start as orphans. A writable mount reclaims orphans after
replay in bounded background transactions. A read-only mount leaves them
in place and reports them.

## Journal version 5

Each group has its own journal. Blocks `s+1` and `s+2` hold tail
records A and B. The ring holds transactions in positions `s+3 ..
s+J`, and positions wrap. A transaction is one descriptor followed by
`n` images in consecutive ring positions.

### Tail record

```text
Offset  Size  Field             Rule
0       64    envelope          AFS2JTAL; address s+1 for A, s+2 for B;
                                generation = checkpoint sequence c
64      8     checkpoint count  k >= 1; A holds even k, B holds odd k
72      8     next position     ring position of descriptor c + 1
80      4     chain             CRC32C of descriptor c; 0 when c = 1
84      4     flags             bit 0 clean: summaries and free count exact
88      4004  reserved          zero
4092    4     CRC32C
```

Format writes B with `k = 1` and `c = 1` and zeroes A. All transactions
up to `c` are installed at their homes. Each checkpoint increments `k`,
so it always overwrites the older copy. The parity of the sequence `c`
cannot select the slot: two checkpoints in a row may both end on an even
sequence, and the second would overwrite the only recent tail.

### Descriptor

```text
Offset    Size  Field       Rule
0         64    envelope    AFS2JDSC; address = ring position;
                            generation = transaction sequence; count n = 1 ..= 250
64        4     chain       CRC32C of the previous descriptor, or the tail's chain
68        12    reserved    zero
80 + 16i  8     home i      anchor, bitmap or dynamic area; unique in the transaction
88 + 16i  4     image CRC   CRC32C of the whole 4,096-byte image
92 + 16i  1     kind        1 metadata image, 2 data image
93 + 16i  3     reserved    zero
4092      4     CRC32C
```

A metadata image must also pass the envelope check. Its address must equal
the home and its generation must equal the transaction sequence. Its group
must be this group and its magic must be a loggable type: anchor, bitmap
or tree node. A data image has no envelope. Its digest is in an extent
item logged in the same transaction. Kind 2 exists only for the hybrid
policy in [O1](#o1-overwrite-guarantee).

### Commit and selection

A transaction is committed when its descriptor and all images are
durable. The writer issues them together and then flushes once. It writes
the next transaction only after that flush returns. Restart:

1. Read both tail records. A valid copy passes the CRC, the envelope and
   the parity rule for `k`. If no copy is valid, refuse, unless both blocks
   are blank (not formatted). If both copies are valid, use the larger
   `k`. The other copy must hold `k - 1` and a sequence no larger than `c`.
2. From `next position`, read descriptors in order. Each must pass its
   checks, carry the next sequence and chain to the previous descriptor.
   Every image must match its CRC and pass its own checks.
3. Stop at the first descriptor that fails. If a descriptor is valid but an
   image fails, discard that transaction. Refuse if a valid descriptor
   with the next sequence chains to the discarded one.
4. Stop after `J - 2` ring blocks in any case.
5. Install the images of every accepted transaction in order. Recompute
   the summaries of the installed bitmap blocks. Flush, write the next tail
   record, then flush.

Replay never trusts a home block. It overwrites homes with complete
images. Repeating an interrupted replay applies the same images again.

### Install and checkpoint

Installation is deferred and batched. A checkpoint writes the homes of
all committed transactions, including summaries, and flushes. It then
writes the tail record for the newest installed sequence and flushes.
Ring space before the new tail becomes reusable only after that flush. A
torn tail write therefore falls back to the previous tail, whose ring
contents are still intact. A checkpoint runs when the ring passes half
full, at `syncfs`, at unmount, and when pinned memory reaches its budget.

A block whose image is still in the live ring cannot receive direct file
data until a checkpoint moves the tail past that image. Otherwise replay
could overwrite newer file data with an older image. The rule needs only
in-memory tracking, so the journal has no revoke records.

## Data writes

Data never needs the journal. Format 2 has three write paths.

| Target range | Path | Published after the data flush |
| --- | --- | --- |
| Hole or past the end | Write fresh blocks | Written items, digests, bitmap, size |
| Unwritten | Write the blocks in place | Conversion to written, digests |
| Written | Copy on write to fresh blocks | New items, digests, bitmap; old blocks freed |

The writer submits the data, flushes, and then commits the mapping and
digests. A synced operation therefore costs two flushes: one for data and one
for the journal. Freed blocks stay busy in memory until the freeing
transaction is durable. A partial-block write reads the block, merges the
bytes and writes a complete block. Direct I/O must be aligned to 4 KiB.

A write larger than one transaction budget becomes a sequence of chunks,
and each chunk is atomic. After a crash, a prefix of the chunks may survive.
A completed `fsync` covers every chunk.

### Effects of copy on write

- **Overwrite atomicity.** Every block in one transaction switches from
  old to new together. This keeps today's per-transaction guarantee,
  which currently relies on data redo. Any weaker guarantee is
  [an owner decision](#o1-overwrite-guarantee).
- **Fragmentation.** Random small overwrites split extents. In the worst
  case a file has one item per block. Allocation prefers the block next to
  the logical neighbors. Writeback clusters adjacent dirty blocks.
  Defragmentation is later work.
- **Free space.** An overwrite needs a free block until its transaction
  commits. A full group fails overwrites with `ENOSPC` unless the reserve
  covers them. Deletion uses the reserve.
- **Write amplification.** Large writes no longer write data twice. Small
  synced overwrites log three metadata blocks and a descriptor. See the
  [guardrails](#performance-guardrails) for the estimates.
- **Crash contract.** Two new barriers appear, a data flush and a ring
  commit. Install and checkpoint move out of the operation. See
  [crash states](#crash-states).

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
applies when `INTEGRITY` is set.

### Digest and binding

```text
digest = CRC32C(binding || block)                  block is all 4,096 bytes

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

The allocation generation is the sequence of the transaction that
allocated the physical range. A block read under the wrong inode, offset,
physical address, volume or allocation fails its digest. Stale content
fails too, for example after a lost data write into a reused block.

### Publication

The digest is stored in the extent item. The item, its digest and the
bitmap change are in the same transaction. That transaction commits only
after the data flush. This also covers overwrites, which today skip catalog
publication in version 3. A crash never exposes a digest without its data.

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
- **Replay.** Replay installs metadata images, including digests. Their
  data was flushed before the commit. A data image of the hybrid policy
  is installed with its digest.
- **Offline check.** `check --data` verifies every written block through
  its mapping. Without `--data`, the check verifies that items, digest
  counts and allocation generations are structurally valid.
- **Scrub.** A later online scrub reads at a bounded rate through the
  same mappings and reports damaged ranges.
- **fuse-iomap.** Under FUSEIOMAP1 the kernel reads file data without
  the server. Reads through that path would skip verification. That
  milestone must keep reads through the server for verified files, or
  state the gap. See the [risks](#risks).

### Algorithm and CPU cost

CRC32C has hardware support on x86 and arm64 and is already used in the core.
It uses 4 bytes per block. It detects every burst error of up to 32 bits and
misses random damage with probability 2^-32 per block. It is linear, so it
does not resist deliberate forgery. Authentication stays out of scope.

The core's bytewise table CRC needs about 6 µs per 4 KiB block at
3 GHz. This is an estimate: one dependent table load per byte at roughly
4–5 cycles. It would add about 4% to the 158.42 µs mounted first read in
[PERF3](perf3.md). A slicing-by-8 table in safe Rust should be several
times faster, and the kernel's `crc32c()` uses hardware instructions. Both
figures are estimates. INTEGRITY1 measures them.

### Space accounting

Digests count as metadata and are charged to the file's `blocks`.
A contiguous file needs about 4.7 bytes of items per 4 KiB data block
(0.11%). A file with one item per block needs about 49 bytes (1.2%).
Both are calculations for full leaves. Half-full leaves double them.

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
  `J - 2` per group. A checkpoint starts when the pin budget is reached.
- One operation holds at most its transaction budget, 250 blocks, plus the
  path buffers of the trees it uses.
- Open inodes are bounded by the inodes the kernel references. Format 2
  has no fixed inode or open-file table.
- Replay holds one transaction, at most 251 blocks per group, or two
  buffers if it re-reads images to install them.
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
| File size | 2^63 - 1 bytes |
| Extent item | 2^21 blocks; 64 blocks for a written item with `INTEGRITY` |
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
`2h` blocks and frees at most `h`. Each new or freed range touches at most two
bitmap blocks. These are bounds, not measurements.

| Operation | Logged blocks at most |
| --- | ---: |
| Create, mknod, mkdir or inline symlink | 54 |
| Long symlink | 56, plus one data block outside the log |
| Link | 28 |
| Unlink or rmdir | 53 |
| Rename that replaces a target in another directory | 81 |
| Attribute change | 1 |
| Write, fallocate or unwritten conversion chunk | 98 |
| Truncate or orphan reclamation step | 195 |
| Final inode removal | 49 |
| Extended attribute change, reserved for POSIX2 | 60 |

A write chunk shrinks until it touches at most 32 mapping leaves and 48
bitmap blocks. A truncate step frees until it touches at most 32 leaves and
128 bitmap blocks. Operations join a running transaction while the sum of
their reservations stays at or below 250. The ring holds at least two
maximal transactions because `J >= 512`.

### Recovery bounds

Per group, replay reads at most `J` blocks and writes at most `J - 2`
homes and `S` summary blocks. A mount then reads `S` summary blocks for the
free count. For the default journal, that is about 4 MiB of reads before
summaries. Orphan reclamation is not part of mount. Admission limits must
cap `J` and the group count. A hostile image with 64 groups and the maximum
journal would otherwise ask for 16 GiB of replay reads.

### Crash states

The table uses the [restart contract](crash-contract.md#what-can-survive)
for one synced overwrite. O is the old file and N the new file.

| Barrier | None of this barrier's writes persist | All persist | Interrupted persistence |
| --- | --- | --- | --- |
| Reopen: replay, then tail | Old or Redo, as found | Installed | Repeated replay yields the same state |
| Data to fresh or unwritten blocks | Old | Old | Old. Free and unwritten blocks may hold any bytes |
| Ring commit: descriptor and images | Old | Redo | Old if any image of the newest transaction fails. Refuse if a valid transaction follows a discarded one |
| Install homes (deferred) | Redo | Redo | Redo overrides any mixture |
| Tail record (deferred) | Redo | Installed | Redo from the older tail. Refuse if neither tail is valid |
| Caller sync | Installed or Redo | Installed or Redo | No barrier remains for an operation already committed |

An operation is acknowledged after the ring commit flush. A failed data or
commit flush stops the group writer, as today. Redo can now cover many
transactions. META2 derives a new [regression gate](crash-contract.md#regression-gate)
count from this table and the operation set in the [verification plan](#verification-plan).

## Untrusted images

Every structure above lists its checks. These rules apply to all of
them.

- Check the CRC before any field and the envelope before the body.
- Size every buffer from fixed per-block maxima, never from an on-disk
  count. Multi-block structures use fallible reservation and fail with a
  resource error.
- Count every step. Use the bounds in [traversal bounds](#traversal-bounds)
  and admission limits for `J`, the group count and FSCK memory.
- Return a typed error. Mounts stop writing to a group after a metadata
  error. Data digest errors fail only the affected reads.

| Structure | Fuzz target |
| --- | --- |
| Volume header and group rows | `format2_header` |
| Group anchor | `format2_anchor` |
| Internal node | `format2_node` |
| Inode leaf and records with forks | `format2_inode` |
| Directory leaf | `format2_dir_leaf` |
| Mapping leaf and inline items | `format2_extent_leaf` |
| Orphan leaf | `format2_orphan_leaf` |
| Bitmap and summary | `format2_bitmap` |
| Tail records, descriptors and replay selection | `format2_journal` |
| Multi-block lookups, scans and parent walks | `format2_tree_walk` |
| Attribute leaf and inline entries, reserved | `format2_xattr` |
| Legacy images into the migration planner | `format2_migrate` |

The existing targets in [fuzz](../fuzz/fuzz_targets) keep covering the
legacy formats.

## FSCK and repair

[FSCK](fsck.md) stays read-only and keeps its exit codes. For format 2
it checks:

- both header copies, group rows and feature bits;
- tail records and the ring, reporting clean, replay required or refusal;
- each anchor, then every tree with its height, key ranges, counts and
  envelopes;
- every inode against the type table, fork rules and record CRC;
- every directory entry: key from the name, type, target, link counts,
  directory parent and reachability from the root without recursion;
- the orphan tree against link counts and truncate cursors;
- mapping items for ranges, states, digest counts and allocation
  generations;
- exclusive ownership of every group block by a fixed region, a tree
  block, an extent or the free bitmap, reporting leaks and double use;
- summaries and the free count against the bitmap;
- with `--data`, every data digest; damage exits with `corrupt` (4).

[Repair](repair.md) keeps preview by default and `--apply`. Format 2 adds:

- header restoration from the valid copy, with the copy address corrected;
- validated replay through journal version 5;
- summary and free count rebuild from the bitmap;
- bitmap rebuild from ownership, only when every tree validates;
- offline orphan reclamation.

Rebuilding damaged trees from typed blocks, reconnecting unreachable
inodes and detaching damaged data are later work. The envelope's type,
owner and generation fields make that salvage possible.

## Migration

### Existing versions

This inventory follows the code in [header.rs](../core/src/header.rs),
[group.rs](../core/src/group.rs), [record.rs](../core/src/journal/record.rs),
[catalog.rs](../core/src/metadata/catalog.rs) and [pages.rs](../core/src/metadata/pages.rs).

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

Legacy writes remain supported until the [cutover decision](#o6-legacy-cutover).
A kernel driver never supports legacy formats.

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

### D5 Data write strategy

**Chosen:** copy on write for written blocks, in place for unwritten
blocks and fresh blocks for holes. Data is flushed before the commit.

- Data redo for every write (current): rejected as the only path. It
  writes data twice and limits a transaction to 32 data blocks on Linux.
  It remains an option for small overwrites in [O1](#o1-overwrite-guarantee).
- In-place overwrite with digest intents: not chosen. It is weaker and
  needs another barrier ([O1](#o1-overwrite-guarantee)).
- In-place overwrite without digests: reserved as `NOCOW` for the owner.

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
commit uses one flush. Install and checkpoint are batched.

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
owner, level and generation. CRC32C stays at byte 4092 as in all current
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
inode.

## Open decisions

The owner must decide these. Do not decide them silently in an
implementation.

### O1 Overwrite guarantee

- **A. Copy on write always.** Keeps per-transaction atomicity.
  Fragments files under random overwrites. Logs three metadata blocks and
  a descriptor per small synced overwrite.
- **B. Hybrid.** Synced overwrites of at most a few blocks go through the
  journal as data images with their digest. Larger writes use COW. This
  keeps atomicity and avoids fragmentation for small writes. Small writes
  pay a deferred home write.
- **C. In place with digest intents.** Logs old and new digests before the
  data write. In-flight blocks may tear. Needs an extra flush.
- **D. `NOCOW` files without digests.** An opt-in per file. No integrity
  for those files and no atomic overwrite.

**Recommendation:** A as the default and B behind measurements in META2.
Keep D reserved until the owner wants it. Reject C.

### O2 Integrity default

- On for new images: consistent with mounting untrusted media safely.
  Costs CPU per block and about 0.1–1.2% space.
- Opt-in: faster default, weaker positioning.

**Recommendation:** on by default once the INTEGRITY1 guardrails pass.

### O3 Digest algorithms

- CRC32C only.
- Reserve an 8-byte algorithm such as xxHash64 for lower miss rates.

**Recommendation:** CRC32C only. The algorithm byte and an incompat bit
can add another later.

### O4 Directory hash key

- One key per volume: simple, one value in the header.
- One key per directory: limits a leaked key to one directory, costs 16
  bytes per directory.
- Unkeyed hash: predictable buckets.

**Recommendation:** one key per volume. The bucket cap already bounds the
work.

### O5 Journal flushes and log items

- Two flushes per synced operation: data, then commit.
- One flush with data-check entries: replay reads and verifies new data
  blocks. Needs `DATA_CHECK` and longer recovery.
- Byte-range items (`DELTA_LOG`): smaller logs, replay depends on homes.

**Recommendation:** freeze with two flushes and whole-block images. Test
the others only if the guardrails fail.

### O6 Legacy cutover

- Keep legacy writes indefinitely: no disruption, two engines to maintain.
- Read-only after migration ships: one writable engine.

**Recommendation:** make legacy images read-only one release after
`astrafs migrate` and META2 pass their gates.

### O7 Inode record size

- 256 bytes: 15 per leaf, a 112-byte fork area.
- 512 bytes: room for inline ACLs and security labels, 7 per leaf.

**Recommendation:** 256 bytes. The header field allows 512 behind an
incompat bit.

### O8 Lost metadata writes

- Accept detection by FSCK only, as XFS and ext4 do.
- Add parent generations and log every path to the root.

**Recommendation:** accept FSCK detection. Revisit if POWER1 finds lost
writes.

## Verification plan

The milestones that implement format 2 add these checks. FORMAT1 adds
none.

- **Crash matrix.** In the simulator, interrupt each barrier with none,
  all and every prefix and torn subset. Cover create, write into a hole,
  COW overwrite, unwritten conversion, rename with replacement, unlink
  while open, truncate steps, mkdir and a long symlink. Interrupt replay
  repeatedly. Compare every outcome with [crash states](#crash-states).
- **Fault injection.** Inject I/O errors and failed flushes at each
  barrier. Add torn writes at 512-byte granularity, misdirected writes,
  dropped data writes, stale ring blocks from an earlier lap and bit flips
  in every structure.
- **Fuzzing.** Run every target in [untrusted images](#untrusted-images)
  in the test workspace. Check for no panic, bounded allocation, bounded
  steps and typed errors.
- **Model tests.** Compare each tree kind with an ordered map through
  splits and merges. Compare allocation with a bitmap model and the
  namespace with a model of links and cycles. Compare mappings with a
  block model covering holes, unwritten blocks, COW and tails. Show that a
  digest fails after moving a block to another inode, offset or allocation
  generation.
- **Golden images.** Check in small images: fresh, populated, and each
  feature combination. Record expected block bytes and check output. Keep
  legacy images for migration. A future kernel decoder must accept the
  same images.
- **FSCK cases.** Violate each decoder rule once. Add double ownership,
  leaks, link count errors, orphan mismatches, wrong keys, cycles,
  digest damage, stale allocation generations, summary drift and ring
  contradictions.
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

### Deterministic limits

These run in the simulator, in CI, with integrity on.

| Synced operation | Flushes at most | Bytes at sync time at most | Basis |
| --- | ---: | ---: | --- |
| 4 KiB COW overwrite | 2 | 20 KiB | data, descriptor, mapping leaf, bitmap block, inode leaf |
| 4 KiB hybrid overwrite (O1 B) | 2 | 16 KiB | descriptor, data image, mapping leaf, inode leaf |
| 128 KiB overwrite | 2 | 144 KiB | 32 data blocks plus four log blocks |
| Rename in one directory | 2 | 16 KiB | descriptor, directory leaf, up to two inode leaves |

Deferred home writes are counted and reported separately. In the worst
case they add one home write per logged metadata block. Repeated changes to
a hot block share one home write per checkpoint.

### Timed limits

Run in the PERF1 guest with both builds, or on PERF5 hardware. Use
matched trials and counters off.

| Workload | Must not fall below | Expected | Basis of the expectation |
| --- | --- | --- | --- |
| First random 4 KiB read, integrity off | 0.95 × v3 | about 1.0 × | same read path once the mapping is cached |
| First random 4 KiB read, integrity on | 0.90 × v3 | about 0.96 × | about 6 µs of CRC on 158.42 µs |
| 4 KiB overwrite and `fsync` | 1.0 × v3 | about 2.0 × | `1 / (0.171 + 0.829 * 2/5)` with constant flush cost |
| 128 KiB overwrite and sync | 1.0 × v3 | above 1.0 × | fewer flushes and 45% fewer bytes; no flush share measured |
| Rename and directory sync | 1.0 × v3 | about 1.7 × | `1 / (0.308 + 0.692 * 2/5)` |
| Peak memory, 1,000 versus 1,000,000 files | difference within the cache budget | | on-demand metadata |

The expected values are estimates. They assume that the time per flush
does not change. They are not results. The XFS ratio is reported for each
workload. Format 2 alone is not expected to close it.

## Implementation plan

FSTESTS1 runs first. Each stage below is a separate review with its own
tests. No stage changes the default format until its guardrails pass.

1. **META2a: codecs.** Envelope, header version 2, anchor, nodes,
   leaves, bitmap, summary and journal 5 records. Add fuzz targets and
   golden vectors. Nothing mounts.
2. **META2b: journal 5.** Ring commit, replay, deferred install and
   checkpoint in the simulator. Crash matrix for metadata-only operations.
   Format-2 `mkfs`.
3. **META2c: trees and data.** Inode, directory, mapping and orphan trees
   loaded on demand. Copy on write, unwritten blocks and the mapping query.
   FSCK for format 2. Linux mount behind an option. Remove the fixed
   tables on that path.
4. **INTEGRITY1.** Digests, binding, verification on read, `check
   --data`, damage reporting and the integrity flag. Measure CPU and
   write amplification against the guardrails.
5. **POSIX1.** Persist owners, modes, timestamps, birth time and
   generations. Add symlinks, device nodes, FIFOs and sockets. Enforce
   permissions in the mount.
6. **Migration.** `astrafs migrate` with a compare mode, then the legacy
   cutover chosen in [O6](#o6-legacy-cutover).
7. **POSIX2.** Extended attributes, ACLs and quotas within the
   reservations above.

KCORE1 then builds the kernel-facing core on format 2 only.

## Risks

- **Small synced writes.** COW logs more metadata blocks than today's data
  redo. Bytes at sync time may rise from 16 KiB to 20 KiB. If fewer
  flushes do not offset that, O1 B or O5 must change the design.
- **Fragmentation.** Random overwrites can leave one item per block.
  Large files then cost more metadata and lose sequential read speed until
  defragmentation exists.
- **COW on a full volume.** Overwrites fail without free space. The
  reserve size is an estimate.
- **Lost metadata writes.** These are detected only by FSCK
  ([O8](#o8-lost-metadata-writes)).
- **fuse-iomap.** Kernel-direct reads bypass digest verification.
  Kernel-direct writes need the server to read data back to compute
  digests. Either way, FUSEIOMAP1 has extra cost or a stated gap.
- **CRC speed.** The core's CRC is bytewise and unsafe-free. Without a
  faster safe implementation, integrity costs more CPU than the estimate.
- **Pinned memory.** Deferred install keeps up to `J - 2` blocks per group in
  memory unless checkpoints run early.
- **Hostile parameters.** A large `J` and many groups raise replay work.
  Admission limits must cap them before replay.
- **Scope.** This design replaces most of the on-disk code. The staged
  plan keeps every stage reviewable, and legacy formats stay unchanged
  until migration passes.
