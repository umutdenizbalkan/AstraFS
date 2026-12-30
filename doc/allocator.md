# AFS-CORE2 free-space allocator

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

The [allocator](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/allocator.rs) manages a single in-memory map of
free logical blocks. It performs no I/O and uses caller-provided storage.
The [v0 volume format](v0.md) remains unchanged. A header identifies a volume
and its capacity. **It cannot tell you which blocks are free.**

## Ranges and initialization

`Geometry::data_range()` returns `2..block_count`. Blocks 0 and 1 always
belong to the volume header. The minimum two-block device has no data blocks
and works with zero free-extent slots. A [journaled group](journal.md)
reserves a further prefix. Initialize its file allocator through
`Metadata::for_empty_group` only when the group is known empty.

`Extent::new(geometry, start, blocks)` checks for a positive length, a start
outside the reserved prefix, a representable sum and an end within the volume.
The end is exclusive. All positions, counts and alignment values are in 4096-byte
blocks. The map checks the end again when accepting a caller-supplied extent.

- Use `FreeSpace::for_empty_volume` only when all data blocks are known to be
  unused. Reinitializing from geometry after a reboot could overwrite live data.
- Use `FreeSpace::from_free_extents` with a trusted, complete list of free
  ranges. Missing blocks are treated as occupied. The list must be in increasing
  order, with at least one occupied block between successive entries. Validation
  finishes before the allocator writes to the supplied buffer.
- Maintain one authoritative map for the volume. Each mutation needs exclusive
  access. The caller supplies synchronization and establishes ownership.

## Example

```rust
use astrafs_core::{AllocError, FreeSpace, Geometry};

fn main() -> Result<(), AllocError> {
    let geometry = Geometry::new(32).unwrap();
    let mut slots = [None; 4];
    let mut space = FreeSpace::for_empty_volume(geometry, &mut slots)?;
    let run = space.allocate(5, 8)?;
    assert_eq!(run.start()..run.end(), 8..13);
    assert_eq!(space.free_blocks(), 25);
    space.release(run)?;
    assert_eq!(space.free_blocks(), 30);
    Ok(())
}
```

On this image, alignment leaves blocks 2 through 7 available. The two
remaining free runs are `[2, 8)` and `[13, 32)`. Releasing `[8, 13)` joins
both neighbors into `[2, 32)`.

## Allocation policy and errors

`allocate(blocks, alignment)` returns one contiguous range. Alignment must be
a power of two relative to block zero. A value of 1 permits any data block.
The allocator chooses the lowest aligned start whose remaining free runs fit
the supplied table. A middle split needs one extra slot. If the table is full,
the allocator can still use an aligned suffix or a later run.

`reserve(extent)` consumes exactly the specified range. `release(extent)`
accepts any wholly occupied range owned by the caller, including a subrange,
and merges adjacent free runs immediately. An extent records a location.
The caller must prevent stale releases after reuse and releases belonging to
a different owner or volume. There is no owner or generation ledger in CORE2.

| Error | Meaning |
| --- | --- |
| `ZeroLength`, `InvalidAlignment` | Invalid allocation request |
| `Overflow`, `ReservedBlock`, `OutOfBounds` | Invalid extent arithmetic or location |
| `InvalidFreeMap` | Imported runs overlap, touch or appear out of order |
| `NotFree` | A reservation includes occupied blocks |
| `AlreadyFree` | A release includes at least one free block |
| `NoSpace` | No single aligned range fits, even if the total free count is sufficient |
| `TableFull` | Representing the result requires more slots |

On failure the free runs and block count remain unchanged. For `TableFull`,
supply a larger buffer to `replace_storage` and retry. The old buffer is
returned on success. Only the active prefix is copied. Spare slots can contain
arbitrary previous entries and are never searched. This guarantee applies to
an individual in-memory call. A sequence of calls has no transaction or crash
guarantee.

## Cost and verification

With *n* free runs, the free-block count takes constant time. Allocation scans
up to *n* runs. Exact reservation and release find neighbors by binary search.
Inserting or deleting a run can shift up to *n* entries. Space grows with the
number of free runs, independent of the volume's byte size. The table remains authoritative.
[CORE3](btree.md) adds borrowed address and size indexes for repeated queries.
Allocations and releases still modify the table directly.

- [Boundary tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/tests/allocator.rs) cover the largest legal volume,
  overflow, reserved blocks, fragmentation, merging, invalid imports and growth.
- [Bitmap tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/tests/allocator_model.rs) enumerate all 256 maps of
  eight data blocks and all meaningful table capacities. They check 78,848
  transitions across alignment choices and exact ranges, then run 40,000
  deterministic operations on longer-lived maps. Each step compares the result,
  free blocks, sorted runs and total accounting.
- [Simulator test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/allocator.rs) writes through
  allocated ranges, reuses every data block, flushes and checks both headers
  and every payload after reopening. Only raw block contents survive.
