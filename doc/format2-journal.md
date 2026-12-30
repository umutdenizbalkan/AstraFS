# AFS-META2b · Provisional format 2 mkfs and journal 5

**Stage 2 of the [implementation plan](format1.md#implementation-plan),
provisional.** This page records the format 2 formatter, the journal 5
writer, checkpoint and recovery in the simulator, and what their tests
show, as revised after the first review of PR #44. The layout is not frozen. The engine is explicitly selected by its
caller. No mount path, CLI, probe or default uses it.

**Revised 2026-12-25.** The [decision on Q6 and Q7](q6-q7-outcome.md) changed
the tails, the ring length and phase 1. Every number below was measured again
with the new layout, unless a heading names an earlier review.

**Limits first.** The engine follows the
[Q6 policy](format1.md#journal-damage-after-acknowledgement) of that date. One
damaged ring or tail block between two completed recoveries no longer loses
more than the newest acknowledged transaction in silence. That
[window](#journal-damage) is accepted. Hybrid eligibility, META1, the overall
META2 item and the freeze stay open. The results below are bounded simulator
runs. They are not a proof, and they say nothing about real devices.

## Scope

| In this stage | Not in this stage |
| --- | --- |
| `mkfs` on the block-device abstraction, for fresh simulator devices and disposable image files | A CLI command, a default format, physical devices |
| The first writable open, the ring writer in both commit orders, the checkpoint | Tree algorithms, names, allocation, FSCK and the Linux mount (META2c) |
| Phase 1, shared by recovery and diagnostics, and phase 2 | Hybrid writes and raw kind-2 cursors: a transaction that names a kind-2 image refuses before any image is read |
| Memory and I/O accounting against the decided bounds | Witnesses, parity, a mirrored ring, any changed guardrail, YARM |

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
| [journal/scan.rs](../core/src/format2/journal/scan.rs) | Phase 1: tail selection, ring scan, decision table, gap evidence |
| [journal/recover.rs](../core/src/format2/journal/recover.rs) | Phase 2 with the tail repair, and the writer's admission |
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
`Integrity::Experimental`. The [measurements](integrity1.md#verdicts) of INTEGRITY1 have not changed that default.

**Entry to recovery.** `open` also serves inspection, so a group context
exists for a volume with unsupported read-only features. `recover` refuses
that volume itself, before any I/O, and names the unsupported bits. It also
refuses a device that must be reopened, at entry and again right before the
fence. A failing operation keeps its own error. Diagnostics accept both.

**Evidence.** `recover_observed` shows the classification, the transaction records
and the damaged data blocks to its caller once, after the last check that can refuse
and before the first flush or write. The final recovery tail starts a new epoch, so
no later scan can find a discard. `recover` is the same without a listener. A refusal
is not shown, because it changes nothing and its error has the evidence.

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

- *Every commit:* the blocks that it freed take no direct data until the next
  commit returns or a checkpoint completes
  ([rule](format1.md#reuse-of-freed-blocks)). An image may go there at once. A
  commit without data ends the hold too. A refusal does not, and after a failure
  the writer has stopped.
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
Every row passed in release on 2026-12-25.

| Requirement | Test | Result |
| --- | --- | --- |
| End-to-end history from format to a second reopen, both image sets, homes and tail counters, with the stale-generation control | `history` | Tail counters equal the [reachable history](format1.md#adjacent-publications) in both orders. Checksums are the generated ones: descriptors 2 and 3 are `0xfebd5cc8` and `0xd560c956` in two-flush order, `0x5df2e0ba` and `0x9bb84eff` with `DATA_CHECK` |
| Formatter layouts: minimum, uneven, two bitmap and two summary blocks, `J * N` = 65,536 | `mkfs` | Independent fixture state matches every home; first open costs 2 writes and 2 flushes |
| `J * N` above the limit, bad geometry, features and root times refused before journal I/O | `mkfs` | mkfs: zero operations, and the same device still formats afterwards. Open: capacity and the two header reads only |
| Unsupported read-only features, bits 0 and 63, on an empty and a live ring | `mkfs::open_refuses_before_journal_io` | Recovery refuses with the mask and zero operations. Both diagnostics still work |
| A device failure caused by another user | `preflight` | Refused at entry, or before the fence when it appears at any read of phase 1. Zero writes and flushes. A failed read or fence keeps its error |
| Interrupted, failing or misdirected format | `mkfs` | No accepted volume with an incomplete group |
| Disposable image file, legacy tools unchanged | [images/format2.rs](../platform/linux/tests/images/format2.rs) | Bytes equal the simulator's. `inspect` refused the image, until it was [removed](kcore1.md#kcore1c1-format-2-alone) |
| Flush order and costs of both orders | `writer::flush_order_and_costs` | [Costs](#costs) |
| Exact fit, wrap, no space, data count, pins, held table | `writer` | An exactly full ring recovers with 508 reads |
| No wrap of `k`, epoch or sequence | `writer::counters_never_wrap` | Refused before the fence, or before the commit |
| Reuse of freed, written and logged blocks | `writer::block_reuse_waits_for_the_tail` | Refused until the tail flush |
| Every failed operation stops the writer and keeps its error | `writer::every_failed_operation_stops_the_writer` | 5 faults at each operation |
| CLEAN proof, and a later commit with an unchanged tail | `writer::clean_flag_is_proved_and_never_trusted` | Set only with an exact anchor and summaries. The next open still scans |
| Crash matrix, both orders, repeated interruption | `crash` | [Coverage](#coverage) |
| The decision table | `decision` | 24 of 24 cells in each order, 306 cases each |
| Expected-position rules, tail states, counts, substitution, kind-2 refusal | `replay` | Typed outcome for each; refusals repeat twice with zero writes and flushes |
| A1 restarts, surviving cache, failed fence, failed final-tail flush | `restart` | [Coverage](#coverage) |
| Tears, drops, misdirection, stale ring blocks, bit flips | `faults` | [Fault results](#fault-results) |
| Two transactions of 250 images | `resources::five_hundred_retained_images` | 500 retained images, 508 ring reads, 4 tail reads, 0 phase-2 ring reads |
| A successor that overlaps the live ring | `overlap`, `replay::a_descriptor_cannot_overlap_the_live_ring` | Typed refusal with and without a floor, 503 ring reads, no image of it read. An exact fit recovers 505 images with 508 reads |
| Descriptor bytes of that ring | `overlap::an_independent_byte_reference` | Four C2 values from the Python encoder match |
| Summary reads and bytes, for recovery and checkpoint | `summaries::reads_follow_the_touched_pages` | [Summary reads](#summary-reads), by address |
| A damaged bitmap home during a rebuild | `summaries::a_damaged_bitmap_home_stops_a_rebuild`, `faults::torn_summary_homes` | [Trace](#damaged-bitmap-during-a-rebuild) |
| One reservation for every legal ring | `reservation::one_reservation_holds_every_ring`, `reservation::the_reservation_fits_at_every_ring_length` | [Fixed reservation](#fixed-reservation) |
| 505 images and 510 damaged blocks together | `reservation::a_full_ring_with_full_damage` | 508 ring, 510 data and 4 tail reads, 0 phase-2 ring reads, homes in ring order |
| Reports from shared slots: wrap, last sequence, staged discard | `reservation`, [unit test](../core/src/format2/journal/storage.rs) | Every field equals the value taken from the history |
| Summary page of a bitmap block above `2^32` | [unit test](../core/src/format2/journal/install.rs) | Block `2^32 + 1` belongs to page 4,265,111, entry 520, and never to page 0 |
| Every resource refusal precedes the fence; a second group fails alone | `resources` | Zero writes and zero flushes; the first group stays recovered |
| Diagnostics agree with retained and released images | `replay`, `decision`, `resources`, fuzzing | Equal in every case |
| Journal damage: lost and garbage tails, descriptors and images, cuts in the tail repair, repeated recovery | `limits` | [Journal damage](#journal-damage) |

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
| Two flushes | 113 | 113 | 1,311 | 10,176 | 1,664 | 60,803 |
| `DATA_CHECK` | 100 | 99 | 2,253 | 9,968 | 1,488 | 63,555 |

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
  every write, 234 cases per order, agrees with the enumerator.

**Restarts.**

| Case | Runs per order |
| --- | --- |
| Discarded history whose block, bytes and position are reused | 77 crash states of the retirement, then every subset of the new commit, plain and with the intended bytes complete |
| Kernel crash, then power loss at each operation of recovery, 24 subsets each (seed 31) | Two-flush order: 9,234 old, 3,342 redo. `DATA_CHECK`: 9,766 old, 2,834 redo. Most cuts now fall into the reads of the ring |
| Failed fence with every subset of the cache lost | One subset redoes, the others give the old state (8 and 16 subsets) |
| Failed final-tail flush, every sector mask of the primary with the mirror lost | 192 old and 64 new tails, with and without an installation (two-flush order only) |
| Every recovery operation failed in 5 ways, with one tail copy lost before | 526 and 527 operations, all nine steps |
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
| Ring, dropped | 18 exact, 6 refused, 12 lost | the same |
| One copy of a tail, dropped | 12 exact | the same |
| External data, dropped | 1 exact, 15 read errors | 1 exact, 10 read errors, **5 lost in the data-check window** |
| Home, dropped | 4 exact, 2 stale homes | the same |
| Summary, dropped | 2 exact, 1 stale | the same |
| Any of these over the anchor | 6 refused, 67 damaged homes | the same |

- *Lost* means that acknowledged transactions are gone. For the ring this is
  the accepted window: the lost transaction was the newest when power failed.
  For external data it is the accepted window of the newest `DATA_CHECK`
  transaction ([risks](format1.md#risks)), which is not a Q6 case. A data
  write that lands on a live descriptor is ring damage.
- *Refused* here is always a refusal of phase 1. The test checks that
  nothing was written or flushed and that no byte changed. A stop in phase 2
  is counted apart, and none occurs in this table.
- *Stale home* means that a checkpointed home kept an older valid version.
  Recovery never reads such homes. Only a check across blocks can find it:
  [FSCK](format2-fsck.md#stale-homes).
- *Damaged home* means that the next read of that home fails its checks.
- No ring or tail fault left a wrong home, unless the write itself landed
  on one.

Bit flips, one per sector: an image or the descriptor of a followed
transaction refuses. An image or the descriptor of the newest transaction
loses that transaction (the Q6 window). External data gives read errors,
except in the newest `DATA_CHECK` transaction, which is discarded (the
data-check window). Homes with a live image are repaired. A flipped tail block
changes nothing.

## Journal damage

[limits.rs](../platform/simulator/tests/format2/limits.rs) turns the
counterexamples of the [search](q6-q7-outcome.md#evidence-before-the-change)
into tests on the real engine. Flushes are honest. Afterwards one block
becomes garbage or returns to its earlier content. Each case runs in both
orders.

| Case | Result | Test |
| --- | --- | --- |
| Newest descriptor or any of its images, with one or two live transactions | That transaction is lost, and only that one: the accepted window. A lost descriptor leaves an empty end. A lost image is reported as a discard, as after a torn commit | `the_newest_transaction_has_a_window` |
| The same under a durable floor record | Refused | `a_floor_record_closes_the_window` |
| Descriptor of a followed transaction | Refused: gap evidence names the later one | `a_lost_middle_block_refuses` |
| Image of a followed transaction | Refused | the same |
| A newer descriptor at each of the 508 ring positions, across the wrap and inside a transaction that would be discarded | Refused. Older sequences and epochs there change nothing | `evidence_is_found_at_every_ring_position` |
| Each of the four tail blocks, with zero to two live transactions | Exact state. A lost copy of the selected tail costs one write and one flush more | `any_one_tail_block_can_be_lost` |
| Power cuts in the recovery that repairs a copy, 196 in each order | Exact state, and both copies are whole after the next recovery | `crashes_during_the_tail_repair` |
| A discard, reuse of its data block, two interrupted recoveries with every outcome, then any one tail block lost: 544 faults | The discarded transaction never returns | `a_discarded_transaction_stays_away_after_five_crashes` |
| Both copies of the newest tail, which is **outside the scope** | With a commit under that tail: refused for a future epoch. Without one: the older tail is selected in silence | `both_copies_lost_is_outside_the_scope` |

**The four former Q6 cases.** Three lost acknowledged transactions before. The
lost middle descriptor now refuses. The lost newest descriptor and image are
the accepted window. The lost tail now recovers instead of refusing. The Q7
case that brought back a discarded transaction, and the refusal after a
reverted stale slot, are gone.

**Do the tests need each part?** Every part was removed alone in a scratch
copy, and the suite failed:

| Removed or changed | Tests that fail |
| --- | --- |
| Gap evidence (G) | 12, first `limits::a_lost_middle_block_refuses` |
| G in the blocks of a discarded transaction | `limits::evidence_is_found_at_every_ring_position` |
| G in the last ring position | 7 |
| G for later epochs | `limits::evidence_is_found_at_every_ring_position` |
| G also refuses the newest examined sequence | 32, among them the crash matrix |
| Second block of each publication (M) | 24 |
| Selection looks at the primaries only (M) | 4 |
| Tail repair (H) | 12, first `limits::a_discarded_transaction_stays_away_after_five_crashes` |
| H without its flush | 12 |
| H writes other fields than the selected tail | 9 |
| Copies that differ are accepted | `replay::tail_states` |
| `mkfs` writes one copy | 3, first `history::from_format_to_a_second_reopen` |

## Memory

**Held blocks.** The caller gives the writer a table with 16 bytes for each
extent. One transaction adds what it frees, at most the length `F` of the plan's
table of released extents, and with `DATA_CHECK` also a run for each group of
adjacent new blocks, at most the `D` blocks of its data. `held_slots(F, D)` is
the length with which no transaction is refused for good. With two flushes the
entries of the last transaction make room for those of the next. `D` is
at most 256. For `F = 128` that is 128 entries or 2,048 bytes with two flushes, and
384 entries or 6,144 bytes with `DATA_CHECK`, in each group. The
table is checked before the first write. If older `DATA_CHECK` holds fill it, the
commit asks for a checkpoint (`Trigger::Held`). If the transaction alone is too
large, it ends with the typed error `HeldExtents`. Nothing is written in either
case ([test](../platform/simulator/tests/format2/writer.rs), `the_held_table_is_checked_first`).

The six fixed pages are exactly the 24,576 bytes of the [Q8
bound](format1.md#recovery-bounds): three shared pages, two descriptor pages
and one data page. The first shared page takes the four tails one at a time.
The shared pages then hold up to 256 pending `DATA_CHECK` records of 48 bytes
(12 KiB), and later the summary page, the tail page and one bit per summary
entry. The pending records are therefore inside the bound.

| Case, `J = 512` | Charged bytes |
| --- | ---: |
| Limit for a group: bytes, and images | 2,113,568 and 505 |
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
or a second scan. With `R = J - 4` and `K = ceil(R / 251)`:

| Part | Capacity | Bytes at `J = 512` |
| --- | --- | ---: |
| Image pages | `R - K` | 2,068,480 |
| Record slots, 16 bytes each | `R` | 8,128 |
| Damage records, 24 bytes each | `J - 2` | 12,240 |
| Fixed pages | 6 | 24,576 |
| Total | `4112 R - 4096 K + 24 (J - 2) + 24,576` | 2,113,424 |

Every image and every descriptor takes one ring position, so `I + T <= R`,
and both kinds of record share the slots. Images fill the table from the
front in ring order, and transactions from the back. The scan checks
`I + T` with the transaction under judgement and all its images included,
before it stages any of them. The lookahead stays in its descriptor page
until it is judged itself.

- *Image slot:* home, checksum, kind and the superseded mark.
- *Transaction slot:* the descriptor's checksum and five 16-bit fields: first
  image, images, data count, first damage record and damage records. Every
  value fits, because `R` is at most 65,532 and a ring has at most 65,534
  damage records. A larger one is an error and is never cut off.
- *Derived:* transaction `q`, counted from 0, has sequence `c + q + 1` and
  its descriptor at ring index `ring_index(tail.next) + q + first_image`,
  modulo `R`. `Classification::transaction` returns the full record.
- A tag tells the two kinds apart. The code is safe Rust with typed access,
  and the slot size is checked when it compiles.

| `J` | Measured backing | Below the Q8 limit, `48 K` |
| ---: | ---: | ---: |
| 512 | 2,113,424 | 144 |
| 1,024 | 4,222,864 | 240 |
| 65,536 | 269,991,824 | 12,576 |

The backing is the real capacity of the test's vectors. The formula itself
was evaluated for all 65,025 journal lengths. The same reservation at
`J = 512` then served each of these rings on the first attempt:

| Ring | Logical charge | Backing |
| --- | ---: | ---: |
| 505 images in 3 transactions | 2,101,328 | 2,113,424 |
| 254 images in 254 transactions | 1,085,280 | 2,113,424 |
| 11 images in 4 transactions, 510 damaged blocks | 82,304 | 2,113,424 |
| 505 images in 3 transactions, 93 damaged blocks | 2,103,560 | 2,113,424 |
| The same with 94 | 2,103,584 | 2,113,424 |
| The same with 510 | 2,113,568 | 2,113,424 |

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

**The gap before**, with the ring of 510. Separate tables needed a choice. Of
the two splits shown earlier, the one for any ring stopped at damage report
94, and the one for any damage had 505 image records for 507 images. The last
ring above is inside the logical limit, yet fitted neither. The refusal was
typed and kept the journal. Commit `419ba7b` keeps the test of it.

**The mixed ring** is a resource stress case, far outside the single-fault
guarantee. Two `DATA_CHECK` transactions write 256 and 254 blocks and a
metadata-only one follows. Fixture images in free space pad them to 250, 250
and 5. All external data is damaged after the last commit is durable. The scan
reads 508 ring blocks, 510 data blocks and 4 tails. Phase 2 reads one summary
home and nothing of the ring. It installs 505 homes in ring order. All 510
blocks are reported and fail their reads.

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
| Checkpoint of 11 commits | 2 floor, 4 homes, 1 summary, 2 tail | 1 summary | 3 |
| `syncfs` and unmount | one checkpoint each, nothing if the ring is empty | the same | 3 or 0 |
| Recovery with an installation | floor, each image, summaries, tail | phase 1 plus the summaries | 4 |
| Recovery with a durable floor | without the floor | the same | 3 |
| Recovery with nothing to install | 2 tail | phase 1 | 2 |
| Any recovery that finds one copy of the selected tail lost | 1 more | the same | 1 more |

`syncfs` is the engine's cost only. No mount path exists.

**Change on 2026-12-25.** Commits write and flush what they did before. A
checkpoint and an installing recovery write 8 KiB more, and an empty recovery
4 KiB more, because each tail has two copies. The flushes stay the same unless
a copy needs the repair. Phase 1 reads four tails instead of two and always the
whole ring: 508 blocks at `J = 512` and 1,020 at the default 1,024. Before, an
idle group took one ring read. The most that a volume can ask for stays 65,536
ring blocks.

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
| An overlapping successor was judged after its charge | Same bytes: 508 of 507 pages for recovery, a discard for diagnostics | `RingOverlap` for both: 9 required, 8 remaining, in the ring of that time |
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
reviewed at `6ebd213`. The decision of 2026-12-25 settles the third.

1. **The [overlap rule](format1.md#descriptor-past-the-free-ring)**,
   confirmed. The specification did not name this case. The text now defines
   the offset `U` that the rule uses.
2. **The [summary read count](format1.md#recovery-bounds)**, confirmed. The
   old text left out the rebuild.
3. **A dropped floor record** followed by the checkpoint tail refused,
   although the newest tail is intact. Its second copy now satisfies the pair
   rule, and a copy older than `k - 1` is ignored.

### Damaged bitmap during a rebuild

Two bitmap blocks. The transaction installs the first. The summary home is
torn and the second bitmap home, block 516, is damaged:

```text
flush                          fence
write 4, 514, flush            floor record 2, both copies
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
reports. [META2c.5](format2-fsck.md) checks across blocks. The rest of META2c:
the Linux mount. [META2c.6](format2-crash.md) repeats the crash matrix with
transactions from real tree code. [INTEGRITY1](integrity1.md) measured both commit orders and keeps the default. The
[freeze conditions](format1.md#implementation-plan) list what remains.
