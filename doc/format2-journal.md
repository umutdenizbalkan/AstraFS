# AFS-META2b · Provisional format 2 mkfs and journal 5

**Stage 2 of the [implementation plan](format1.md#implementation-plan),
provisional.** This page records the format 2 formatter, the journal 5
writer, checkpoint and recovery in the simulator, and what their tests
show, as revised after the first review of PR #44. The layout is not frozen. The engine is explicitly selected by its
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
no production tree code made them. [META2c.1](format2-trees.md) has its own
tests with allocator-backed transactions. The 250-image and bitmap transactions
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
Then it reads everything back. The check includes the caller's root times,
because the first root leaf is encoded before the device is asked for
anything. A cut before the first header write leaves no volume. A later one
can leave a valid header, always over complete groups. Each group costs
`J + M + S + 2` writes. Integrity is off unless the caller passes
`Integrity::Experimental`, until INTEGRITY1.

**Entry to recovery.** `open` also serves inspection, so a group context
exists for a volume with unsupported read-only features. `recover` refuses
that volume itself, before any I/O, and names the unsupported bits. It also
refuses a device that must be reopened, at entry and again right before the
fence. A failing operation keeps its own error. Diagnostics accept both.

**Commit.** A commit is checked completely before its first write. Every
image passes its codec and carries the new sequence, the data-check set
must equal the supplied data, and the ring, data count, pins, held blocks
and counters must have room, including the two publications of the next
checkpoint. A refused commit issues nothing and does not stop the writer.
`submit` applies the triggers of the
[specification](format1.md#commit-and-selection) and checkpoints first.

**Reuse.** In both orders, a block with an image in the live ring takes no
direct data until the checkpoint tail is flushed. The rest depends on the
transaction:

- *Two flushes*, and any commit without new data: the writer holds nothing
  more. The caller keeps freed blocks busy until the freeing commit returns,
  and may reuse them from then on.
- *`DATA_CHECK` with new data:* the writer also holds the blocks that the
  transaction wrote and those that it freed. Replay may still have to verify
  the first and fall back to the second. A held block takes neither data nor
  an image until the checkpoint tail is flushed.

**Summaries.** The installed bitmap images choose the summary pages. Each
touched page costs one read, one write and two walks of the image records.
An untouched page costs nothing. A damaged page is rebuilt in the same
buffer and sealed once ([summary reads](#summary-reads)).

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
| `J * N` above the limit, bad geometry, features and root times refused before journal I/O | `mkfs` | mkfs: zero operations, and the same device still formats afterwards. Open: capacity and the two header reads only |
| Unsupported read-only features, bits 0 and 63, on an empty and a live ring | `mkfs::open_refuses_before_journal_io` | Recovery refuses with the mask and zero operations. Both diagnostics still work |
| A device failure caused by another user | `preflight` | Refused at entry, or before the fence when it appears at any read of phase 1. Zero writes and flushes. A failed read or fence keeps its error |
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
| A successor that overlaps the live ring | `overlap`, `replay::a_descriptor_cannot_overlap_the_live_ring` | Typed refusal with and without a floor, 503 ring reads, no image of it read. An exact fit recovers 507 images with 510 reads |
| Descriptor bytes of that ring | `overlap::an_independent_byte_reference` | Four C2 values from the Python encoder match |
| Summary reads and bytes, for recovery and checkpoint | `summaries::reads_follow_the_touched_pages` | [Summary reads](#summary-reads), by address |
| A damaged bitmap home during a rebuild | `summaries::a_damaged_bitmap_home_stops_a_rebuild`, `faults::torn_summary_homes` | [Trace](#damaged-bitmap-during-a-rebuild) |
| One reservation for every legal ring | `reservation::one_reservation_holds_every_ring`, `reservation::the_reservation_fits_at_every_ring_length` | [Fixed reservation](#fixed-reservation) |
| 507 images and 510 damaged blocks together | `reservation::a_full_ring_with_full_damage` | 510 ring, 510 data and 2 tail reads, 0 phase-2 ring reads, homes in ring order |
| Reports from shared slots: wrap, last sequence, staged discard | `reservation`, [unit test](../core/src/format2/journal/storage.rs) | Every field equals the value taken from the history |
| Summary page of a bitmap block on 32-bit targets | [unit test](../core/src/format2/journal/install.rs) | Block `2^32 + 1` belongs to page 4,265,111, entry 520, and never to page 0 |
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
| External data, dropped | 1 exact, 15 read errors | 1 exact, 10 read errors, **5 lost in the data-check window** |
| Home, dropped | 4 exact, 2 stale homes | the same |
| Summary, dropped | 2 exact, 1 stale | the same |
| Any of these over the anchor | 7 refused, 60 damaged homes | the same |

- *Lost* means that acknowledged transactions are gone. For the ring this
  is the Q6 limit. For external data it is the accepted window of the newest
  `DATA_CHECK` transaction ([risks](format1.md#risks)), which is not a Q6
  case. A data write that lands on a live descriptor is ring damage.
- *Refused* here is always a refusal of phase 1. The test checks that
  nothing was written or flushed and that no byte changed. A stop in phase 2
  is counted apart, and none occurs in this table.
- *Stale home* means that a checkpointed home kept an older valid version.
  Recovery never reads such homes. Only a check across blocks (META2c's
  FSCK) can find it.
- *Damaged home* means that the next read of that home fails its checks.
- No ring or tail fault left a wrong home, unless the write itself landed
  on one.

Bit flips, one per sector: an image of a followed transaction refuses. An
image or descriptor of the newest transaction, or a middle descriptor,
loses transactions (Q6). External data gives read errors, except in the
newest `DATA_CHECK` transaction, which is discarded (the data-check
window). Homes with a live image are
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
| Q6: latest tail lost after reuse | Transaction 3, or a refusal | Refusal for a future epoch. **Unavailable**, with the evidence kept |
| Q7: the retiring tail reverts after its block was reused (`DATA_CHECK`) | Transaction 3 stays discarded | **Installed again.** The bytes equal an acknowledged transaction 3 |
| Q7: the newest tail fails its check | The newest tail, or a refusal | The older tail, reported as a sole slot. One epoch is issued twice |
| Q7: the stale slot reverts | The newest tail, which is intact | Refusal for contradictory tails |

**Three Q6 cases lose acknowledged data. The fourth does not.** The policy
allows a specific refusal where safe recovery is impossible, and the
future-epoch refusal is one: the older tail cannot prove what followed it.
Keeping such a group available would be a stronger target, which nobody has
decided. It would need evidence of the newest tail that the format does not
keep. The policy stays unmet because of the first three.

**Pairs that are not adjacent keep refusing.** If a stale floor slot
reverts and the newer checkpoint survives, both slots are valid and
contradict each other. This differs from an invalid slot beside a valid
one, and from a sole tail, which are both accepted as a sole slot. Q7 stays
open.

## Memory

The six fixed pages are exactly the 24,576 bytes of the
[Q8 bound](format1.md#recovery-bounds): three shared pages, two descriptor
pages and one data page. The shared pages hold the two tails first, then up
to 256 pending `DATA_CHECK` records of 48 bytes (12 KiB), and later the
summary page, the tail page and one bit per summary entry. The pending records are therefore inside the bound.

| Case, `J = 512` | Charged bytes |
| --- | ---: |
| Limit for a group: bytes, and images | 2,121,792 and 507 |
| Recovery of 500 images: 2,048,000 image bytes, 8,000 in records, 128 in transactions | 2,080,704 |
| Diagnostic of the same ring | 36,800 |
| 510 damaged blocks with 11 images: 12,240 bytes of reports | 82,304 |

**Not measured:** the allocator's own headers and rounding, because a
counting allocator needs unsafe code, which the project forbids. The commit
check also uses about 4 KiB of stack for one table of entries, outside the
charge.

### Fixed reservation

The charge counts live records at the sizes of the specification. A caller
provisions tables, and cannot know before the scan what the ring holds. One
[reservation](../core/src/format2/journal/storage.rs) (`Reservation`)
depends on the ring length alone and holds every legal ring, without a retry
or a second scan. With `R = J - 2` and `K = ceil(R / 251)`:

| Part | Capacity | Bytes at `J = 512` |
| --- | --- | ---: |
| Image pages | `R - K` | 2,076,672 |
| Record slots, 16 bytes each | `R` | 8,160 |
| Damage records, 24 bytes each | `R` | 12,240 |
| Fixed pages | 6 | 24,576 |
| Total | `4136 R - 4096 K + 24,576` | 2,121,648 |

Every image and every descriptor takes one ring position, so `I + T <= R`,
and both kinds of record share the slots. Images fill the table from the
front in ring order, and transactions from the back. The scan checks
`I + T` with the transaction under judgement and all its images included,
before it stages any of them. The lookahead stays in its descriptor page
until it is judged itself.

- *Image slot:* home, checksum, kind and the superseded mark.
- *Transaction slot:* the descriptor's checksum and five 16-bit fields:
  first image, images, data count, first damage record and damage records.
  Every value fits, because `R` is at most 65,534. A larger one is an error
  and is never cut off.
- *Derived:* transaction `q`, counted from 0, has sequence `c + q + 1` and
  its descriptor at ring index `ring_index(tail.next) + q + first_image`,
  modulo `R`. `Classification::transaction` returns the full record.
- A tag tells the two kinds apart. The code is safe Rust with typed access,
  and the slot size is checked when it compiles.

| `J` | Measured backing | Below the Q8 limit, `48 K` |
| ---: | ---: | ---: |
| 512 | 2,121,648 | 144 |
| 1,024 | 4,231,088 | 240 |
| 65,536 | 270,000,048 | 12,576 |

The backing is the real capacity of the test's vectors. The formula itself
was evaluated for all 65,025 journal lengths. The same reservation at
`J = 512` then served each of these rings on the first attempt:

| Ring | Logical charge | Backing |
| --- | ---: | ---: |
| 507 images in 3 transactions | 2,109,552 | 2,121,648 |
| 255 images in 255 transactions | 1,089,456 | 2,121,648 |
| 11 images in 4 transactions, 510 damaged blocks | 82,304 | 2,121,648 |
| 507 images in 3 transactions, 93 damaged blocks | 2,111,784 | 2,121,648 |
| The same with 94 | 2,111,808 | 2,121,648 |
| The same with 510 | 2,121,792 | 2,121,648 |

- The logical charge did not change: `4112 I + 64 T + 24 D + 24,576`. It
  still counts 64 bytes for a transaction, so the last ring charges exactly
  the limit and takes less.
- Every part is reserved fallibly before recovery starts, and recovery grows
  nothing. A request that the allocator interface rejects is a typed error.
- One page, slot, damage record or byte less than the last ring needs is
  refused before the fence with no write.
- The page store is one contiguous block. A store of separate pages would
  add 8 bytes of pointer each. That and the allocator's own overhead are
  outside these numbers.

**The gap before.** Separate tables needed a choice. Of the two splits shown
earlier, the one for any ring stopped at damage report 94, and the one for
any damage had 505 image records for 507 images. The last ring above is
inside the logical limit, yet fitted neither. The refusal was typed and kept
the journal. Commit `419ba7b` keeps the test of it.

**The mixed ring** is a resource stress case, far outside the single-fault
guarantee. Two `DATA_CHECK` transactions write 256 and 254 blocks and a
metadata-only one follows. Fixture images in free space pad them to 250, 250
and 7. All external data is damaged after the last commit is durable. The
scan reads 510 ring blocks, 510 data blocks and 2 tails, and no end probe.
Phase 2 reads one summary home and nothing of the ring. It installs 507
homes in ring order. All 510 blocks are reported and fail their reads.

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

`syncfs` is the engine's cost only. No mount path exists.

### Summary reads

`M = 1,008` bitmap blocks need two summary pages: one with 1,007 entries
and one with a single entry. The test pins every address. Recovery and the
checkpoint read the same blocks. A successful installation writes each
touched page once.

| Installed bitmap blocks | No torn page | First torn | Last torn | Both torn |
| --- | ---: | ---: | ---: | ---: |
| 500 to 749 | 1 | 1 + 757 = 758 | 1 | 758 |
| 800 to 1007 | 2 | 2 + 800 = 802 | 2 | 802 |
| 1007 only | 1 | 1 | 1 | 1 |
| 900 to 1007, some in three versions | 2 | 2 + 900 = 902 | 2 | 902 |
| None | 0 | 0 | 0 | 0 |

One installed block of the first page gives the largest rebuild of a page:
1 + 1,006 reads. These are home reads, apart from the ring and `DATA_CHECK`
caps. The expected bytes come from a bit-by-bit count of the final bitmap
homes. Torn pages that no installed block touches stay as they are.

## Findings for review

The first review of PR #44 found four defects in the engine. All were
reproduced at `cd2d5a6` before the fix. No layout or published vector
changed.

| Defect | Before | After |
| --- | --- | --- |
| `recover` ignored unsupported read-only features | Empty ring: 3 writes and flushes, and an admission. One live transaction: 11 | `ReadOnly` with the mask, zero operations |
| A bad root time was found while formatting | Fresh claim spent and blocks 2 to 516 written before block 517 failed | `Config` error, empty trace, claim unspent |
| An overlapping successor was judged after its charge | Same bytes: 508 of 507 pages for recovery, a discard for diagnostics | `RingOverlap` for both: 9 required, 8 remaining |
| A summary rebuild read every bitmap home and sealed the page for each entry | 1,008 reads for 250 bitmap images | 758 reads, sealed once |

The scan for summary pages also walked the image list once for every page
of the group. It now walks it once to find the first touched page, and
twice for each touched page.

The second review found two more:

- The summary page of an installed bitmap block was decided after a cast to
  `usize`. With 32-bit addresses, block `2^32 + 1` became entry 1 of page 0
  and could also suppress a required home read. The test for membership now
  runs in 64 bits. The old expression, built for `i686`, returned entry 1.
  No image of that size was built.
- No fixed split of separate tables held every legal ring. One
  [reservation](#fixed-reservation) now does.

The owner confirmed two rules on 2026-12-22 for provisional format 2, as
reviewed at `6ebd213`. The third point stays open.

1. **The [overlap rule](format1.md#descriptor-past-the-free-ring)**,
   confirmed. The specification did not name this case. The text now defines
   the offset `U` that the rule uses.
2. **The [summary read count](format1.md#recovery-bounds)**, confirmed. The
   old text left out the rebuild.
3. **Open: a dropped floor record** followed by the checkpoint tail refuses,
   although the newest tail is intact. This is the strict pair rule, kept
   as it is and part of Q7.

### Damaged bitmap during a rebuild

Two bitmap blocks. The transaction installs the first. The summary home is
torn and the second bitmap home, block 516, is damaged:

```text
flush                          fence
write 4, flush                 floor record 2
write 2, 515, 518, 519         homes, not flushed
read 517                       summary home, torn
read 516                       fails its check: stop
```

Recovery returns the structure error of block 516 at the step `Homes`. It
issues no summary write, no flush and no final tail, and admits no writer.
This is not a refusal: bytes have changed. The next open gives the same
error without a second floor record, both when the pending home writes
survived and when they were lost. With block 516 repaired, the
transaction installs completely. A checkpoint stops at the same read, and
its writer stays stopped.

## Fuzzing

`format2_replay` starts from images that the real writer left, before and
after a floor record, in both orders. It edits up to five live blocks,
resealed or not, in groups with one and with two bitmap blocks. It checks
that recovery and both diagnostics agree, that refusals write nothing, that
no ring position is read twice, and that a second recovery finds nothing to
do. A structure error counts only at the step `Homes`, with a bitmap home as
the last read, a durable floor and the same error on the next open. The CI
inputs reach that branch 8 times. CI runs 4,096 inputs with seed 13.

## Left for later

[META2c.2](format2-namespace.md) commits real namespace operations and
[META2c.3](format2-mappings.md) real file data in both commit orders.
[META2c.1](format2-trees.md) adds tree walks and allocation. It also lets a
metadata error found by a reader stop the writer, which `is_stopped` now
reports. The rest of META2c: FSCK across blocks, the Linux mount, and the crash
matrix with transactions from real tree code. INTEGRITY1: timing and the
default. Before the freeze: a Q6 mechanism and a Q7 policy. A committed
golden image of a whole volume also stays open.
