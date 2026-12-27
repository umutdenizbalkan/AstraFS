# Format 2: reclamation, adoption and exact free space

AFS-META2c-FIX3, on `720beb8`. A review by reading had left five findings, F5 to F9. Each
was a hypothesis until a test failed on that unchanged revision. All five were reproduced, one
part of F9 was refuted, and each has a correction with tests. The layout, the format rules,
the journal order, durability, Q6 to Q8, the shares of the reserve and every limit are as
they were. No dependency was added, and no [release gate](production-readiness.md) changes.

| Finding | On `720beb8` | Now |
| --- | --- | --- |
| **F5** | One transaction changes 129 and 130 bitmap blocks. The limit is 128 | At most 128. What does not fit goes into a second transaction |
| **F6** | An inode whose count says 1 block, with an empty mapping, is removed without a word, and the evidence with it | The group stops before a write, and the inode stays for FSCK |
| **F7** | One call visits 5 to 8 leaves of orphan records | At most 4, on both sides of the end of the tree |
| **F8** | A token of a dropped plan is accepted for the plan with the same number after a restart, in another group and in another volume | It is refused, and nothing changes |
| **F9** | `statfs` shows a sum of summary entries that nothing has checked, and counts a damaged summary as nothing | It shows the clear bits of the committed bitmap |

## F5: the bitmap blocks of the last removals

**Cause.** The survey of a truncate and the room of a bounded part counted the bitmap blocks of
the mapping. The end of the operation also takes blocks out of the orphan tree and, for a last
part, out of the inode tree. Only their release slots and images were set aside.

**Correction.** Before the operation changes anything, `Editor::foresee` runs the removals
themselves without a change and notes the blocks that would go. So splits, merges and the
collapse of a root are decided by the same code. The bitmap blocks behind them, at most 28
different ones, are the first in the list of the survey, and a bounded part keeps room for those that
it has not touched yet. A shared bitmap block counts once.

| Case | Before: bitmap blocks, images | Now, one row per transaction |
| --- | --- | --- |
| Truncate to the same size, two unwritten extents of 2,062,336 blocks, the leaf of the record in the 129th region | 129, 131 | 126, 128, with 4,060,224 blocks freed. Then 3, 5, with 64,449 |
| The same with one bitmap block less, or with that leaf in a region of the data | 128, 130 | The same |
| Mapping tree, 126, 127 or 128 in all, with and without a shared one | 126 to 128, 128 to 130 | The same |
| The same, 129 in all | 129, 131 | 124 or 125, then 26 |
| Removal, inode and orphan trees collapse from height 5, 112 regions of data | 129 | At most 125, then the rest |
| Heights 6 and 8, 108 and 100 regions | 129 | At most 125, then the rest |
| Height 5, 113 regions | 130 | At most 125, then the rest |

- **A part can end early.** Its room counts each block of a path as a bitmap block of its own, as
  before. So the largest removal in the tests changes 125, not 128. This costs a second transaction near
  the limit and never the work done.
- **Homes touched and bytes changed.** The tests find the bitmap homes in the committed images on the
  device, without the counters of the core, and compare the homes before and after the
  checkpoint. Both numbers are equal in every case here, since every touched home gets a new
  generation, bits and checksum. A block that is allocated and freed in one plan would make them differ in bits
  but not in bytes.
- **Price.** A group with at most 128 bitmap blocks, 15.7 GiB, cannot reach the limit and reads nothing
  for this. In a larger one the walk to each record comes earlier: 2 more reads in trees of one
  leaf (9 instead of 7), and at most two paths with one neighbor at each level.
- **Memory.** `FileWork` has 8 bytes more, 81,712. The list is the one that the survey had.

## F6: the count of blocks before the last removal

**Cause.** A file without blocks in its mapping goes without a step through the mapping, and only
such a step compared the counts.

**Correction.** Reclamation applies the [local rules](format2-namespace.md) that every other operation
applies, before anything else: an empty mapping has 0 blocks, inline items have exactly
theirs, a tree has at least one per leaf item and block. A directory is checked with the rules
for directories. A recount of a whole tree stays with [FSCK](format2-fsck.md).

- FSCK, a look at the file and reclamation now agree about the same bytes. On `720beb8` the first two refused
  and the third removed the inode. The image was sound after that, so **the removal took the
  only evidence away**.
- Damage in a pin or at home stops this group before a write or a flush. A contradiction that only a
  plan has ends the plan, and the group works on. A failed read decides nothing.
- **A wrong count proves no lost block.** In the case here the bitmap agreed with all owners, and
  only the count was wrong.

## F7: four leaves for a call

**Cause.** The search made a second cursor behind the end of the tree, with an allowance of its own.

**Correction.** One allowance for the call. If it ends at the end of the tree, the place and the start of
the round stay in the `Reclaimer`, and the answer is `Passed`.

| Eight leaves, start in leaf 5, all records in use | Leaves in each call |
| --- | --- |
| Before | Up to 8 |
| Now | 4, 4 and the rest of the round, then `Idle` |

- A leaf counts wherever it comes from. Pins and homes give the same calls.
- The visits of a search do not include those of the reclamation that follows it. The test counts them
  apart. A call without work visits at most 6 blocks here: 4 leaves and the root on each side.
- Records on both sides of the start and of the end are found in turn. A last use that ends
  during a round is found, a round always ends, and a failed read passes over nothing.

## F8: a token and its plan

**Cause.** The token of `create_unnamed` named its plan by a number. The numbers start again with
each ledger.

**Correction.** The token holds the key of the plan: volume, group, epoch, committed state and the
number. `Opens::adopt` compares it with the plan at hand, asks whether that has committed for this writer,
and compares the group and the admission of the table and the generation of an entry that is there.
All of this comes before the first change of the table.

- A refusal is `NotFound`. It takes no slot, adds no reference, and the token of the
  replacement works after it. Closing that and reclaiming the inode work as before.
- **What the token cannot tell apart:** two copies of one image that the same process has recovered to
  the same epoch. The volume, the epoch and the sequence are equal then. `Handle` and `Opens` have always had
  this limit. A mount refuses the same image twice.
- `linkat` for such an inode is still [not included](format2-orphans.md#open-references).

## F9: exact free space

**Cause.** `Allocator::free_blocks` added up the summaries. They are advisory, and a damaged one counted as
nothing. The mount showed that number.

**Correction.** The ledger already kept a count of clear bits for its [promises](format2-trees.md#allocation), over the
first bitmap blocks. `free_blocks` now takes the same count to the last one.

| Rule | How |
| --- | --- |
| **Exact or no answer** | `known_free` answers only if every bitmap block is counted and the writer is the one that they were counted for. Neither a part, nor a summary, nor the anchor is ever an answer |
| Pins before homes | The count reads through the committed view |
| Later answers | Each commit of the ledger adjusts the count by the bits that it changes. A checkpoint changes no bit. A dropped plan changes nothing. No read is needed |
| What plans have taken or promised | Still free, as [before](format2-trees.md#allocation), until their commit |
| Free, available and reserve | The mount reads all under one lock, from one state. Available is free less the reserve, and 0 below it |
| A large bitmap | One portion of at most 1,024 bitmap blocks for each time under the lock. What is counted stays, also over commits. The next step begins 0.2 ms later, because the lock is not fair |
| A failed read | The call fails, and no part is shown. The next one goes on |
| A damaged bitmap block | `EIO`, and the group stops, as if an allocation had met it |
| A group that has stopped | Its number if the count was complete, else `EIO` |
| A wrong summary | Reported like by every other reader, and repaired [offline only](format2-fsck.md#summary-repair) |

**Refuted.** The finding also named the way back to `anchor.free_blocks` after the lock is dropped
and taken again. The step was there, but no order of events reached it: once the ledger had
a sum, commits, checkpoints and dropped plans kept it. A test that commits, frees and
checkpoints exactly between the two locks got the right number on `720beb8` too, and a probe at that place
never ran. A stale anchor changed no answer either. The step is gone now.

**The question of the mount.** A start [asks each group once](format2-mount.md#admission-and-outcomes) for its space and gives itself zeros. If an application
sent another request first, that question came after the admission and was an ordinary one. With
an exact count this would have read the whole bitmap at the start, for nobody. Now the mount knows its child
until that has ended. The number of a child is not given away before the parent takes it back, so no
other process can be mistaken for it. The states of the start and their rules did not change.

### What it costs

Reads in the simulator, group of 4 bitmap blocks, all three modes: 5 for the first answer, 4 of
the bitmap and 1 of the summary. None for later ones, also after a commit and a checkpoint. A change writes and
flushes exactly as before and reads no more. The first allocation after a count reads 1 block instead of 3.

Release build, sparse images on one machine, warm page cache. Times are observations:

| Group | Bitmap blocks | First `statfs` | Reads of the image | Again, after commits, after 400 new files | First on `720beb8` |
| --- | ---: | ---: | ---: | ---: | ---: |
| 16 GiB | 131 | 12 ms | 0.5 MiB | 0.1 to 0.3 ms, none | |
| 124 GiB | 1,009 | 87 ms | 3.9 MiB | 0.1 to 0.3 ms, none | |
| 1 TiB | 8,331 | 0.7 s | 33 MiB | 0.1 to 0.4 ms, none | 0.6 ms, 36 KiB |
| 15 TiB | 124,961 | 11 s | 489 MiB | 0.1 to 0.3 ms, none | |

**Beside a first count** other requests wait for a portion each time, about 80 ms here. To create, write, sync and close a small file
took 0.6 s at most instead of 2.5 ms, in the time of the first count only. Without the pause it was 0.4 s for a
single request at 1 TiB. A search for free space may already hold the lock that long. Every request
for the space that comes during the count occupies one worker thread.

**Calculated.** The first answer reads every bitmap block once, one summary block for each 1,007, and whatever
portions repeat because a pinned block changes. The largest group of the
format tests has 266,570: 261 portions and 1 GiB.

**No documented bound is broken.** A mount and a recovery read nothing more, an ordinary write neither, and one portion is
the unit of work that a call of the allocator [may do](format2-trees.md#allocation). But the first `statfs` of a mount grows with the group.
The alternatives, none of them chosen:

| Alternative | For | Against |
| --- | --- | --- |
| **As it is**: count at the first question | Exact, nothing at the start, nobody pays who does not ask | 0.7 s for each TiB once per mount |
| Count in the background after the start | The first question is fast | A full scan at every mount, which this work had to avoid |
| A durable exact count, with the [`CLEAN` rule](format1.md#the-clean-flag) of the format | Fast at once after a clean unmount | A change of the format rules in use and of the unmount. Not after a crash |
| Show the sum until the count is there | Fast | A number that nothing has checked, which was the finding |
| Faster decoding of bitmap blocks | Makes all of this cheaper | AFS-METAPERF1, after this |

## Tests

Simulator modules are parts of [`format2_orphans`](../platform/simulator/tests/format2_orphans.rs). All cases of F5, F6, F8 and F9 run
in plain two flushes, two flushes with digests and data check with digests, F7 in the pins and at home.

| Requirement | Test |
| --- | --- |
| F5: 126 to 131 bitmap blocks, shared ones, mapping nodes | [homes](../platform/simulator/tests/format2_orphans/homes.rs): `a_truncate_counts_the_record_that_it_removes` |
| Two huge extents and the 129th region, clean before by FSCK | `two_huge_extents_and_the_leaf_of_the_record` |
| Last removals, 127 and more regions, collapse of trees of heights 1 to 8, several parts | `a_removal_counts_the_trees_that_collapse_*` |
| Every part leaves work that a restart finishes; recovery from bytes alone | `a_divided_end_survives_power_losses_*` |
| No existing case is above 128 | [limits](../platform/simulator/tests/format2_orphans/limits.rs): the assertion in `report` |
| Price of the count | `the_price_of_the_count` |
| F6: FSCK, a look, reclamation; pins and homes; no write, no flush | [counts](../platform/simulator/tests/format2_orphans/counts.rs): `a_wrong_count_at_home_stops_the_group`, `a_wrong_count_in_a_pin_stops_the_group` |
| Only in a plan; every read fails once; the healthy file; the other group | `a_wrong_count_in_a_plan_ends_the_plan`, `a_failed_read_decides_nothing`, `the_other_group_goes_on` |
| F7: maximum for each call from every start, pins and homes | [turns](../platform/simulator/tests/format2_orphans/turns.rs): `a_search_stops_after_four_leaves_on_both_sides_of_the_end` |
| Work beside the end, a close during a round, failed reads | `a_search_finds_what_lies_beside_the_end`, `a_close_during_a_search_is_not_lost`, `a_failed_read_skips_nothing` |
| F8: another admission, group, volume; empty table and occupied entry; the replacement's own token | [tokens](../platform/simulator/tests/format2_orphans/tokens.rs) |
| F9: entries wrong by one, damaged summary, stale anchor, pins | [space](../platform/simulator/tests/format2_orphans/space.rs): `hints_decide_no_answer` |
| Allocation, release, dropped plans, checkpoints, restart, small portions | `a_count_follows_every_change`, `names_change_the_count` |
| Failed and damaged bitmap reads, reads of ordinary changes | `a_failed_read_leaves_no_answer`, `a_damaged_bitmap_has_no_count`, `the_price_of_an_answer` |
| Changes exactly between two steps of the engine | [engine](../platform/linux/src/format2/tests/space.rs): `changes_between_the_steps_of_a_count` |
| Mounted: against a count of the image by the test, reserve, a writer beside | [mounted](../platform/linux/tests/format2_mount/space.rs), 3 tests |
| The question of the mount never counts | [starts](../platform/linux/src/format2/starts.rs): `a_late_question_is_no_request_for_the_space`, `the_number_of_a_late_child_ends_with_the_child` |

**Exhaustive, sampled, control.** The start of each leaf, the failed reads and the sizes around 128 are complete lists. The
power losses of F5 are not: 10 barriers in each mode, 4 with every subset of whole blocks and the rest with
samples and torn blocks, 310 recoveries in each mode, seed `0x5f05`. Every new group of tests has a healthy
control that also passed on `720beb8`: 126 to 128 bitmap blocks, a file with a right count, failed reads of a
search, adoption by the right plan, and a stale anchor.

**The tests see the old behavior.** Run on `720beb8`, with the assertions relaxed only to print the table above:

| Tests | Failed there | Passed there, as a control |
| --- | --- | --- |
| `homes` | Every case above 128 | 126 to 128 |
| `counts` | 5 of 5 | The healthy file in each of them |
| `turns` | 3 of 4 | `a_failed_read_skips_nothing` |
| `tokens` | 3 of 4 | `a_token_needs_its_plan_and_its_table` |
| `space`, mounted `space` | Entries wrong by one gave an answer wrong by one, a damaged summary gave 0 instead of 105,659. Mounted, 39,406 instead of 39,405 | The stale anchor |

## Limits

- The first `statfs` of a large group, [above](#what-it-costs).
- Two copies of one image in one process, [above](#f8-a-token-and-its-plan).
- A part of a removal near the limit can end 3 bitmap blocks before it.
- Two known faults are left for changes of their own, both in the [checklist](TODO.md): the mode argument of `open64` in the
  test-only shim `mount-source.c`, before the next fstests run, and the advice to run `fusermount3 -u` for a path with a space.

## Checks run

On the code of this change, on one x86-64 machine with FUSE:

| Check | Result |
| --- | --- |
| `cargo test --workspace --locked`, without optimization | 937 passed, 0 failed, 149 ignored |
| Format 2 in release: core and simulator suites with the crash matrix | 640 passed, 0 failed, 30 ignored |
| Linux adapter with the settings of CI, ignored tests of format 2 included | 69 and 27 passed |
| Mounted suites `format2_mount` and `format2_chunk` | 53 and 3 passed |
| Clippy with `-D warnings` on 1.100.0 and 1.101.0, formatting, API docs | Pass |
| Core without default features, three no-OS builds with AArch64 among them | Pass |
| Golden images, 73 dumped blocks against the independent reader, vectors | Pass |
| All 21 fuzz targets with 4,096 runs and seed 13. 14 more runs of four targets with the seeds 116 to 119 | Pass |

**Not run here:** the ignored cases of the crash matrix, the AArch64 tests, the mounted tests of the older formats and the
other ignored tests that need a job of their own. CI runs them. No fstests and no matched timings were repeated.

**Time.** With the optimization of the core job in CI the suite of orphans takes 194 s here, 70 s of it for the new tests.
