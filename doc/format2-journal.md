# AFS-META2b · Provisional format 2 mkfs and journal 5

**Stage 2 of the [implementation plan](format1.md#implementation-plan),
provisional.** This page records the format 2 formatter, the journal 5
writer, checkpoint and recovery in the simulator, and what their tests
show. The layout is not frozen. The engine is explicitly selected by its
caller. No mount path, CLI, probe or default uses it.

**Limits first.** The engine does not meet the
[Q6 policy](format1.md#journal-damage-after-acknowledgement). A lost write
after the acknowledgement can still lose acknowledged transactions, and a
lost tail can bring back discarded history ([known limits](#known-limits)).
Q6, Q7, hybrid eligibility, META1, the overall META2 item and the freeze
stay open. The results below are bounded simulator runs. They are not a
proof, and they say nothing about real devices.

## Scope

| In this stage | Not in this stage |
| --- | --- |
| `mkfs` on the block-device abstraction, for fresh simulator devices and disposable image files | A CLI command, a default format, physical devices |
| The first writable open, the ring writer in both commit orders, the checkpoint | Tree algorithms, names, allocation, FSCK and the Linux mount (META2c) |
| Phase 1, shared by recovery and diagnostics, and phase 2 | Hybrid writes and raw kind-2 cursors: a transaction that names a kind-2 image refuses before any image is read |
| Memory and I/O accounting against the decided bounds | Extra witnesses or replicas, G2, any changed fault allowance or guardrail, YARM |

**Fixture-supplied metadata.** META2c owns the tree code. The tests
therefore build complete before and after images in
[fixture.rs](../platform/simulator/tests/format2/fixture.rs), a small model
with one leaf per tree. Its blocks come from the codecs and pass them, but
no production tree code made them. The 250-image and bitmap transactions
in [resources.rs](../platform/simulator/tests/format2/resources.rs) are
copies of valid blocks at other homes, and no tree points at them. All ring
blocks, tails, homes and summaries come from the real engine.

## Code

The engine is `no_std`, allocates nothing, keeps the unsafe ban and adds no
dependency. The caller owns all memory.

| Path | Contents |
| --- | --- |
| [mkfs.rs](../core/src/format2/mkfs.rs) | `format`, `open`, `open_writable`, the integrity choice |
| [journal/storage.rs](../core/src/format2/journal/storage.rs) | Caller-owned memory, limits and accounting |
| [journal/scan.rs](../core/src/format2/journal/scan.rs) | Phase 1: tail selection, ring scan, decision table |
| [journal/recover.rs](../core/src/format2/journal/recover.rs) | Phase 2 and the writer's admission |
| [journal/install.rs](../core/src/format2/journal/install.rs) | Homes, summaries and tail publication, shared with the checkpoint |
| [journal/writer.rs](../core/src/format2/journal/writer.rs) | Commit, reuse rules, triggers, checkpoint and the CLEAN proof |

[The simulator](../platform/simulator/src/lib.rs) gains five device
behaviors with [their own tests](../platform/simulator/tests/device.rs): a
kernel crash that keeps the device cache, a power cut before any
operation, a failed flush that loses the cache, a flush that is
acknowledged without persisting chosen blocks, and a misdirected write.

## Behavior

**mkfs** checks the whole configuration before any I/O. It writes each
group with a zeroed ring, flushes, writes both header copies and flushes.
Then it reads everything back. A cut before the second flush leaves no
valid header, or a header over complete groups. Each group costs
`J + M + S + 2` writes. Integrity is off unless the caller passes
`Integrity::Experimental`, until INTEGRITY1.

**Commit.** A commit is checked completely before its first write. Every
image passes its codec and carries the new sequence, the data-check set
must equal the supplied data, and the ring, data count, pins, held blocks
and counters must have room, including the two publications of the next
checkpoint. A refused commit issues nothing and does not stop the writer.
`submit` applies the triggers of the
[specification](format1.md#commit-and-selection) and checkpoints first.

**Reuse.** The writer keeps the extents that live transactions freed or, in
data-check order, wrote. A block with an image in the live ring takes no
direct data. A held block takes neither data nor an image until the
checkpoint tail is flushed.

**CLEAN** is opt-in (`Clean::Prove`). After the homes are flushed, the
checkpoint reads the `S` summaries, the `M` bitmap blocks and the anchor
back and compares them. Any difference leaves the bit clear. The proof adds
`S + M + 1` reads and no write or flush. Nothing reads the bit to skip
work.

**Diagnostics** call the same `classify` with `Retention::Release`. It
needs one image page, and it cannot write, because it only takes a reader.

## Requirements, tests and results

The names are modules of
[platform/simulator/tests/format2](../platform/simulator/tests/format2).
Every row passed in debug and release on 2026-12-22.

| Requirement | Test | Result |
| --- | --- | --- |
| End-to-end history from format to a second reopen, both image sets, homes and tail counters, with the stale-generation control | `history` | Tail counters equal the [reachable history](format1.md#adjacent-publications) in both orders. Checksums are the generated ones: descriptors 2 and 3 are `0xfebd5cc8` and `0xd560c956` in two-flush order, `0x5df2e0ba` and `0x9bb84eff` with `DATA_CHECK` |
| Formatter layouts: minimum, uneven, two bitmap and two summary blocks, `J * N` = 65,536 | `mkfs` | Independent fixture state matches every home; first open costs 1 write and 2 flushes |
| `J * N` above the limit, bad geometry and features refused before journal I/O | `mkfs` | mkfs: zero operations. Open: capacity and the two header reads only |
| Interrupted, failing or misdirected format | `mkfs` | No accepted volume with an incomplete group |
| Disposable image file, legacy tools unchanged | [images/format2.rs](../platform/linux/tests/images/format2.rs) | Bytes equal the simulator's; `inspect` refuses the image and leaves it unchanged |
| Flush order and costs of both orders | `writer::flush_order_and_costs` | [Costs](#costs) |
| Exact fit, wrap, no space, data count, pins, held table | `writer` | An exactly full ring recovers with 510 reads and no probe |
| No wrap of `k`, epoch or sequence | `writer::counters_never_wrap` | Refused before the fence, or before the commit |
| Reuse of freed, written and logged blocks | `writer::block_reuse_waits_for_the_tail` | Refused until the tail flush |
| Every failed operation stops the writer and keeps its error | `writer::every_failed_operation_stops_the_writer` | 5 faults at each operation |
| CLEAN proof, and a later commit with an unchanged tail | `writer::clean_flag_is_proved_and_never_trusted` | Set only with an exact anchor and summaries. The next open still scans |
| Crash matrix, both orders, repeated interruption | `crash` | [Coverage](#coverage) |
| The decision table | `decision` | 24 of 24 cells in each order, 306 cases each |
| Expected-position rules, tail states, counts, substitution, kind-2 refusal | `replay` | Typed outcome for each; refusals repeat twice with zero writes and flushes |
| A1 restarts, surviving cache, failed fence, failed final-tail flush | `restart` | [Coverage](#coverage) |
| Tears, drops, misdirection, stale ring blocks, bit flips | `faults` | [Fault results](#fault-results) |
| Two transactions of 250 images | `resources::five_hundred_retained_images` | 500 retained images, 503 ring reads, 2 tail reads, 0 phase-2 ring reads |
| Every resource refusal precedes the fence; a second group fails alone | `resources` | Zero writes and zero flushes; the first group stays recovered |
| Diagnostics agree with retained and released images | `replay`, `decision`, `resources`, fuzzing | Equal in every case |
| Q6 cases and tail fallback | `limits` | [Known limits](#known-limits) |

## The oracle

The oracle in [rig.rs](../platform/simulator/tests/format2/rig.rs) records
the bytes that the engine wrote. For each surviving image it compares
bytes: a commit counts only if every block of its last barrier survived
whole. It never asks the classifier. Recovery receives the device and
nothing else. The result is then compared with the fixture's state: exact
homes, the decoded files and names, the bitmap against the blocks in use,
and the summary.

An ordinary power cut never refused, never lost an acknowledged
transaction and never left mixed homes in any case run.

## Coverage

**Crash matrix, 9 operation classes per order.** Create, write into a
hole, overwrite, unwritten conversion, rename with replacement, unlink
while open, truncation in two steps, mkdir and a long symlink. Each history
opens, commits a setup, checkpoints, commits the operation and a follower,
and checkpoints. Totals over the nine classes:

| Order | Barriers | With every whole-block subset | Whole-block cases | Torn cases | Random cases among these | Repeated interruptions |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Two flushes | 113 | 113 | 1,221 | 8,916 | 1,664 | 52,308 |
| `DATA_CHECK` | 100 | 99 | 2,163 | 8,708 | 1,488 | 52,879 |

- **Exhaustive:** every whole-block subset of a barrier with at most 256
  outcomes. One truncation barrier is larger and gets prefixes, singles,
  omissions and 32 random subsets.
- **Tears:** each block at the seven inner 512-byte boundaries from both
  ends, with the other blocks present and absent. Combinations of tears in
  several blocks are sampled, 16 per barrier.
- **Sampled:** seeds 11 and 12. Up to four recoveries per run are
  interrupted at every barrier, exhaustively up to 64 outcomes. At most two
  of the survivors of each are interrupted again, to depth 3. Debug builds use one recovery and depth 1.
- **Device faults:** the simulator's own tear at all nine sector counts of
  every write, 207 cases per order, agrees with the enumerator.

**Restarts.**

| Case | Runs per order |
| --- | --- |
| Discarded history whose block, bytes and position are reused | 47 crash states of the retirement, then every subset of the new commit, plain and with the intended bytes complete |
| Kernel crash, then power loss at each operation of recovery, 24 subsets each (seed 31) | Two-flush order: 126 old, 258 redo. `DATA_CHECK`: 152 old, 256 redo |
| Failed fence with every subset of the cache lost | One subset redoes, the others give the old state (8 and 16 subsets) |
| Failed final-tail flush, every sector mask of the slot | 192 old and 64 new tails, with and without an installation (two-flush order only) |
| Every recovery operation failed in 5 ways | 16 and 17 operations |
| 600 restarts with commits, discards and empty recoveries | `DATA_CHECK` only: final epoch 1,001 |
| Repeated partial installation under two live transactions | Every subset of homes |

**Reasoned, not run:** rings of other sizes behave as `J = 512`, because
only `ring_len` changes. The [budget](#memory) is computed for five sizes,
and one short history wraps a ring of `J = 65,536`. Groups are independent;
two groups are tested for the reservation failure only.

**Do the tests detect mistakes?** Eight broken engines were built in
scratch copies, and each failed the suite: no fence, an epoch advanced at
the floor record, no epoch advance at the final tail, no data flush, no
flush after the homes, no flush after the floor record, a successor that
proves nothing, and no hold on freed blocks. Several also trip a plain
flush count, so this shows sensitivity and not coverage.

## Fault results

These faults are outside the crash contract. One write of a workload of
four commits and a checkpoint is dropped by a lying flush, or stored at
another block. Power then fails after every later step. The counts are
images.

| Faulty write | Result, two flushes | Result, `DATA_CHECK` |
| --- | --- | --- |
| Ring, dropped | 18 exact, 4 refused, 14 lost | the same |
| Tail, dropped | 3 exact, 3 refused | the same |
| Home or data, dropped | 5 exact, 15 read errors, 2 stale homes | 5 exact, 10 read errors, 5 lost, 2 stale homes |
| Summary, dropped | 2 exact, 1 stale | the same |
| Any of these over the anchor | 7 refused, 60 damaged homes | the same |

- *Lost* means that acknowledged transactions are gone. This is the Q6
  limit.
- *Stale home* means that a checkpointed home kept an older valid version.
  Recovery never reads such homes. Only a check across blocks (META2c's
  FSCK) can find it.
- *Damaged home* means that the next read of that home fails its checks.
- No ring or tail fault left a wrong home, unless the write itself landed
  on one.

Bit flips, one per sector: an image of a followed transaction refuses. An
image or descriptor of the newest transaction, or a middle descriptor,
loses transactions. External data gives read errors, except the newest
data-check transaction, which is discarded. Homes with a live image are
repaired. A flipped newest tail was harmless here, only because the older
floor record still led to the same history.

## Known limits

[limits.rs](../platform/simulator/tests/format2/limits.rs) runs these with
honest flushes and one write that is lost or reverted afterwards. The
tests assert the observed outcome so that a change is noticed. They are
counterexamples, never evidence of durability.

| Case | Wanted | Observed |
| --- | --- | --- |
| Q6: newest descriptor missing | Transaction 3, or a refusal | **Lost, silently.** The scan reports an empty end |
| Q6: newest image missing | Transaction 3, or a refusal | **Lost.** The discard report equals that of a torn commit |
| Q6: middle descriptor missing | Transactions 3 and 4, or a refusal | **Both lost.** Transaction 4 is intact past the end |
| Q6: latest tail lost after reuse | Transaction 3 | Refusal for a future epoch. The group stays unavailable |
| Q7: the retiring tail reverts after its block was reused (`DATA_CHECK`) | Transaction 3 stays discarded | **Installed again.** The bytes equal an acknowledged transaction 3 |
| Q7: the newest tail fails its check | The newest tail, or a refusal | The older tail, reported as a sole slot. One epoch is issued twice |
| Q7: the stale slot reverts | The newest tail, which is intact | Refusal for contradictory tails |

## Memory

The six fixed pages are exactly the 24,576 bytes of the
[Q8 bound](format1.md#recovery-bounds): three shared pages, two descriptor
pages and one data page. The shared pages hold the two tails first, then up
to 256 pending `DATA_CHECK` records of 48 bytes (12 KiB), and later the
summary and tail pages. The pending records are therefore inside the bound.

| Case, `J = 512` | Charged bytes |
| --- | ---: |
| Limit for a group: bytes, and images | 2,121,792 and 507 |
| Recovery of 500 images: 2,048,000 image bytes, 8,000 in records, 128 in transactions | 2,080,704 |
| Diagnostic of the same ring | 36,800 |
| 510 damaged blocks with 11 images: 12,240 bytes of reports | 82,304 |

The charge covers the records in use. The tests' tables for the worst case
take 30,600 bytes, some of it beyond the records in use. The test store
adds 4,000 bytes of page pointers for 500 pages. **Not measured:** the
allocator's own headers and rounding, because a counting allocator needs
unsafe code, which the project forbids. The commit check also uses about
4 KiB of stack for one table of entries, outside the charge.

## Costs

Blocks and flushes from the simulator, on the fixture's small trees. They
meet the [deterministic limits](format1.md#performance-guardrails) here,
but META2c must repeat them with real trees. Nothing was timed.

| Operation | Written | Flushes, two-flush order | Flushes, `DATA_CHECK` |
| --- | ---: | ---: | ---: |
| 4 KiB overwrite | 16 KiB | 2 | 1 |
| 128 KiB overwrite | 140 KiB | 2 | 1 |
| Rename, metadata only | 8 KiB | 1 | 1 |

Reported apart from commits:

| Operation | Writes | Reads | Flushes |
| --- | --- | --- | ---: |
| Checkpoint of 11 commits | 1 floor, 4 homes, 1 summary, 1 tail | 1 summary | 3 |
| `syncfs` and unmount | one checkpoint each, nothing if the ring is empty | the same | 3 or 0 |
| Recovery with an installation | floor, each image, summaries, tail | phase 1 plus the summaries | 4 |
| Recovery with a durable floor | without the floor | the same | 3 |
| Recovery with nothing to install | 1 tail | phase 1 | 2 |
| 250 bitmap images | 1 summary | 1 summary | in the above |

`syncfs` is the engine's cost only. No mount path exists.

## Findings for review

No defect in durable bytes or in a decided recovery outcome was found, so
there is no before-and-after trace of one. Four points need the owner's
eye. None changes a durable byte.

1. **A torn summary costs more reads than the specification states.**
   Summaries are not logged. Trace: a transaction logs a bitmap; its floor
   is durable; power fails while the summary home is written; the page is
   torn. The next recovery cannot patch it. It rebuilds the page from the
   up to 1,007 bitmap homes that it covers and reports it. A run with 250
   bitmap images took 1,008 reads. The
   [stated bound](format1.md#recovery-bounds) is `min(bitmap images, S)`
   pages. The rebuild follows the
   [free-space rule](format1.md#free-space), so only the bound needs a
   correction.
2. **A damaged bitmap home met during that rebuild** ends recovery with a
   structure error after the floor, not with a preflight refusal. The
   floor stays valid and a later open repeats the result.
3. **A descriptor that would overlap the live ring.** The specification
   does not name a sealed, valid successor whose images would pass the last
   free position. The engine treats the first such image as failed, so the
   decision table applies, and it reads no position twice. The writer
   cannot produce this descriptor. Trace:
   `replay::a_descriptor_cannot_overlap_the_live_ring`.
4. **A dropped floor record** followed by the checkpoint tail gives a pair
   that is not adjacent. The group refuses although the newest tail is
   intact. This is the strict pair rule and part of Q7.

## Fuzzing

`format2_replay` starts from images that the real writer left, before and
after a floor record, in both orders. It edits up to five live blocks,
resealed or not. It checks that recovery and both diagnostics agree, that
refusals write nothing, that no ring position is read twice, and that a
second recovery finds nothing to do. CI runs 4,096 inputs with seed 13.

## Left for later

META2c: tree walks, FSCK across blocks, the Linux mount, and the crash
matrix with transactions from real tree code. INTEGRITY1: timing and the
default. Before the freeze: a Q6 mechanism and a Q7 policy. A committed
golden image of a whole volume also stays open.
