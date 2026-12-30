# AFS-CORE6 filesystem recovery

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

[CORE8](core8.md) extends this protocol with a fixed root and checksummed
pages. [CORE9](core9.md) describes version 3, where recovery combines
logged changes with validated, unchanged homes. The example and compact
layout below describe version 1.

Use [`Journal::recover`](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs) to reopen a filesystem
from its [CORE5 catalog](journal.md#metadata-catalog). It rebuilds an
editable [namespace](metadata.md) and the exact free map in caller-owned
memory. It never initializes a missing catalog or infers free space from
device size.

[FileSystem::reopen_if](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs.rs) lets a caller check the validated
layout and metadata before the first replay write or flush. Rejection returns
`RecoveryError::RejectedSnapshot`. The Linux backend uses
`FileSystem::reopen_with_policy` to combine [admission budgets](harden3.md)
with [platform checks](hardening.md#image-admission) on clean and pending images.

## Recover after a lost commit acknowledgement

This example cuts power just after the commit flush, before the first home
write. The new session has only durable device bytes and fresh buffers.

```rust
use astrafs_core::{
    BLOCK_SIZE, InodeId, InodeSlot, Mapping, Metadata, RecoveryStorage, TreePage,
    journal::{BlockKind, Journal, JournalError, JournalState, Phase},
};
use astrafs_simulator::{Edge, Fault, SimError, Simulator};

let mut sim = Simulator::new(16).unwrap();
// Eight format operations, two payloads, flush, descriptor, commit flush.
sim.inject_at(12, Fault::PowerCut(Edge::After)).unwrap();
{
    let mut scratch = [0; BLOCK_SIZE];
    let mut j = Journal::format(&mut sim, [7; 16], 2, 1, &mut scratch).unwrap();
    let mut pages = [TreePage::<u64, 4>::default()];
    let mut inodes = [InodeSlot::default(); 2];
    let mut names = [None];
    let mut mappings = [None];
    let mut free = [None];
    let mut draft = Metadata::for_empty_group(
        j.layout(), &mut pages, &mut inodes, &mut names, &mut mappings, &mut free,
    ).unwrap();
    let id = draft.create_file(InodeId::ROOT, b"hello").unwrap();
    let plan = draft.prepare_allocation(id, 0, 1, 1).unwrap();
    let home = plan.extent().start();
    let data = [0x41; BLOCK_SIZE];
    plan.publish().unwrap();
    let mut catalog = [0; BLOCK_SIZE];
    let mut slots = [None; 2];
    let mut tx = j.begin(&mut slots).unwrap();
    tx.stage(BlockKind::Data, home, &data).unwrap();
    tx.stage_catalog(&draft, &mut catalog).unwrap();
    assert_eq!(tx.commit(&mut scratch), Err(JournalError::Io {
        phase: Phase::Publish, source: SimError::PowerLoss,
    }));
}

let mut sim = Simulator::reopen(sim.into_durable());
let mut scratch = [0; BLOCK_SIZE];
let mut j = Journal::open(&mut sim, &mut scratch).unwrap();
assert_eq!(j.state(), JournalState::Committed { sequence: 1, count: 2 });
let mut pages = [TreePage::<u64, 4>::default()];
let mut inodes = [InodeSlot::default(); 2];
let mut entries = [None];
let mut mappings = [None];
let mut free = [None];
let storage = RecoveryStorage {
    pages: &mut pages, inodes: &mut inodes, entries: &mut entries,
    mappings: &mut mappings, free: &mut free,
};
let fs = j.recover(&mut scratch, &mut [[0; BLOCK_SIZE]; 2], storage).unwrap();
assert_eq!(j.state(), JournalState::Clean { sequence: 1 });
let id = fs.lookup(InodeId::ROOT, b"hello").unwrap();
let Mapping::Data { device_offset, bytes } = fs.map_offset(id, 0).unwrap()
    else { panic!("missing file data") };
assert_eq!(bytes, BLOCK_SIZE as u64);
j.read_home(device_offset / BLOCK_SIZE as u64, &mut scratch).unwrap();
assert_eq!(scratch, [0x41; BLOCK_SIZE]);
assert_eq!(fs.free_space().free_blocks(), 8);
```

## Admission and publication

1. Open the journal under exclusive device access. The [v0 probe](v0.md)
   and control inspection are read-only. A clean checkpoint needs one
   catalog read and an empty replay slice suffices.
2. For a pending commit, supply at least `count` image buffers. Recovery
   shares the descriptor and payload checks with physical replay. It selects
   the image addressed to the first metadata home, regardless of staging
   order. It never substitutes an older home catalog for a missing log image.
3. [Decode and validate](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/recovery.rs) into private
   storage. Malformed metadata and short buffers stop recovery before any
   home write or flush. Only a fully validated pending transaction proceeds
   through the journal's fence, installation and checkpoint barriers.
4. Return the live namespace after successful checkpointing. An interruption
   during installation can leave mixed home blocks. Reopen and recover again.
   The next clean recovery performs no writes or flushes.

Every version 1 filesystem transaction must stage the current catalog,
including an update that changes only data. Use `stage_catalog` with raw drafts.
[FileSystem](files.md) also accounts for handles lost on restart. The catalog sequence must match the selected
journal sequence exactly. Plain block transactions remain possible through
CORE5. A newer raw transaction that omits the catalog makes filesystem
recovery fail closed. Use `recover` directly for filesystem recovery.
Calling `replay` first bypasses semantic validation before installation.
A newly formatted journal needs its first catalog commit, even for an
empty root. `FileSystem::format` includes that commit.

## Validation rules

- Verify CRC32C, format, nonzero sequence, volume ID, capacity and first
  data block. Bound every count against the remaining bytes. Read variable
  names within the checksummed body and require zero padding.
- Rebuild the B+ tree from strictly increasing nonzero IDs, starting with
  root directory 1. Preserve gaps and the next ID, including the zero
  exhaustion sentinel. Only the root can be a parentless directory.
- Check raw byte names, strict ordering within parents, live references,
  exact link counts and directory parent relationships. Every parent chain
  must reach the root within the inode count. A cycle can have locally
  correct link counts.
- Check file ownership, visible byte ranges, EOF, block alignment, occupied
  ends, coalescing and per-file block counts. A partially visible final block
  remains occupied. Reject aliases across files and overlap with reserved
  storage or free space.
- Import ordered, maximally coalesced free runs into an initially empty map.
  Disjoint occupied and free runs must exactly cover the data range.
  Check the recorded free count separately. The fixed catalog reservation bounds
  pairwise scans by record count, independent of device size.

`RecoveryError::LimitExceeded` identifies an exceeded [work budget](harden3.md#failure-and-retry).
`RecoveryError::Storage` identifies a caller pool or tree capacity problem.
Supply larger buffers and retry. `RecoveryError::Catalog` identifies a
missing, foreign or inconsistent snapshot. Preserve the image for inspection.
`RecoveryError::Journal` retains device and log errors, including a short
replay slice. After session I/O failure, reopen before retrying. Discard
scratch contents on every failure.

## Explicit repair

Only the v0 headers have redundant copies. Neither probe nor filesystem
recovery repairs them. With exclusive access, inspect the header and compare
it with the intended volume before calling [`repair_header`](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/volume.rs).
The function re-probes and requires the expected identity, geometry and
generation. Two valid copies are left alone, even across generations.
Conflicts, unsupported checksummed formats, two damaged copies and device
errors stop the operation.

For one blank or checksum-damaged copy, repair flushes the observed survivor,
writes only the damaged slot, flushes again and verifies that slot by reading
it back. A flush can also make other pending writes durable. Use a quiescent
device. On error, reopen and inspect again. There is no automatic reconstruction
of a damaged catalog, journal control or payload.

## Evidence and limits

[Crash tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/journal_crash.rs) check the live
namespace and durable bytes across 52 commit boundary faults, 32,776 write
prefixes and 64 interruptions during recovery. [Catalog tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/recovery.rs)
include independently encoded records, resealed corruptions, capacity
failures, full and sparse volumes, and 257 consecutive recovery and commit
cycles. [Repair tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/header_repair.rs) cover
both targets, 8,194 torn prefixes, lost acknowledgements and failed readback.

These checks establish structural consistency under the [simulator fault
model](v0.md#limits). They cannot prove the caller staged every data change,
detect a complete rollback of the entire device, authenticate contents or
check file data after checkpointing. Multi-page metadata, concurrent access,
production mounts and real-device testing remain [open](TODO.md).
