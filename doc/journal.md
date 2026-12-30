# AFS-CORE5 single-group redo journal

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

A [transaction](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal/transaction.rs) commits a bounded set of
complete 4096-byte data and metadata images. Each image has one final
destination, its **home block**. The [journal](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs) stores
a copy of every new image before allowing any home write. One group admits
one writer and one outstanding transaction.

**Guarantee under the [simulator model](v0.md#fault-model)** — after opening
stable storage and completing any required replay, the declared homes contain
either the entire previous set or the entire new set. A successful commit
guarantees the new set. An error during publication can mean either outcome.
Raw home blocks may be mixed until replay. Keep device access exclusive.

## Example

This example stages a private file allocation, its initialized bytes and its
catalog. It drops the device's volatile state before inspecting durable bytes.

```rust
use astrafs_core::{BLOCK_SIZE, InodeId, InodeSlot, Metadata, TreePage};
use astrafs_core::journal::{BlockKind, Journal, JournalState};
use astrafs_simulator::Simulator;

let mut sim = Simulator::new(16).unwrap();
let mut scratch = [0; BLOCK_SIZE];
let mut journal = Journal::format(&mut sim, [9; 16], 2, 1, &mut scratch).unwrap();
let mut pages = [TreePage::<u64, 4>::default()];
let mut slots = [InodeSlot::default(); 2];
let mut names = [None];
let mut mappings = [None];
let mut free = [None];
let mut draft = Metadata::for_empty_group(
    journal.layout(), &mut pages, &mut slots, &mut names, &mut mappings, &mut free,
).unwrap();
let file = draft.create_file(InodeId::ROOT, b"hello").unwrap();
let allocation = draft.prepare_allocation(file, 0, 1, 1).unwrap();
let home = allocation.extent().start();
let data = [0x41; BLOCK_SIZE];
allocation.publish().unwrap(); // Visible only in this private draft.

let mut catalog = [0; BLOCK_SIZE];
let mut updates = [None; 2];
let mut tx = journal.begin(&mut updates).unwrap();
tx.stage(BlockKind::Data, home, &data).unwrap();
tx.stage_catalog(&draft, &mut catalog).unwrap();
assert_eq!(tx.commit(&mut scratch), Ok(1));

let mut sim = Simulator::reopen(sim.into_durable());
let mut journal = Journal::open(&mut sim, &mut scratch).unwrap();
assert_eq!(journal.state(), JournalState::Clean { sequence: 1 });
assert_eq!(journal.replay(&mut scratch, &mut []), Ok(None));
journal.read_home(home, &mut scratch).unwrap();
assert_eq!(scratch, data);
```

For an existing live namespace, use `Metadata::draft` to copy it into
independent caller buffers. A draft needs at least the original inode slot
count, space for all active records and enough pages to rebuild the index.
Keep it private during staging. Supply every changed data block, including
all newly allocated bytes. The caller determines this write set and must
keep drafts current. The block API cannot detect omitted writes or stale
application state. Publish the draft to readers only on success. After an
ambiguous error, settle the outcome from the journal before using a namespace.

A transaction exclusively borrows the journal. This second writer fails to
compile.

```compile_fail,E0499
use astrafs_core::{BlockDevice, journal::Journal};

fn conflict<D: BlockDevice>(journal: &mut Journal<'_, D>) {
    let mut one = [None];
    let mut two = [None];
    let first = journal.begin(&mut one).ok().unwrap();
    let second = journal.begin(&mut two).ok().unwrap();
    first.abort();
    second.abort();
}
```

## Ordering and failures

`begin` takes the next checked, nonwrapping sequence. Staging borrows
immutable buffers and performs no I/O. An invalid target, duplicate, capacity
error or catalog error aborts the whole batch. Abort, drop and an empty
commit leave the log alone. Commit uses a separate scratch block.

| Phase | Ordered operations | Meaning if the phase fails |
| --- | --- | --- |
| Fence | Flush once before the first mutation after open | A previously observed write may still be volatile |
| Log | Write all after-images in staging order, then flush | No publication of this transaction |
| Publish | Write the commit descriptor, then flush | Outcome unknown. A complete descriptor may already be durable |
| Install | Write all homes, then flush | Committed. Redo remains available |
| Checkpoint | Write the matching checkpoint, then flush | Homes are durable. Redo is harmless |

[PERF2](perf2.md#which-barriers-can-move) tests the effect of losing each
ordering dependency. The optional group publisher returns a pending token
after durable publication and keeps the log reserved until drain or replay.

A successful publish flush is the durability point. Ordinary commit returns success
only after the checkpoint flush. No subsequent transaction may overwrite
payloads until checkpoint durability is established. A failed session I/O
moves it to `ReopenRequired` and reports the phase and device error. Never
blindly retry an operation that may already have committed.

`Journal::open` probes the v0 headers and reads both controls without writing
or flushing. The device can still expose unflushed writes after an I/O error.
The first mutation after open fences the observed state unless a successful
`Journal::sync` has already issued that flush. This protects both
a pending commit before replay and a pending checkpoint before log reuse.
An explicit sync failure reports `Phase::Sync` and requires reopening.
[File operations](files.md) also report `Phase::Read` for errors reading
existing blocks before a partial overwrite. For crash testing, reopen
from durable bytes alone.

| Checkpoint | Commit descriptor | Result |
| --- | --- | --- |
| k | k | Clean at k. Ignore stale log payloads |
| k | k + 1 | Committed. Replay k + 1 |
| k | Prefix of transition from k to k + 1 | Clean at k. No home writes were authorized |
| Prefix of transition from k to k + 1 | k + 1 | Committed. Replay k + 1 |
| Any other pair | | Reject |

While committed, the journal refuses new transactions and home reads.
`replay` needs a descriptor buffer and one caller block per declared image.
It revalidates the descriptor, checks every destination and verifies every
payload CRC before writing the first home. It then installs the complete set
and checkpoints it. Another interruption can repeat the same full-block
writes. Replay on a clean group performs no I/O. This is physical block
replay. Use [CORE6 filesystem recovery](recovery.md) directly when
rebuilding a live namespace. It checks catalog semantics before installation
and checks the selected generation against the journal controls.

## Experimental layout

This section describes version 1. See [CORE8](core8.md) for version 2,
including its root checksum, page order and restrictions on raw access.
[CORE9](core9.md) specifies version 3 bindings, sparse metadata updates
and recovery of a data-only transaction.

`Journal::format` initializes a version 1 journal on a fresh image. It validates
the layout before claiming the image, runs the [v0 format](v0.md), writes
both controls at sequence zero, then flushes. Sequence zero has no images.
A v0 probe alone establishes neither journal presence nor freshness. Never
use a geometry-only allocator on a journaled group.

| Block range, end exclusive | Contents |
| --- | --- |
| 0..2 | Unchanged v0 header copies |
| 2 | Checkpoint |
| 3 | Commit descriptor |
| 4..4+C | C payload slots in staging order, each a full after-image |
| 4+C..4+C+M | M metadata homes, first reserved for the compact catalog when used |
| 4+C+M..volume end | File data homes |

C is 1–251. M and the file data area each contain at least one block.
All integers are unsigned little-endian. The [control codec](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal/record.rs)
uses explicit offsets. All unused bytes are zero.

| Bytes, inclusive | Field |
| --- | --- |
| 0 | Sequence tag, 0xa5 for even or 0x5a for odd |
| 1–7 | ASCII `AFSJRNL` |
| 8–9 | Version 1 |
| 10–11 | Block role (2 or 3), then zero |
| 12–15 | Capacity C and entry count, each u16 |
| 16–31 | Volume ID |
| 32–47 | Volume block count and header generation, each u64 |
| 48–63 | M and transaction sequence, each u64 |
| 64–4090 | Active 16-byte entries followed by zero padding |
| 4091–4094 | CRC32C over bytes 0–4090 |
| 4095 | Repeated sequence tag |

Only a nonzero commit descriptor carries entries. Each entry holds the
home block (u64), CRC32C of all 4096 payload bytes (u32), kind (1 for
metadata or 2 for data) and three zero bytes. Entry i uses block 4+i.
Duplicate, reserved, out-of-range and wrong-kind destinations are invalid.

Both tags change at each transition. A strict nonempty prefix leaves a new
first tag and the old last tag. Accept that pattern only with the expected
direction, invariant layout and a valid peer. Never use the torn record's
sequence, count or entries. A complete record must pass its CRC and semantic
checks. In particular a generic checksum failure cannot authorize rollback.

## Metadata catalog

The [catalog encoder](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/catalog.rs) writes one experimental
block. An oversized catalog aborts staging. The following sections are
packed without alignment padding. All numbers are u64 except where noted.

- Bytes 0–31 contain ASCII `AFSCAT01`, the transaction sequence and the
  16-byte volume ID.
- Bytes 32–95 contain the next inode ID (zero if exhausted), free block count,
  counts of inodes, names, mappings and free runs, first data block and
  volume size in blocks.
- Each inode in ID order stores ID, kind (1 file, 2 directory), parent
  (zero if absent), links, byte length and allocated block count.
- Each ordered name stores parent, target, a u8 length and the exact name.
- Each ordered mapping stores file ID, logical start and visible exclusive
  end in bytes, physical start and block count.
- Each free run stores start and block count. Zero padding extends to byte
  4091. Bytes 4092–4095 hold CRC32C over bytes 0–4091.

## Verification and limits

[Protocol tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/journal.rs) check independent
bytes and checksums, failure handling, binding, capacity and log reuse.
[Crash tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/journal_crash.rs) replace an
existing file's catalog and two data blocks. They exercise 52 before/after
I/O errors and cuts, all 32,776 prefixes across eight writes, interrupted
replay, repeated torn attempts and live reopen after lost acknowledgements.
A second durable reopen checks the checkpoint and each home block.

The prefix guarantee assumes exclusive access, ordered effects, honest
flushes and prefix tears. [HARDEN1](hardening.md#interrupted-flushes)
also tests selected sector tears and reordering between barriers. Some
incomplete controls require refusing recovery. The tag test cannot distinguish damage that exactly mimics
a prefix. Arbitrary sector subsets, reordered persistence, correlated damage,
CRC collisions and real device behavior are outside this guarantee. The
format provides no authentication. Incremental metadata, concurrent groups,
circular logs and real-device verification remain [open](TODO.md).
