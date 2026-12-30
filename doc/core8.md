# AFS-CORE8 paged catalog

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

This page describes full snapshots. See [CORE9](core9.md) for version 3
incremental writes and the rules for inheriting earlier page generations.

## Format decision

Keep the v0 volume headers. The format discriminator lives in both
journal controls. Version 1 keeps the existing compact format, even for
raw groups that reserve several metadata homes. Version 2 explicitly
reserves five metadata homes and requires at least six log slots.
Older readers reject version 2 at journal open. Header probe alone says
nothing about filesystem compatibility. Never promote or downgrade an
existing image in place.

## Publication and reuse

Use a fixed root followed by four fixed page homes. Each transaction
contains all changed data, then a dense prefix of one to four catalog
pages in ascending order, then the root. Commit every active page even
on data-only changes. The root generation equals the journal sequence.
All metadata homes remain outside the file allocator for the entire life
of the image. One writer, one outstanding transaction, no old readers.

The durable commit descriptor publishes the entire new set. Home updates
only start after its flush. The old checkpoint remains authoritative until
publication. After publication a pending log is the only source of the
new snapshot. Recovery validates it in private buffers before any fence,
home write or checkpoint. A clean checkpoint binds the installed root by
checksum. Never combine generations or fall back to a stale root on error.

After shrinking, pages beyond the selected page count are unreachable.
Leave those bytes alone. A later growth initializes each reused page in
full, under a new sequence. The next writer may reuse the log only after
the checkpoint flush or the existing reopen fence. Inactive pages never
supply data blocks. File block reclamation and open-unlinked lifetimes
follow [CORE7](files.md). This is full-snapshot redo. Incremental updates,
shared pages, parallel readers and migration need separate protocols.

## Using the format

`FileSystem::format_paged` and `astrafs_linux::format_paged` require a
fresh image. Existing `format` calls keep version 1. Both formats share
the inspection, reopen and mount entry points. On Linux, try the following
commands in an empty test directory.

```sh
cargo build --locked -p astrafs-linux
target/debug/astrafs format paged.afs 128 --paged
target/debug/astrafs inspect paged.afs
```

The 128-block example has 38 payload slots, root block 42, page homes
43 through 46 and 81 data blocks starting at 47. Both Linux formatters
reserve 33 data slots for a 128 KiB request with a misaligned start.
The minimum paged image has 48 blocks. Use the [Linux guide](linux.md)
for mounting and unmounting.

## Byte layout

All offsets below are inclusive and all integers are little-endian. The
[version 1 control layout](journal.md#experimental-layout) still applies
with the following version 2 changes.

- Both control versions at bytes 8–9 are 2. Metadata block count is five.
  The log has 6–251 slots. Both controls must describe the same layout.
- In nonzero commits, data entries still checksum all 4096 bytes. Each
  metadata entry stores CRC32C of bytes 0–4091. The decoder separately
  compares the embedded CRC at bytes 4092–4095. Including the trailer in
  the outer checksum would give valid CRC codewords a constant residue.
- The final entry selects the root. Checkpoint bytes 64–67 hold its
  CRC32C as a u32, with zero entry count and zero remaining padding.
  Sequence zero has no root and stores zero. Equal complete sequences must
  agree on the root checksum. The [prefix tear rules](journal.md#ordering-and-failures)
  still apply. A torn control never supplies the selected checksum.

### Root

| Bytes | Meaning |
| --- | --- |
| 0–7 | ASCII `AFSROOT2` |
| 8–15 | Nonzero journal sequence, also the snapshot generation |
| 16–31 | Volume ID |
| 32–95 | Eight u64 fields from the [compact catalog](journal.md#metadata-catalog), from next inode ID through volume block count |
| 96–103 | Root home block, exactly 4 plus the journal capacity |
| 104–111 | Active page count, 1 through 4 |
| 112–119 | Total used record bytes across all pages |
| 120–127 | Volume header generation |
| 128–4091 | Active 16-byte page references followed by zeros |
| 4092–4095 | CRC32C over bytes 0–4091 |

Each reference contains a u64 home, u32 page checksum and four zero bytes.
Reference i must name root home + 1 + i, starting at i = 0. The page
count must equal the record byte count rounded up to units of 4028.
The reader checks the entire root before issuing any clean page reads.

### Record page

| Bytes | Meaning |
| --- | --- |
| 0–7 | ASCII `AFSPAGE2` |
| 8–31 | Snapshot generation and volume ID as in the root |
| 32–39 | Root home block |
| 40–47 | Zero-based page index |
| 48–55 | Used body bytes, 4028 except possibly on the final page |
| 56–63 | Volume header generation |
| 64–4091 | Packed records followed by zero padding |
| 4092–4095 | CRC32C over bytes 0–4091, also stored in the root reference |

Concatenating the used bodies gives the version 1 inode, name, mapping and
free-run records in the same order, without the compact header, trailer
or padding. Any field may cross a page. The declared records must consume
exactly the declared bytes. The [reader](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/recovery.rs)
decodes across borrowed slices and keeps the original images intact for replay.

## Bounds and recovery

The maximum record budget grows from 3,996 to 16,112 bytes. Limits apply
to the whole snapshot. [RecoveryLimits::default](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/recovery/limits.rs)
uses the paged maxima. Compact decoding still enforces its original
physical limits. `RecoveryLimits::V0` remains available as a stricter
policy. The independent paged maxima are 335 inodes, 895 entries, 16,112
name bytes, 402 file mappings, 1,007 free runs and 334 directory edges.
Sharing space and semantic checks reduce the attainable combinations.

- After reading the controls, clean inspection reads one root and at most
  four pages into caller buffers. The root has one level of fixed references.
  There is no recursive page traversal. The parent walk uses bounded
  local slot numbers. Physical overlap checks still compare pairs of runs.
- Pending inspection rereads the descriptor and at most 251 payloads,
  subject to the caller's redo budget. It verifies the exact metadata
  suffix and all page bindings, even if the old homes appear intact.
  On refusal, neither inspection nor filesystem recovery writes or flushes.
  Raw `Journal::begin` and `Journal::replay` return `FilesystemRequired`
  on paged images. Use filesystem operations and `Journal::recover`.
- File sessions need two compatible [metadata banks](files.md#buffer-sizing-and-limits)
  and at least five image buffers, or more if pending replay requires them.
  With W buffers and capacity C, reserve five slots before staging data.
  Each write can touch up to `min(W, C) − 5` data blocks. Only active pages
  are written. A catalog overflow aborts the private draft. No transaction
  commits a partial catalog.
- The Linux workspace preallocates fixed banks before parsing either format.
  Each has six index pages, 512 inode slots, 895 names, 512 mappings and 513
  free runs. A valid partition has at most one more free run than mappings.

## Verification

The [simulator suite](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged.rs) compares
independently encoded bytes, fills all four pages, reuses an inactive
tail, exercises an unlinked open file and tests 301 links, a 100-level
path and 128 sparse mappings. It rejects resealed invalid records, wrong
page references, mixed versions, stale checksums and incomplete redo
before installation. The growth fixture splits a mapping across pages and
checks the complete namespace and data after two durable reopens.

Its 22-call update and 18-call replay traces exercise I/O errors and cuts
before and after every call, plus nine prefix lengths for each of the 15
writes. Four interrupted flush schedules cover selected sector mixtures.
These checks use the [simulator guarantees and exclusions](v0.md#limits).
Checksums do not authenticate an image. Keep using private disposable
images. Physical power-loss qualification remains open.

The [Linux image test](../platform/linux/tests/images.rs) exercises a
misaligned 128 KiB write with four active pages. The [mounted test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted.rs)
grows and shrinks the namespace across cache modes. The
[paged property test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/fuzz/fuzz_targets/paged.rs) varies name length
and cuts around the publish flush. Run the [HARDEN3 commands](harden3.md#evidence)
with `paged` added to the target list.
