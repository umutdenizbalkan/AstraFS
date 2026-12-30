# AFS-CORE7 file operations

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

[`FileSystem`](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs.rs) gives one caller exclusive access to a
journaled group. A persistent change reaches a durable checkpoint before
success under the [device contract](v0.md). The caller supplies all storage.
The core uses neither a heap nor an OS.

The separate [PERF2 experiment](perf2.md#safety-boundary) can acknowledge
a bounded group after publication. Its pending token excludes ordinary
file operations until checkpoint completion or recovery. These examples
and all mounted operations retain the original contract.

## Save a file and reopen it

This example creates a file with a three-byte hole, renames it while open
and reads it back after a simulated power cycle. Run `cargo test --workspace`
for the [simulator suite](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files.rs). Linux CI also
compiles and runs this example.

```rust
use astrafs_core::{
    BLOCK_SIZE, DirEntry, Extent, FileExtent, InodeId, InodeSlot, RecoveryStorage, TreePage,
    fs::{Access, FileStorage, FileSystem, HandleTable},
};
use astrafs_simulator::Simulator;

#[derive(Default)]
struct Bank {
    pages: [TreePage; 1],
    inodes: [InodeSlot; 8],
    names: [Option<DirEntry>; 8],
    runs: [Option<FileExtent>; 8],
    free: [Option<Extent>; 9],
}

impl Bank {
    fn borrow(&mut self) -> RecoveryStorage<'_> {
        RecoveryStorage {
            pages: &mut self.pages, inodes: &mut self.inodes,
            entries: &mut self.names, mappings: &mut self.runs, free: &mut self.free,
        }
    }
}

let root = InodeId::ROOT;
let mut sim = Simulator::new(32).unwrap();
for fresh in [true, false] {
    let (mut a, mut b) = (Bank::default(), Bank::default());
    let mut handles = HandleTable::<4>::default();
    let buffers = FileStorage {
        banks: [a.borrow(), b.borrow()],
        scratch: &mut [0; BLOCK_SIZE],
        images: &mut [[0; BLOCK_SIZE]; 4],
        reclaim: &mut [None; 17],
    };
    if fresh {
        let mut fs = FileSystem::format(&mut sim, [7; 16], buffers, &mut handles).unwrap();
        let file = fs.create(root, b"draft", Access::ReadWrite).unwrap();
        fs.seek(file, 3).unwrap();
        assert_eq!(fs.write(file, b"hello").unwrap(), 5);
        fs.rename(root, b"draft", root, b"note").unwrap();
        fs.fsync(file).unwrap();
        fs.close(file).unwrap();
        sim = Simulator::reopen(sim.into_durable());
    } else {
        let mut fs = FileSystem::reopen(&mut sim, buffers, &mut handles).unwrap();
        let file = fs.open(root, b"note", Access::Read).unwrap();
        let mut data = [0xff; 8];
        assert_eq!(fs.read(file, &mut data).unwrap(), 8);
        assert_eq!(&data, b"\0\0\0hello");
        fs.close(file).unwrap();
    }
}
```

## Names and open files

- Supply a parent inode ID and a single [raw name](metadata.md#identity-and-names).
  Start at `InodeId::ROOT`. Use `lookup`, `entries`, `mkdir` and `rmdir`
  for traversal and empty-directory management.
- `create` requires a vacant name and a free handle slot. `open` requires an
  existing regular file. Each open starts at offset zero with `Read`, `Write`
  or `ReadWrite` access. These modes constrain the handle. There is no user
  identity, permission policy or path resolver.
- Copies of a handle share a cursor and close together. Separate opens are
  independent. A handle borrows its session's table identity and carries a
  nonwrapping serial. A closed slot or a different table rejects it even if
  the volume ID matches. Rust prevents reuse of a borrowed table while an
  old handle is still in use. A restart drops all handles.
- `link` adds another name for a linked file. `rename` can cross directories
  within the group and atomically replace a file or an empty directory of
  the same kind. Moving onto another name of the same inode is a no-op.
  Directory cycles and nonempty directory replacement fail.
- `unlink` removes a regular file name. After the last name disappears,
  existing handles still support I/O and `stat` reports zero links. The
  same rule applies to a replaced destination. A stale ID cannot relink it.

## Byte I/O

[`read` and `write`](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs/io.rs) advance the cursor by the returned
byte count. `read_at` and `write_at` leave it unchanged. `seek` sets an
absolute offset, even beyond EOF. Reads stop at EOF and leave the rest of
the caller's buffer untouched on success. Discard the output on an I/O error.
An empty write leaves length and sequence unchanged.

`next_data` and `next_hole` query the first matching byte at or after a
position without changing the cursor, reading storage or allocating blocks.
Mapped zeros count as data. Physically separate adjacent runs have no
logical hole between them. A query from inside a file can find the implicit
hole at EOF. Both queries return `None` when starting at or beyond EOF.
These queries see only core state. Both Linux mount modes use the
[conservative seek policy](harden2.md#sparse-copy-correctness) because
dirty pages may exist outside the core.

`truncate` leaves cursors alone. Sparse growth allocates nothing. Shrink
returns whole blocks and clips the visible part of a retained block. Holes
and clipped bytes read as zero. A partial overwrite reads the old block,
clears its hidden suffix, then overlays new bytes. This also works with no
free blocks. Full overwrites skip the old read. A new block, including a
recycled block, is initialized completely in memory before publication.
Adjacent logical and physical runs merge when a write fills a clipped gap.
Unlink and truncation do not securely erase raw device bytes.

A write must have a representable exclusive end and a representable rounded
block end. Sparse length and seek offsets can reach `u64::MAX`. Each nonempty
write fits in one transaction or fails. With `W` image buffers and a journal
of capacity `C`, at most `min(W - K, C) - R` data blocks can be touched.
Reserve `R = 1` for compact images and `R = 5` for both paged formats.
[Version 3](core9.md) uses `K = 5` cached blocks. Earlier versions use zero.
An unaligned write can touch an extra block. Larger calls return
`JournalError::Full` before writing any prefix.

## Commit and restart

1. Copy the live bank on the first metadata change. Apply edits to that
   copy and stage whole data blocks. Versions 1 and 2 stage the complete
   [catalog](journal.md#metadata-catalog) on every commit. [Version 3](core9.md)
   can preserve an unchanged root and reuse individual pages.
2. For recovery, omit zero-link files and their mappings and return their
   blocks to a temporary free map. The live allocator keeps those blocks
   reserved. Consequently a crash cannot leave a persistent orphan, and a
   new file cannot reuse a block still accessible through an open handle.
   Final close releases the live reservation without another disk write.
3. Commit through the [redo journal](journal.md). Only swap banks after
   checkpoint success for persistent changes. In version 3 an edit to a
   detached inode may have no persistent effect and need no commit.
   Invalid requests or capacity errors discard the draft. A failed device
   operation invalidates the session. Reopen and inspect the result before
   retrying an ambiguous operation.
4. `sync` issues an explicit flush. `fsync` checks the handle, then flushes
   the entire group. A successful flush also satisfies the fence needed
   before the first mutation on a reopened device. A failed flush requires
   reopening even if the device may already have persisted the bytes.

`format` requires a fresh image. It creates a journal with `C = W`, one
metadata home and at least one data block, then commits the empty root at
sequence 1. A cut before the root commit can leave a recognizable journal
without a filesystem. [Recovery](recovery.md) rejects a missing catalog.
It never fabricates an empty root. A complete durable commit is replayable
even if the caller never received success.

## Buffer sizing and limits

- Supply equal capacities for corresponding fields of both banks. Each needs
  a root slot and at least one tree page. The default fanout is 254. Smaller
  even fanouts of at least four are useful for testing. The live tree can
  become denser than a sorted rebuild. A commit checks that recovery can
  reconstruct the linked inodes with the same page budget.
- Allow at least one free slot for format. For a maximum of `M` mapped runs,
  `M + 1` free slots suffice for any partition. A conservative reclamation
  scratch size is the number of free slots plus `M`. With smaller tables,
  fragmentation can cause `Space(TableFull)`, including on final close.
  A failed close leaves the handle live. Make space and retry or reopen
  with larger buffers, losing all open handles.
- Supply one scratch block and R + K through 251 image blocks. Exactly
  R + K images permit only metadata changes. Formatting a paged image
  needs at least six plus K. Reopening a pending commit also requires
  enough images for all its entries plus K.
  The transaction also uses `W` temporary descriptors on the stack. The
  on-disk record budget is 3,996 bytes for compact images and 16,112 for
  paged images. A larger RAM pool cannot prevent `CatalogFull`.
- Use [shared positional reads](conc1.md) with a thread-safe backend and
  a separate scratch block per reader. Cursor updates, handle changes and
  mutations require exclusive access within a group. [CONC2](conc2.md)
  runs independent group writers. Larger transactions remain [open](TODO.md).

## Verification

The [file tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files.rs) compare 400 deterministic
edits with a byte vector across 19 reopens. They also cover stale and foreign
handles, replacement, reclamation, overflow, capacity failures and block reuse.

The [crash suite](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files/crash.rs) checks the exact
device trace for create, overwrite, extension, truncate, rename over an open
file and unlink. It injects power loss and I/O failures on both sides of all
65 device operations and samples 11 persistent prefixes at each of 32 writes.
All 612 cases reopen from durable bytes alone. Each checks the old or new
namespace, file contents, sequence and free count. Separate cases cover the
initial root, read and sync failures, and a live reopen after a lost reply.

A complete descriptor publishes the new state. A strict prefix of that
descriptor leaves the previous state authoritative. Recovery installs all
committed after-images even if a home block tore. These guarantees depend
on ordered flushes and the simulator's single-prefix failure model. They
do not cover arbitrary sector reordering, real caches, media decay or
hardware durability. See the [separate concurrency tests](conc1.md#verification).
