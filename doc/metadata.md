# AFS-CORE4 inodes, directories and file extents

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

[Metadata](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata.rs) owns the live namespace, a CORE3 inode
index, file mappings and a single CORE2 free map. It borrows all storage,
uses no heap and issues no device calls. Mutations need exclusive access.

**Only initialize a known empty volume.** The two [v0 headers](v0.md) contain
no metadata root or allocation state. A successful probe cannot authorize
reinitialization. Flushing payloads alone leaves names and mappings volatile.
For a fresh [journaled group](journal.md), use `for_empty_group` to reserve
the log and metadata homes. Work on a private draft and stage its catalog
alongside the changed blocks. For existing groups, use
[filesystem recovery](recovery.md) to rebuild the live namespace.

## A sparse file

This example uses a zeroed byte array as the data device. Logical block 0
starts as a hole. After truncation, only seven bytes of block 1 are visible.
Growing the file again leaves the rest hidden.

```rust
use astrafs_core::{
    BLOCK_SIZE, Geometry, InodeId, InodeSlot, Mapping, Metadata, MetadataError, TreePage,
};

fn main() -> Result<(), MetadataError> {
    let mut device = [[0u8; BLOCK_SIZE]; 6];
    let mut pages = [TreePage::<u64, 4>::default()];
    let mut inodes = [InodeSlot::default(); 4];
    let mut entries = [None; 4];
    let mut mappings = [None; 3];
    let mut free = [None; 4];
    let mut scratch = [None; 4];
    let mut fs = Metadata::for_empty_volume(
        Geometry::new(6).unwrap(), &mut pages, &mut inodes,
        &mut entries, &mut mappings, &mut free,
    )?;
    let dir = fs.create_directory(InodeId::ROOT, b"notes")?;
    let file = fs.create_file(dir, b"draft")?;
    let plan = fs.prepare_allocation(file, 1, 1, 1)?;
    let block = plan.extent().start();
    device[block as usize].fill(0x41);
    plan.publish()?;

    let b = BLOCK_SIZE as u64;
    assert_eq!(fs.map_offset(file, 0)?, Mapping::Hole { bytes: b });
    fs.resize(file, b + 7, &mut scratch)?;
    fs.resize(file, 2 * b, &mut scratch)?;
    assert_eq!(fs.map_offset(file, b)?, Mapping::Data {
        device_offset: block * b, bytes: 7,
    });
    assert_eq!(fs.map_offset(file, b + 7)?, Mapping::Hole { bytes: b - 7 });
    assert_eq!(fs.map_offset(file, 2 * b)?, Mapping::Eof);
    fs.move_entry(dir, b"draft", InodeId::ROOT, b"final")?;
    assert_eq!(fs.lookup(InodeId::ROOT, b"final")?, file);
    fs.unlink(InodeId::ROOT, b"final", &mut scratch)?;
    assert_eq!(fs.free_space().free_blocks(), 4);
    Ok(())
}
```

## Identity and names

- The root is inode 1. A [B+ tree](btree.md) maps nonzero 64-bit IDs to
  caller-owned slots. A free list recycles slots in constant time. IDs increase
  monotonically through `u64::MAX`, then creation returns `IdExhausted`.
  Failed insertions consume neither a slot nor an ID. Recovery preserves
  committed IDs and the next ID within the same volume. Never use a bare
  ID as proof of ownership or carry it across volumes.
- Records hold the type, link count, byte length, allocated block count and,
  for a directory, its parent. Directory sizes and allocated counts are zero.
  Every directory has one incoming reference, implicit for the root. Only
  regular files accept multiple links. [Open handles](files.md) live in a
  separate session table.
- [Directory entries](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/directory.rs) are sorted by
  parent ID and exact name bytes. Names are 1–255 bytes. Slash, NUL, `.` and
  `..` are rejected. No path parsing, Unicode normalization, case folding or
  synthetic dot entries occur. Listing seeks to one parent and returns its
  children in byte order.
- `move_entry` preserves identity, refuses replacement and reuses the source
  slot even at capacity. Moving a name onto itself succeeds. Directory moves
  walk the destination's ancestors to exclude cycles. A directory must be
  empty before removal. Direct `Metadata::unlink` assumes no open handles.
  Use `FileSystem::unlink` to defer reclamation until the last close.

## Mapping and reclamation

[File extents](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/extent.rs) are sorted by inode and logical
start. `prepare_allocation(file, logical_block, blocks, alignment)` uses
4096-byte blocks throughout. It checks the exclusive logical byte end,
overlap and table capacity. The [allocator](allocator.md) selects a physical
run outside the superblocks. Contiguous logical and physical neighbors
coalesce when no hidden bytes separate them. A bridge can join two mappings
even in a full table.

The plan holds an exclusive borrow. Initialize **every byte** of its new
blocks before calling `publish`. The caller is responsible for that condition.
If initialization fails, abandon the plan. It has changed no metadata and
reserved no space. Device writes can still have taken effect. Finish or
cancel outstanding I/O before allowing reuse. Publication updates the free
map, file size, block count and mappings in memory. It provides no flush or
crash ordering.

The compiler prevents a second mutation while the plan is still in use.

```compile_fail,E0499
use astrafs_core::{InodeId, Metadata};

fn conflict(fs: &mut Metadata<'_, 4>, file: InodeId) {
    let plan = fs.prepare_allocation(file, 0, 1, 1).unwrap();
    fs.resize(file, 0, &mut []).unwrap();
    plan.publish().unwrap();
}
```

`map_offset` takes a byte position. It reports EOF at or beyond file size,
a zero-filled hole up to the next mapping or EOF, or a physical byte offset
and the remaining visible bytes in that mapping. Respect the returned length.
Raw blocks can contain bytes outside the visible portion.

`resize` can grow sparsely to `u64::MAX` bytes. Allocation requires a
representable whole-block end. Shrinking frees every wholly discarded
block, retains the last partial block and shortens its visible range.
Re-extension cannot reveal that suffix. The retained block stays occupied,
so a new allocation cannot overwrite it. The [CORE7 write path](files.md)
updates the owned block in place and zeroes the hidden suffix before
making any of it visible.

For zero or one returned run, `resize` and `unlink` accept an empty scratch
slice. For multiple runs they try the releases in logical order on a copy
of the free map. A sufficient scratch length is the current free-run count
plus the number of runs being returned. The final map must fit the live
table. On `Space(TableFull)`, increase scratch or use `replace_free_storage`
to grow the live table and retry. A late error leaves the names, records,
mappings and free map unchanged. Scratch contents are disposable.

## Representation choices

These sizes were measured with Rust 1.100.1 on x86-64 Linux. They describe
one build, with no stable ABI or disk encoding.

| Caller storage | Bytes per element | Purpose |
| --- | ---: | --- |
| `InodeSlot` | 56 | One 48-byte inode and free-list bookkeeping |
| `Option<DirEntry>` | 272 | Parent, target and up to 255 raw name bytes |
| `Option<FileExtent>` | 40 | File, logical range and physical run |
| `Option<Extent>` | 16 | Free run or reclamation scratch |
| Default `TreePage` | 4088 | Up to 254 IDs and values or child links |

Fixed slots make growth independent of inode relocation. Variable records
could pack short names or a first extent next to an inode, but would require
space accounting and relocation on growth. Even a single full-size inline
directory entry would add 272 bytes to a 56-byte slot if reserved universally.
A compact inline byte budget with overflow storage is worth measuring on
real name distributions before choosing a persistent layout.

The two sorted tables permit binary search and ordered iteration. Inserts
and deletes can shift a linear number of records across unrelated files.
A hash index could reduce comparisons for large directories. It would still
need full-name collision checks, a policy for adversarial inputs and a way
to maintain ordered scans. Measure lookup latency, bytes moved and memory
per name for compact, indexed and hashed alternatives before choosing
thresholds. The current implementation makes no scaling claim.

## Verification

- [Boundary cases](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/tests/metadata.rs) cover capacity failures, cycles,
  hard links, extreme offsets, bridging and atomic release on fragmentation.
- [Reference models](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/tests/metadata_model.rs) check 10,000 directory
  steps against ordered maps and 20,000 file steps against per-block state
  and a free bitmap, including abandoned allocations.
- [Simulator tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/metadata.rs) exercise errors
  before and after each of two writes and a flush. An error after flush can
  leave both raw blocks durable with no published mapping. A reuse test
  checks hidden tail bytes and complete reinitialization. Both headers
  survive reopening. [CORE5](journal.md) adds catalog persistence and
  block replay. [CORE6](recovery.md) validates and reconstructs the namespace.
  Concurrent access and real-device ordering remain [open work](TODO.md).
