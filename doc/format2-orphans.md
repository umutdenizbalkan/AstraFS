# AFS-META2c.4 · Orphans, long truncates and reclamation

**Fourth part of stage 3 of the [implementation plan](format1.md#implementation-plan),
provisional.** The last name of a file can go while the file is open or holds
blocks. A truncate can take more than one transaction. What is left to do is an
[orphan record](format1.md#orphans) on disk, and a worker does it in bounded
transactions that can stop and go on after any of them, also after a restart.

## State machine

This section was written before the code.

**On disk** is the inode record and at most one orphan record for its number.
**In memory** is a count of open references. It is lost with the power, and nothing
on disk depends on it.

`cut` is the first block past the end, `ceil(size / 4096)`. The **cursor** of a
truncate is the first logical block that can still have a block to free.

| State | Links | Orphan record | Size | Mappings | Cursor |
| --- | --- | --- | --- | --- | --- |
| **L** linked, complete | >= 1, a directory >= 2 | None | Any | Any, also past `cut` by preallocation | None |
| **LT** linked, truncate pending | >= 1 | `Truncate` | The new, shorter one | Below `cut`, and from the cursor on | `cut <= cursor` |
| **U** unlinked, in use | 0 | `Unlinked` | Any | Any | 0 |
| **UT** unlinked, in use, truncate pending | 0 | `Both` | The new, shorter one | As LT | As LT |
| **R** unlinked, not in use | 0 | `Unlinked` or `Both` | As it was, 0 after the first step | What is left | 0, or as LT with `cut = 0` |
| **G** gone | No inode record | None | | None | |

U and R, and UT and R, are the same on disk. Only the open references tell them
apart. A restart ends all references, so each U and UT becomes R.

**Cursor rule.** For `Truncate` and `Both`: `cut <= cursor`, and no mapping covers
a block of `[cut, cursor)`. One mapping can reach over the cursor only where
`cursor = cut`: its part below `cut` stays. A cursor that passes a mapped block at
or above `cut` would lose that block for good. Each use of a record checks this.

### Transitions

| From | To | Cause | One transaction changes |
| --- | --- | --- | --- |
| L | L | A truncate that fits into one transaction, a removed name that is not the last | No orphan record |
| L | LT | A truncate that does not fit | Size, first part of the blocks, new record |
| LT | LT | Reclamation step | Blocks of a part, `blocks` of the inode, cursor |
| LT | LT | Shorter truncate that does not fit | Size, blocks, the cursor goes back to the new `cut` or beyond |
| LT | L | The last step, or a truncate that fits | The rest of the blocks, the record goes |
| L | U or R | Last name removed or replaced, inode in use or with blocks | Entry, parent, links 0, new record |
| LT | UT or R | The same | The record becomes `Both`, the cursor stays |
| L | G | Last name removed, no reference, no blocks | Entry, parent, inode record, anchor |
| none | U | `O_TMPFILE` | Inode record with links 0, new record, anchor |
| U | UT | A truncate that does not fit | As L to LT, the record becomes `Both` |
| UT | U | The last step of the truncate | As LT to L, the record becomes `Unlinked` |
| U, UT | R | Last close, or a restart | Nothing on disk |
| R | R | Reclamation step | Size 0, record `Both`, cursor counted from block 0 |
| R | G | The last step | The rest of the blocks, the inode record, the orphan record, anchor |

- **Interrupted commit.** Each line is one transaction. After a power loss the group
  has the state before or after it, never a mixture. An acknowledged one stays.
- **LT to UT.** Both facts are needed after a restart, so the record names both. The
  truncate goes on while the file is open, and does not wait for the last close.
- **Final reclamation of UT.** The blocks below the old `cut` are still mapped, and the
  cursor lies above them. So the first final step sets the size to 0. Then `cut` is 0,
  and the walk starts again at block 0. The range that the truncate has emptied is
  a hole and costs only its path.
- **The number of mapped blocks falls** in each step, also when the cursor goes back.
  So reclamation ends.
- **Inode and anchor.** `blocks` of the inode falls with each step. The anchor counts
  an orphan as an inode, and an orphaned directory as a directory, until the state is G.

## On disk and in memory

| What | Where | Ends |
| --- | --- | --- |
| Links, size, blocks, mappings | Inode record and its mapping tree | With the inode |
| What is left to do | [Orphan record](../core/src/format2/orphan.rs), 32 bytes, 125 in a leaf. Kinds and layout are as published | With the work |
| Root and level of the orphan tree | Anchor. Both change with the tree in one transaction | Zero while no record exists |
| Who uses an inode | [`Opens`](../core/src/format2/opens.rs), a table from the caller with 64 bytes for each inode in use | Last close, or restart |
| Where the worker is | [`Reclaimer`](../core/src/format2/reclaim.rs), 24 bytes | Restart. A new one starts at the first record |

The orphan tree uses the [common tree code](../core/src/format2/mutate.rs): walks, splits,
even shares, merges, root changes, key ranges, pins before homes, and images that an
open plan sees. It has no list in memory and never loads as a whole.

A record is written when the last name goes and somebody uses the inode, **or it still
holds blocks**. The [specification](format1.md#orphans) named only the first case.
The second one takes the release of the blocks out of the unlink. So an unlink has one
fixed budget, and its blocks go in bounded steps. The layout does not change.

## Open references

| Rule | How |
| --- | --- |
| A new reference needs a name | `Opens::open` reads the committed state and refuses links 0 with `NotFound` |
| A given reference works on | `Handle` proves one reference. Only the table makes it, it cannot be copied, and `close` takes it back. `again` makes a second one |
| A made-up reference is none | `OpenFile::new` reaches only files with a name. The `OpenFile` of the table carries the inode's generation and reaches one without |
| Several opens | One counter and one mapping sequence for each inode. A change through one reference ends the answers that another one got |
| A dropped plan changes no use | A plan never writes to the table. Namespace operations only ask `is_open` |
| Last close | Returns `true`. The caller wakes the worker |
| Another volume, another recovery | Handle and table carry the admission of the writer. A foreign handle finds nothing, and a foreign table is refused as `Stale` |
| Inode numbers | Never issued twice, so a new file of the same name has another identity |

**The frontend has to serialize:** an open against a plan that takes the last name of
the same inode, until that plan has ended. The adoption of a new inode without a name
against reclamation, from its commit on. Before that, [its plan keeps
it](format2-fix3.md#f8a-removal-in-the-plan-that-made-the-inode). Changes and queries of one file, as
[before](format2-mappings.md#mapping-query). The table itself is `&mut`. Links,
permissions and the errors of a system call are the frontend's work too.

**Directories.** `rmdir` or a rename over an open empty directory leaves it with links 0
and a record. It has no entries, takes no new ones (`NotFound`), and counts as a
directory in the anchor until its removal. One that nobody uses goes at once.

**A new file.** `Opens::open_new` gives the first reference to an inode that a plan has made with a name, without a read.
Its proof is [the committed plan itself](posix1.md#what-the-second-pass-found), and nothing else may commit in between.
`Opens::can_open_new` asks before the commit.

**`O_TMPFILE`.** `Namespace::create_unnamed` makes an inode with links 0 and its record in
one transaction. After the commit `Opens::adopt` turns the returned token into the first
reference. The token is good for that plan, group and admission [alone](format2-fix3.md#f8-a-token-and-its-plan). A dropped plan leaves neither. Reclamation in
the same plan counts the inode as in use, and a later plan takes it if it got no reference. A crash before the adoption leaves an orphan
for the worker. Giving such an inode a name later (`linkat`) is **not** included: it
needs 23 + 15 + 3 = 41 images, more than the 28 of a link. The owner
[granted 41](format1.md#decisions-of-2026-12-25) for the stage that adds the system call.

## Operations and transactions

| Operation | Transactions | What it does with a record |
| --- | --- | --- |
| Unlink, rmdir, replacing rename | One | Nothing for a name that is not the last. None for an inode without use and blocks: it goes at once. Else a new record, or `Truncate` becomes `Both` |
| `Files::truncate` | One, or one and the worker's | A survey counts leaves, bitmap blocks and release slots first. If all fit, it is the truncate of [META2c.3](format2-mappings.md#operations), and removes an old record. Else it returns `Pending` with the first part |
| `Files::reclaim` | At most one part in each call | Finds the next record with work and does one part |
| `Files::reclaim_inode` | The same | For one inode, to end a wait |

**After the shorter size is published nothing behind it comes back.** While a truncate
is pending:

| Operation on the file | Result |
| --- | --- |
| Read, map | Up to the new size, as always |
| Write, preallocate, zero, punch inside the last block of the size or before | Works. The tail of the last block was cleared with the first part |
| The same with a block at or above `cut`, and each growth | `FileError::Pending { inode }`, before any change. The caller runs `reclaim_inode` and tries again |
| Shorter truncate | Works: one transaction if the rest fits, else a new first part |
| Truncate to the same size | Does the next part, or all of the rest |
| Unlink, rename, link | Work |
| Anything on another file | Does not wait |

`Pending` is a choice. The other way, to let a write land among blocks that wait, needs
a second bound in the record or a walk that tells old blocks from new ones. The
layout has neither.

## Reclamation

`Files::reclaim(plan, opens, reclaimer)` works in the caller's plan. It has no thread, no
timer and no order between groups. A worker commits after each call:

| Answer | Meaning | What the worker does |
| --- | --- | --- |
| `Part`, `Truncated`, `Removed` | One part is done, with the inode and its freed blocks. `Removed` means that blocks, inode and record are gone | Commit, call again |
| `Passed` | Four leaves of records had no work | Drop the plan, call again |
| `Idle` | A whole round found nothing. What is left is in use | Sleep until a commit leaves a record or a last close, then `wake` |
| `CheckpointRequired`, `checkpoint_due` | As for each other plan | Checkpoint, call again |
| Read error | Nothing was decided, and the record stands | Call again later. The next call goes on with the next record |
| Structure error in the committed state | The group stops | Report |

**One part.** Find the record and the inode and check them against each other, also the
[count of blocks](format2-fix3.md#f6-the-count-of-blocks-before-the-last-removal). Promise
195 images, or 49 for an inode without blocks. Set aside what the end of the
transaction can need: 25 images for a truncate, 31 for a removal, and the release slots
for tree blocks. Then free from the cursor on, leaf by leaf, until the next step does not
fit. This includes the [bitmap blocks of the last removals](format2-fix3.md#f5-the-bitmap-blocks-of-the-last-removals). Store inode, record and anchor. The last part removes the record, and for an
unlinked inode also the inode record.

- **A single extent** of up to 2^21 blocks ends its part at a bitmap block.
- **Nothing merges** on the way. The cost of a part does not depend on what is left.
- **Turns.** The search goes on behind the last record that it found. So each file with
  work gets one part in a round, whatever the length of the others, and one that is in
  use holds up none. A call reads at most 4 leaves of records, also [over the end of the
  tree](format2-fix3.md#f7-four-leaves-for-a-call).
- **A bad block** in one file does not hold up the others, because the next call goes on
  with the next record.

## Checks between records

`stored_with_orphan` checks a record against its inode in every operation that meets
one. A contradiction in the committed state stops the group before a write. The same in
a plan ends only the call: the check comes before the first change, so the plan stays as it
was and [can go on](format2-fix3.md#t1-the-plan-after-a-refusal). A failed read decides neither.

| Contradiction | Error |
| --- | --- |
| Record without an inode | `OrphanLeaf`, `InodeNumber` |
| Links 0 without a record | `InodeRecord`, `LinkCount` |
| `Unlinked` or `Both` with links, `Truncate` without, a truncate of what is not a regular file | `OrphanLeaf`, `OrphanKind` |
| Cursor below `cut`, above the last block, or not 0 for `Unlinked` | `OrphanLeaf`, `Cursor` |
| A mapping between `cut` and the cursor | `OrphanLeaf`, `Cursor` |
| An unlinked directory with entries | `InodeRecord`, `DataForkFormat` |
| Blocks left in the count after the last one, or too few, also of a file without a mapping | `InodeRecord`, `Blocks` |
| A block to free that the bitmap calls free | `Bitmap`, `Bits` |

**What this cannot see.** An inode with links 0 that no operation meets, a wrong count of
blocks in a file that stays, a block with two owners, and a leaf of records that the
bitmap calls free while it only changes in place. A scan of the whole volume finds
them, which is [META2c.5](format2-fsck.md).

## Recovery and read-only mounts

- Replay and [mount recovery](format2-journal.md) do not read orphan records. Their
  bounds are unchanged.
- After a writable recovery the worker starts with an empty table of references. So each
  unlinked inode is free to go.
- [`Inspection`](../core/src/format2/view.rs) shows a group as a recovery would leave it,
  on top of the read-only classification. `reclaim::orphans` lists inode, kind,
  cursor, size and blocks from there. It takes 42 to 47 device reads in the test, no
  write and no flush.
- Hybrid eligibility and the install floor are as they were. Q6 and Q7 were decided
  [later](q6-q7-outcome.md). Since then a checkpoint writes two blocks more, a commit the
  same, and every open reads the whole ring. The figures on this page are older.

## Budgets

Calculated for eight levels in every tree, with each new or freed block in a bitmap
block of its own, as in [META2c.2](format2-namespace.md#budgets). An insertion takes 23
images at most and a removal 15. The orphan tree is not free: the last column but one
is with it.

| Operation | Calculated | With the orphan tree | Limit |
| --- | --- | ---: | ---: |
| Unlink, rmdir | 15 for the entry, 2 inode records, the anchor | 18 + 23 = 41 | 53 |
| Unlink of an inode that goes at once | Two removals, parent, anchor | 32 | 53 |
| Replacing rename | 23 and 15 for the names, 4 inode records, the anchor. The name in the target is replaced in place, so this is above the real worst case | 43 + 23 = 66 | 81 |
| `O_TMPFILE` | Two insertions, the anchor | 47 | 54, as a create |
| Truncate in one transaction | 137 by the [survey](format2-mappings.md#budgets), and the removal of an old record | 137 + 15 = 152 | 195 |
| Part of a long truncate | Path 8, bitmap blocks 128, and 25 set aside: insertion 23, inode leaf, anchor | 161 | 195 |
| Last part of an inode | The same with 31 set aside: two removals and the anchor | 167 | 195 |
| Final removal without blocks | Two removals, the anchor | 31 | 49 |

**No limit changes, and none has to.** The code does not trust the sum: before each step
of a part it adds up what is touched, the worst step and what is set aside, and stops
below 195. The bitmap blocks of the
end were [missing in that sum](format2-fix3.md) until AFS-META2c-FIX3. 32 leaves, 128 bitmap blocks, 256 data blocks of a data-check chunk, 250
images and the 1,024 steps of other chunks are as they were.

**Release slots.** A plan notes freed extents in a table of the caller. A part takes
what the table has left and ends there. The last part needs up to 28 slots for tree
blocks at eight levels, and a truncate up to 14. A table that is too small gets a
typed `Resource` error and no change. In the test tree 7 slots are enough and 6 are
not. **128 slots always suffice**, and are what the tests use.

| Largest measured | Images | Leaves | Bitmap blocks | Freed |
| --- | ---: | ---: | ---: | ---: |
| First part of a truncate, orphan tree splits up to height 8, mapping tree of height 8 | 133 | 13 | 113 | 122 |
| Part of a removal, inode, orphan and mapping trees of height 8 | 129 | 15 | 125 | 150 |
| Last part there, all three trees collapse | 62 | 5 | 61 | 66 |
| One extent of 4,218,016 blocks | 130 | 1 | 128 | 4,063,554 |
| Unlink that splits an orphan tree up to height 8 | 20 | | | |
| Removal that collapses inode and orphan trees of height 8 | 29 | | | 28 |

The measured trees do not reach the calculated worst case, because no shape has all of
it at once.

## Near-full groups

A record needs a block when the tree is empty or its leaf splits: `h + 1` at most, and
one or two in practice. It comes from the share for deletions, which may take the
last block. Every other purpose leaves a quarter of the reserve. Reclamation itself
allocates nothing: a record changes in place, and removals only free.

| Group, blocks | Reserve | Free when data is refused | After names have taken the share for trees | With a record for every open file | Files | Blocks of records |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 72 | 36 | 36 | 9 | 8 | 1 or 12 | 1 |
| 128 | 64 | 64 | 16 | 15 | 14 | 1 |
| 2,000 | 512 | 512 | 128 | 127 | 9 | 1 |
| 2,000 | 512 | 512 | 128 | 125 | 150 | 3 |
| 96,672 | 759 | 759 | Not tried | 759 | 60 | 1 |

In the last row the directory lost its only block with the last name, which makes up for
the block of the records.

- **No cycle in practice.** Other work stops at a quarter of the reserve, 9 blocks in the
  smallest group here. That holds 9 × 62 = 558 records or more. In a normal group 128
  blocks hold at least 7,936. Each record needs an inode that nobody removes because it
  is open, or work that needs no block.
- **At zero blocks**, which the tests force with a second plan, an unlink that needs a
  record is refused with `NoSpace` before any change. The way out needs no block:
  truncate the file, which frees its blocks in one transaction or with a record that
  exists, checkpoint, so that the blocks can be used, and then unlink it. A file without blocks and without use needs no record.
  With an orphan tree that has room in the right leaf the unlink works at zero too.
- **A long first truncate at zero** needs a record as well, and is refused the same way.
  A shorter one that fits into one transaction works.
- **What came back is used again** by the old rules. In the group of 2,000 blocks 14 to
  64 new blocks fit at once, and about 1,000 after the checkpoint that the plan asked for.
- Two open plans share the last block by promises. The second is refused, and the first
  one stays whole.

The shares are unchanged and stay provisional. These numbers give no reason to change
them.

## Tests

`accept`, `tree` and so on are modules of
[`format2_orphans`](../platform/simulator/tests/format2_orphans.rs). The reader of raw
blocks in [`world`](../platform/simulator/tests/format2_names/world.rs) checks every
state: names against links, records against links, sizes, cursors and mappings, counts of
the anchor, one owner for each block, and the bitmap against all owners. It shares
no code with the reclaimer. `lab::moved_on` compares the raw state before and after each
step, and the [block model](../platform/simulator/tests/format2_files/model.rs) knows
every byte.

| Requirement | Test |
| --- | --- |
| **A** open twice, unlink, go on, close | `accept::an_open_file_outlives_its_name` |
| **B** long truncate, power loss after each of 12 transactions, then a longer file | `accept::a_long_truncate_goes_on_after_every_power_loss`, `a_pending_truncate_guards_what_it_has_cut_off`, `one_file_can_be_finished_first` |
| **C** rename over an open file | `accept::an_open_file_outlives_its_replacement` |
| **D** truncate and removal together, both orders, restarts | `accept::a_truncate_and_a_removal_meet` |
| **E** 600 records, all heights, splits, merges, collapse, a refused ninth level | `tree` |
| **F** full groups of four sizes, the last blocks, two plans | `full` |
| **G** a file up to the greatest size on a group of more than 4 GiB | `huge::a_sparse_file_beyond_four_gib` |
| Every kind of place, inline and tree, one and many transactions, blocks past the end | `shorter::every_place_and_every_length` |
| What works beside a pending truncate | `shorter::operations_beside_a_pending_truncate` |
| Turns, long lines of files in use | `shorter::all_kinds_of_work_take_turns`, `tree::orphans_in_use_do_not_hold_up_others` |
| Directories, `O_TMPFILE`, dropped plans, stale and foreign references, a full table, old answers | `life` |
| Read-only report | `life::a_report_needs_no_write`, `damage::a_report_finds_contradictions` |
| Budgets, a huge extent in portions, small tables | `limits`, `tree::full_paths_*`, `tree::the_tallest_trees_*` |
| Contradictions and who answers for them | `damage` |
| Random lives of files against plain lists | `random`, fuzz target `format2_orphans` |
| Stack, reads, time | `costs` |

Transitions: L to L, LT, U, R and G, LT to LT, L, UT and R, U to UT and R, UT to U and R, R to
R and G, and none to U all occur in these tests, also over a power loss.

### Crash results

Six scripts run in each of the three modes: first record with use and last close, rename
over a file in use and over one without, a long truncate and a longer file, a long
truncate that loses its name, a long removal with a checkpoint, and a second leaf of
records that comes and goes.

| | Two flushes, plain | Two flushes, digests | Data check, digests |
| --- | ---: | ---: | ---: |
| Barriers | 82 | 82 | 80 |
| With every subset of whole blocks | 68 | 68 | 66 |
| Subsets of whole blocks | 1,996 | 1,996 | 2,070 |
| Torn blocks | 9,616 | 9,616 | 9,584 |
| Random masks of sectors | 1,664 | 1,664 | 1,632 |

The barriers include the final checkpoint and an interrupted second recovery. **Not
exhaustive:** barriers with more than 64 subsets get the prefixes, single blocks,
single gaps and random choices, and sectors are sampled. Seeds `0x3d21` to
`0x3d23`. Each image recovers to exactly the old or the new state. From each state, and
from a sample of the others, a new worker then finishes: all names, sizes and
contents stay, and no record, inode or block is left over.

Each device operation of these transactions fails once before and once after its effect. A
failed read leaves the state and the uses as they were, and the second try works. In
the middle of a part it ends the part early, with what is done. A failed commit stops the
writer, and recovery finds the old or the new state. 400 failed flushes with random
losses (`0x3d24`) do the same. [META2c.6](format2-crash.md) has the full matrix.

### Sensitivity

Each change was made alone in a copy, and the new tests had to fail.

| Change | Caught by |
| --- | --- |
| A file in use goes with its last name | 24 tests |
| The worker takes an inode in use | 7 |
| The search returns records in use as work | `tree::orphans_in_use_do_not_hold_up_others` |
| A removal starts at the cursor of the truncate, not at block 0 | 11 |
| The first cursor, or a later one, is one block too far | 16 and 12 |
| An unlink forgets a pending truncate | 14 |
| The end of a truncate forgets the unlink | 6 |
| A longer file, or a write behind the end, while blocks wait | 2 and 4 |
| A record takes ordinary space | 24 |
| The search starts at the first record each time | Two tests never end |
| A name leads to an inode without links | 2 |
| Adoption before the commit | None at first. Now `life::a_file_without_a_name_from_the_start` |
| Old answers of the mapping query stay good | `life::a_step_ends_the_answers_of_an_open_file` |
| A cursor may pass mapped blocks | `damage::committed_contradictions_stop_the_group` |
| A made-up reference reaches an unlinked file | 10 |
| The level of the orphan root stays old | 17 |
| The last close leaves its entry | 29 |
| A round ends too early | 17 |
| A search has no limit | `tree::the_tree_grows_and_goes_away` |
| No release slots kept for the end of a removal | `limits::small_tables_make_small_steps`, `costs::processor_time` |
| The count of blocks is not compared | 15 |

**Two of 25 changes stay without effect**, and both are in code for safety:

- *Nothing set aside for the end of a first part.* By the budgets above the limit of
  128 bitmap blocks ends a part before the images can.
- *Unused blocks of a new record are not given back* when a first part turns out to be the
  whole truncate. The survey counts exactly, so no test comes there. A `panic!` in
  its place was not reached either.

## Costs

Simulator, cold cache behind a checkpoint, a file of 1,120 items in 140 leaves, table of
128 slots. The modes differ only in the flushes of the commit.

| Operation | Device reads | Images | Writes | Leaves | Freed |
| --- | ---: | ---: | ---: | ---: | ---: |
| Unlink of a file in use, first record | 11 | 5 | 6 | | 0, 1 new |
| Removal of an empty file, last record | 9 | 3 | 4 | | 1 |
| First part of a truncate | 91 | 6 | 7 | 14 | 123 |
| Later parts | 71 to 92 | 5 to 6 | 6 to 7 | 14 to 15 | 122 |
| Unlink while a truncate waits | 18 | 3 | 4 | | 1 |
| Part of a removal | 33 | 6 | 7 | 15 | 121 |
| One of 500 orphans, two levels | 16 | 6 | 7 | | 2 |
| Unlink beside 499 orphans | 20 | 4 | 5 | | 0 |

Each commit adds one flush in this table, and none depends on the number of orphans or
the length of the file. A file with 1,190 items in 170 leaves takes 12 transactions.
After 500 insertions in random order 83 to 100 records stand in a leaf, and 63 after 1,200 in
rising order. A call that passes over records in use reads at most 12 blocks.

**Memory.** No memory grows with files, orphans or the length of a file, except the
table of uses that the caller sizes:

| Memory | Bytes on a 64-bit target |
| --- | ---: |
| Entry of `Opens`, for each inode in use | 64 |
| `Handle`, for each reference | 64 |
| `Reclaimer`, for each group | 24 |
| `FileWork`, plan, plan's entry for each image | 81,712, 496, 4,104. `FileWork` had 81,704 before AFS-META2c-FIX3 |
| Release table of 128 entries, with the table of conversions | 9,216 |
| Stack of all orphan cases, release build | 14 KiB on x86-64, 12 KiB on i686 |
| Stack of the namespace crash cases of META2c.2, release build | 15 KiB on x86-64, 13 KiB on i686. Before 13 and 12 |
| Stack of the file cases of META2c.3, release build | 13 KiB on x86-64, 12 KiB on i686. Before 14 and 12 |

**Names take 2 KiB more stack than before.** A name's removal now also holds the place of
an orphan record. 15 KiB is very close to the 16 KiB of many kernel threads. To need less is
the work of AFS-KCORE1. The orphan cases take 16 KiB in a build with `opt-level = 1`.

**Processor time**, release build, one machine, with a file of one-block extents. Only the
proportions count:

| Slots of the table | Steps | Time of a step | Of it the commit |
| ---: | ---: | ---: | ---: |
| 16 | 195 | 1.5 ms | 0.4 ms |
| 32 | 74 | 2.8 ms | 0.6 ms |
| 64 | 34 | 6.2 ms | 1.1 ms |
| 128 | 16 | 10.6 ms | 1.6 ms |
| 256 | 7 | 21.9 ms | 3.2 ms |


80 % of the instructions (callgrind) decode and sum up the bitmap block again for each
released extent, in `Bitmap::decode` and `Bitmap::summary`. That is the allocator's
way since META2c.1, and it grows with the extents and not with their square. The check of
the last mappings at the commit, which does [grow with the
square](format2-mappings.md#work-of-the-check-at-the-commit), only looks at new mappings.
A part makes at most a few, so it does not show here. To keep the decoded page
between two releases would be the first thing to try. That is performance work and
not in this stage.

[AFS-METAPERF1](metaperf1.md#reclamation) made both functions faster and kept every decode. It has the new times and
what is left for a reuse of the page.

## Limits

- Simulator and portable core only. No mount, no thread, no system call.
- One group. Rename and link between groups are refused as before.
- No name for an `O_TMPFILE` inode.
- Extended attributes do not exist yet. Their blocks must join the removal.
- A crash loses the unlinked files that were in use. Every file system does.
- Whole-volume ownership, a count of all links and orphans that nobody can reach through
  a record are [META2c.5](format2-fsck.md). The full crash matrix is
  [META2c.6](format2-crash.md). The stack is AFS-KCORE1.

## For the owner to decide

**The owner approved items 1 to 4 on 2026-12-25,** and later that day
[item 5](format1.md#decisions-of-2026-12-25): 41 images with the call, and 28 for ordinary
links. The call is not implemented.

1. A record is also written for a **closed file that still holds blocks**. The
   specification asks for one only while the file is open.
2. An operation on blocks behind a pending truncate returns **`Pending`** and does not wait
   or help by itself.
3. A **replaced or removed open directory** stays as an orphan and takes no new entries.
4. The **shares of the reserve** stay as they are, on the evidence above.
5. The **budget of a link** for `O_TMPFILE` with `linkat`: 41 instead of 28, in the
   stage that adds the call.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --check`, workspace and fuzz | Pass |
| Clippy with `-D warnings`, workspace and fuzz, CI toolchain 1.100.0 | Pass |
| `cargo test --workspace --locked`, without optimization | 750 passed, 0 failed, 35 ignored. The ignored tests need `/dev/fuse`, host tools or a large disposable image |
| Format 2 in release: codecs, journal, trees, names, files, orphans | 77, 78, 90, 75, 112 and 60 passed |
| The same on i686 | The same numbers passed |
| Core without default features, three no-OS builds, API docs with `-D warnings` | Pass |
| Comparison of the 71 dumped blocks | Pass |
| All 19 fuzz targets, 4,096 runs with the CI flags | Pass |
| `format2_orphans` and `format2_files` with the seeds 116 to 119, `format2_tree_walk` with 116 to 118, 4,096 runs each | Pass |
| Relative links in `doc/`, `git diff --check` | Pass |

**Time in CI.** The new suite took 91 s with `opt-level = 1` here, and the new fuzz target 158 s for
its 4,096 runs. An early version of the target needed more than 600 s, and nearly all inputs
that it kept were long lives. Lives are now shorter and the length of an input chooses
its kind, which also reached more code. No older workload changed.

With all 19 targets the fuzz job took 1,049 s in CI, of a limit of 20 minutes. The six
older targets needed only 73 s of it. So the targets of format 2 have a job of their own,
`fuzz-format2`, in two parts that run at the same time: single blocks and the journal, and
trees, files and orphans. Runs, seeds and limits are the same.
