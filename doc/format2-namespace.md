# AFS-META2c.2 · Dynamic inode and directory trees

**Second part of stage 3 of the [implementation plan](format1.md#implementation-plan),
provisional.** Files and directories of one group now live in inode and
directory trees that grow and shrink through real operations. The changes use
the [view, claims and allocator](format2-trees.md) of META2c.1 and commit
through [journal 5](format2-journal.md). Everything runs in the simulator. No
mount, CLI, probe or default uses it, and the layout is unchanged.

**Limits first.** Files stay empty in this part: no operation writes, truncates or frees
file data. [META2c.3](format2-mappings.md) adds that. The last name of an open file, or
of a file with blocks, was refused in this part. [META2c.4](format2-orphans.md) keeps
such a file as an orphan. [META2c.5](format2-fsck.md) adds an offline check. There is no
mount and no operation across groups. The [Q6 and Q7
outcomes](format2-journal.md#journal-damage) apply unchanged. The figures below are
older than the [tail change of 2026-12-25](q6-q7-outcome.md): a checkpoint now writes
two blocks more, and a commit the same. META1, META2, the rest of META2c and the freeze
stay open. The results are bounded simulator runs, not a proof, and nothing was timed.

## Code

All three modules are `no_std`, forbid unsafe code and allocate nothing.

| Path | Contents |
| --- | --- |
| [mutate.rs](../core/src/format2/mutate.rs) | The change engine for any tree kind, and `Workspace` |
| [names.rs](../core/src/format2/names.rs) | Name rules, buckets, lookups, listings, parent walks. Read only |
| [namespace.rs](../core/src/format2/namespace.rs) | `Namespace`: `create`, `link`, `unlink`, `rmdir`, `rename` |
| [alloc.rs](../core/src/format2/alloc.rs) | New: undo of a refused operation, return of a fresh block, the `Unfinished` state of a plan |
| [tree.rs](../core/src/format2/tree.rs) | New: a walk that keeps its path, and the check of a new root |

## Changing a tree

The engine sees a block as a list of items and rebuilds it from the items of
at most two old blocks. Fixed records count against slots, slotted entries
against bytes. The mapping trees of [META2c.3](format2-mappings.md) use the same engine,
and so does the [orphan tree](format2-orphans.md).

**Insertion.**

1. Walk to the leaf once and keep the checked pages of the path. From them
   the number of new blocks is known exactly. If all eight levels are full,
   refuse the ninth level.
2. Promise and allocate those blocks.
3. Work from the leaf up, without a read. A full block splits at the item
   nearest to the middle of its bytes. No item takes more than half a leaf,
   so both halves always fit. The left half keeps its address.
4. If the root splits, a new root names both halves. Its first separator is 0.

A full block at the right edge of the inode tree stays full, and the new
inode opens the next block. Issued numbers only rise, so half-empty leaves
would never fill.

**Replacement.** The same path with one item left out. A longer entry can
split its leaf. In a rename inside one leaf the old entry's space counts as
free. This way is tried before a new level is refused, so a full tree of eight
levels does not hinder it. If the new name comes first in a gap, the separators
above are lowered in place.

**Removal.** From the leaf up:

- An empty block leaves the tree, and its parent loses an entry.
- A block below a third of its capacity takes in one neighbor under the same
  parent, the left one if there is one. If both fit, they become one block at
  the left address. Else they share their items evenly and one separator moves.
- A root with one child gives way to it, repeatedly if the child has one child
  too. The last entry of a directory frees the whole tree.
- Each block from the surviving child down to the new root, also a leaf, is
  read and checked first. It has to keep the key range that it had below the
  old root. A child that has just taken in its neighbor covers both ranges. The
  new root must be allocated in the bitmap and must not be in the plan's list
  of released blocks.

**Separators** stay lower bounds. A removal changes none, so gaps can appear.
A key that falls into a gap lowers the first separator of each node that it
passes. Every block is still checked against the key range inherited from all
ancestors.

**Occupancy.** A split leaves about half, and a merge starts at a third. Between
the two, alternating changes at one place neither split nor merge. No minimum
is promised: a block whose parent has no other child can stay sparse. The
runs below ended at 78% to 85% full after creations.

**One plan, several operations.** Later operations see the blocks and roots of
earlier ones through the plan's view. A block that is staged twice takes one
image. A block that the plan allocated and no longer needs is free again at
once, and a staged block that leaves the tree drops its image. After 27
creations and 40 removals in one plan, 3 images are left.

**Promises of a plan.** After an operation the plan keeps what it uses, plus
what was promised and unused before the operation. This holds for images and
for the blocks of each purpose. An operation that leaves less behind also gives
back the promise for it, so a plan's promises follow its present use and not
its past peak. The caller's own unused promises, other plans and the
allocator's search are not touched.

## Names

- `key = ((H >> 9) << 7) | c` as [specified](format1.md#directories),
  through the existing `entry_key`. An insertion reads the whole bucket,
  compares full names and takes the lowest free `c`. A hole ends no search,
  and a duplicate behind a hole is found. A bucket with 128 names is
  `BucketFull`.
- Surviving entries keep their keys, so cookies stay valid. The cookie of an
  entry is `key + 3`, of `.` 1 and of `..` 2. Both are made up from the
  directory's record. A listing starts anew from its cookie, and a name that
  exists all the time appears once.
- An empty directory has an empty data fork, size 0 and no block.

## Operations

Each operation checks everything first, then reserves, then changes. A refusal
undoes its own promise, and the plan keeps its earlier operations. After an
error behind the first change the plan is `Unfinished`: it accepts neither a
commit nor another operation. Nothing is visible before the commit.

| Operation | Changes |
| --- | --- |
| Create, mkdir | A new inode with the anchor's `next_inode`, the entry, the parent's record, the anchor |
| FIFO, socket, device ([AFS-POSIX1](posix1.md#file-types)) | The same as for a file |
| [Symlink](#symlinks) | The same, and for a long target one new data block |
| Link | The entry, the file's and the parent's record |
| Unlink, rmdir | The entry, the parent's record, the file's record or its removal with the anchor |
| Rename, with or without replacing | New entry, old entry, both parents, the moved inode, the replaced one |
| [Change of attributes](posix1.md#changes-of-attributes) | The inode's record |

- `next_inode` only rises, so a committed number never returns. Number
  2^56 - 1 is issued once and then `InodeNumbers` follows. An aborted plan
  issues nothing.
- A new inode's generation is the sequence of its transaction. No later operation changes it.
- Times come from the caller. A name change sets the parent's modification
  and change time, and any record change sets the change time and adds one
  to the change counter.
- Directory links are two plus the subdirectories. Size is 4,096 times the
  blocks of the tree.
- A directory move changes the parent in its record in the same transaction.
  It is refused below itself. The walk to the root reads at most as many
  parents as the anchor counts directories, and checks that each exists, is a
  directory and is its own parent only at inode 1.

| Error | Linux |
| --- | --- |
| `Name`, `Attributes`, `Cycle` | `EINVAL`, too long a name `ENAMETOOLONG` |
| `Target` | `ENOENT` if empty, `ENAMETOOLONG` above 4,095 bytes, `EINVAL` with a NUL byte |
| `NotFound`, `Exists`, `NotDirectory`, `NotEmpty` | `ENOENT`, `EEXIST`, `ENOTDIR`, `ENOTEMPTY` |
| `IsDirectory` | `EISDIR`, `EPERM` for a hard link |
| `Root`, `CrossGroup`, `Links` | `EBUSY`, `EXDEV`, `EMLINK` |
| `BucketFull`, `Height`, `InodeNumbers`, `Plan(NoSpace)` | `ENOSPC` |
| `TooManyOpen` | `ENFILE`: the table of [open references](format2-orphans.md#open-references) is full. `Open` and `Data` are gone since META2c.4 |
| `View` | `EIO` |

A rename between two names of one inode changes nothing and reports
`Unchanged`, without a write or a flush. Without permission to replace it is
`Exists`. The new name is checked against the inode first, as for any other
target. Two names of a directory, or of a file with one link, are damage.

### Symlinks

[`Files::symlink`](../core/src/format2/symlink.rs) (META2c.7) makes a symlink in one
transaction. A target of up to 112 bytes lies in the inode. A longer one, up to 4,095
bytes, takes one new block. That block goes the way of file data, not through the ring:
it is durable before the descriptor in the two-flush order and named by it with
`DATA_CHECK`. With `INTEGRITY` it has a digest. The rest of the block is zero.

- The target is checked for its length and for NUL bytes. It is not resolved.
- A target never changes. `read_link` returns it, also from an open plan or through an
  open reference after the last unlink. A target that does not match its digest is
  `Damaged` (`EIO`).
- An unlink of the last name removes a short symlink at once. A long one becomes an
  [orphan](format2-orphans.md), and the worker frees its block.
- A long target counts against the data blocks of its plan. With `DATA_CHECK` that are 256.

| Target | Images | Data | Writes | Flushes |
| --- | ---: | ---: | ---: | --- |
| 1 to 112 bytes | 3 | 0 | 4 | 1 |
| 113 to 4,095 bytes | 4 | 1 | 6 | 2, or 1 with `DATA_CHECK` |

The table is for a small group without a split, from
[`symlinks::both_forms`](../platform/simulator/tests/format2_files/symlinks.rs). The
other tests there cover each limit, short tables, a full group, a failed read at every
step and damaged targets.

**Damage between trees.** A walk cannot see that an entry names a missing
inode, that types differ, that a subdirectory names another parent, that
parents do not reach the root, or that a counter is wrong. The operations
check these where they pass. The rule of
[META2c.1](format2-trees.md#source-of-a-failed-check) holds: the same question
is put to the committed state. If that fails too, the group stops. If only the
plan is wrong, the group goes on. A failed read decides nothing.

**Empty directories.** A live directory without a block has no subdirectory, so
it has exactly two links. Each lookup of a directory checks this, and so does
each operation that takes the last name out of one. A record without links is
no live directory. It is `NotFound` and not judged, because it is an
[orphan](format2-orphans.md#open-references) in use.

**Counters.** An operation stops if a counter does not allow its change: the
links or blocks of a directory, the anchor's inodes or directories, or
`next_inode`. Before an inode goes, the anchor's two counts are checked as they
would be afterwards: the root is left, and there are no more directories than
inodes. If only whole operations have changed the plan, they have kept
the counters in step, so the committed state is wrong and the group stops. If
the caller has staged something itself, the committed state is asked:

| Counter | Question to the committed state | Blocks at most |
| --- | --- | ---: |
| `next_inode` | Does its place in the inode tree lie behind the last inode? | 9 |
| Links and blocks of a directory | Do they fit its tree? The first 24 blocks are counted. If they are not all, the counts are lower bounds. The subdirectory that is moved or removed counts as one | 42 |
| Inodes and directories in the anchor | The same with the inode tree, also for the inodes that are no directories. The inode that goes counts as one of its kind | 34 |
| An inode or name that vanished | The same lookup, or the directory's tree | 42 |

These reads happen only after a failed check. They scan no whole tree, except
one of at most 24 blocks. **Limit:** a wrong counter of a larger tree can need
several operations in one plan to show. If the caller has also staged blocks
itself, and the bounded count finds nothing wrong, the operation fails and the
plan has to be dropped, but the group goes on. The next plan without own edits
stops it. Recounting everything is [FSCK](format2-fsck.md)'s work.

## Budgets

`h` is the height, at most 8. The table counts logged images, with every new or
freed block in a bitmap block of its own.

| Part | Images at most |
| --- | ---: |
| Insertion | 23: seven splits with two blocks each, a new root, eight bitmap blocks. At height 8 the root cannot split: 22 |
| Removal | 15: two for each of seven levels, one for the root. A merge writes one block and frees one, an even share writes two |
| Record change, anchor | 1 each |

| Operation | Derived | Documented limit | Largest in the cost and tall-tree tests |
| --- | ---: | ---: | ---: |
| Create, mkdir | 2 × 23 + 2 = 48 | 54 | 26 |
| Long symlink | 48 + 1 for the bitmap block of its data = 49 | 56 | Not in these tests |
| Link | 23 + 2 = 25 | 28 | 3 |
| Unlink, rmdir | 2 × 15 + 2 = 32 | 53 | 30 |
| Rename without a target | 23 + 15 + 3 = 41 | 81 | 5 |
| Replacing rename | 1 + 2 × 15 + 4 = 35 | 81 | 6 |
| Final inode removal, inside an unlink | 15 + 1 = 16 | 49 | Not counted alone |

The table is that of this part. An orphan record adds an insertion of 23 images to an
unlink and a replacing rename, which [still fit](format2-orphans.md#budgets).

All documented limits hold and stay as they are. An operation promises the
documented number and gives back what it does not use. The code refuses to go
past the promise.

**Freed blocks.** One deletion from a tree frees at most `max(1, 2h - 2)`
blocks. The specification said `h` before, which was too low. The worst case is
a tree of height 8 whose root has two children, each a chain of seven blocks
with one entry. Removing the item of one chain frees its 7 blocks and the root.
The other chain then has one child at every level, so 6 more nodes go and its
leaf becomes the root: 14 blocks. The image limits hold as they are, because
these blocks are freed and not written. An unlink that affects two trees of the
greatest height needs 28 slots in the caller's list of released extents. The
code checks this before the first change.

## Memory

| Memory | Bytes on a 64-bit target |
| --- | --- |
| `Workspace`, from the caller | 77,824: two paths of eight pages, one neighbor, two outputs. Since [KCORE1d](kcore1.md#who-owns-what) also 1,784 of notes, and a host can supply the pages |
| Stack of any operation in the crash cases, release build | 13 KiB, measured by overflowing child processes in steps of 1 KiB. 61 KiB in a debug build and 12 KiB on i686 in release |
| Allocator and plan | As in [META2c.1](format2-trees.md#costs) |

Nothing depends on the number of files, the length of a directory or the size
of the volume. There is no table of inodes or names.

## Tests

[format2_names.rs](../platform/simulator/tests/format2_names.rs) has 75 tests.
Its checker parses raw blocks with its own code. It compares reachable blocks
with the bitmap, and recomputes counters, link counts, parents, sizes and
types. The [model](../platform/simulator/tests/format2_names/model.rs) is a pair
of ordered maps and knows nothing of blocks.

| Requirement | Tests |
| --- | --- |
| Both roots split in one transaction; after commit, checkpoint, recovery and second reopen; contraction to an empty fork; both orders | [accept](../platform/simulator/tests/format2_names/accept.rs): `inode_and_directory_roots_split_together` |
| Move over an empty directory, parents in one leaf and in two, refusal below itself | accept: `a_directory_moves_over_an_empty_one` |
| 1,200 live files, four directories, five name lengths, four orders of filling and emptying | [scale](../platform/simulator/tests/format2_names/scale.rs): `ascending_names`, `descending_names`, `mixed_names_and_alternating_removals`, `alternating_names_and_mixed_removals` |
| Random mixtures of all operations against the model, with reopening | scale: `random_operations_*` |
| Cookies, resumed listings, listings during changes | scale: `check_listing`, `a_listing_survives_changes_between_its_calls` |
| Full bucket, holes, duplicates behind holes, buckets across leaves and nodes, stable keys | [buckets](../platform/simulator/tests/format2_names/buckets.rs) |
| Splits, merges and collapses at heights 1 to 8, the ninth level, bitmap blocks all distinct | [deep](../platform/simulator/tests/format2_names/deep.rs) |
| Every namespace error, with nothing written and nothing left promised | [refusals](../platform/simulator/tests/format2_names/refusals.rs): `namespace_errors`, `other_groups_open_files_and_bad_attributes`, `counters_at_their_limits`, `files_with_blocks_wait_for_reclamation` |
| Images, storage and released slots run out | refusals: `budgets_refuse_whole_operations` |
| Ten kinds of damage between trees, a mistake in a plan, bounded parent walks | refusals: `damage_between_trees_stops_the_group`, `a_mistake_in_a_plan_stays_in_the_plan`, `parent_walks_are_bounded` |
| Several operations in one plan, dropped and stale plans, undo of a refusal | [shared](../platform/simulator/tests/format2_names/shared.rs) |
| Power loss in commit, checkpoint and recovery; each device error; failed flushes; half-done operations | [crash](../platform/simulator/tests/format2_names/crash.rs) |
| Work, memory, stack, almost full groups | [costs](../platform/simulator/tests/format2_names/costs.rs) |
| Checks before a promotion to root: 112 damaged survivors at heights 2, 3, 5 and 8 on both sides, in pins and in the plan, released blocks, each failing read | [review](../platform/simulator/tests/format2_names/review.rs): `a_damaged_survivor_does_not_become_the_root`, `a_damaged_pin_does_not_become_the_root`, `a_staged_survivor_is_judged_in_the_plan`, `a_released_block_does_not_become_the_root`, `failed_reads_of_a_survivor_decide_nothing` |
| Source of a failed check below a root that the running rename has made | review: `a_new_root_does_not_hide_the_source` |
| Promises after a plan shrinks: one block above the reserve, 57 images, 600 cycles, refusal, abort, commit, a competing plan, the caller's promises | review: `a_returned_block_can_be_promised_again`, `returned_images_can_be_promised_again`, `promises_do_not_pile_up`, `a_shrinking_plan_leaves_other_promises_alone` |
| Committed damage beside four kinds of unrelated edits, the same damage only in the plan, each failing read, trees larger than a recount, the stated limit | review: `unrelated_edits_do_not_hide_committed_damage`, `contradictions_of_a_plan_stay_in_the_plan`, `a_failed_read_leaves_a_contradiction_open`, `a_recount_of_a_large_tree_is_bounded`, `a_wrong_count_shows_after_several_operations`, `whole_operations_need_no_recount` |
| Rename inside a full leaf at eight levels: equal, shorter and longer names, a real need for a ninth level, other cookies, the first place of the tree | review: `a_rename_inside_a_full_leaf_needs_no_ninth_level`, `a_rename_to_the_first_place_of_a_full_leaf` |
| Two names of one inode, sound and damaged, committed and in the plan | review: `a_rename_between_two_names_checks_both` |
| An anchor that would count more directories than inodes: unlink and replacing rename, in pins and homes, alone and beside four kinds of edits | [counters](../platform/simulator/tests/format2_names/counters.rs): `an_anchor_that_counts_a_file_as_a_directory_stops_the_group` |
| The same in a tree larger than a recount, and a large group of directories only that is sound | counters: `the_removed_file_is_evidence_in_a_large_tree`, `a_planned_file_is_no_evidence_against_the_group` |
| A directory that gets empty, or is empty, with a link too many: six and seven operations, lookups and listings | counters: `a_directory_that_gets_empty_with_a_link_stops_the_group`, `an_empty_directory_with_a_link_stops_the_group`, `reading_an_empty_directory_checks_its_links` |
| Both only in the plan, each failing read, damage that shows late in a plan | counters: `wrong_counters_of_a_plan_stay_in_the_plan`, `failed_reads_leave_wrong_counters_open`, `a_wrong_counter_shows_after_the_second_removal` |
| The same operations on sound groups with commit, checkpoint and recovery, and a directory record without links | counters: `sound_counters_pass_every_check`, `a_directory_without_links_is_not_judged` |

**First acceptance test.** The fifteenth file of 255-byte names turns two full
leaves into two trees of three blocks with 8 images. Sixteen inodes, one
directory, two links, size 12,288 and 6 used blocks. All four states are equal
in both commit orders. After 15 removals one block is left, the directory has
no fork, and the next file gets number 17.

**Second acceptance test.** The moved directory keeps its number and
generation. `/src` goes from 3 to 2 links and `/dst` stays at 3. The replaced
directory and the leaf of `/src` are gone and nothing else is.

**Fixtures.** Tall trees and full buckets are
[planted](../platform/simulator/tests/format2_names/plant.rs) on a volume at
rest. For a bucket, foreign names are stored at positions of a real name. The
production hash stays in use. Every change to a planted tree is a real
operation. The acceptance and scale tests plant nothing.

**Runs in a release build.** A debug build does a quarter of the random ones.

| Run | Seed | Size |
| --- | --- | --- |
| Filling and emptying, twice each | `0x3c01` to `0x3c04` | 1,200 files each, 130 to 141 blocks, at most 8 images |
| Random operations, one order each | `0x3c11`, `0x3c12` | 20,000 each, 66 reopenings, up to 2,246 inodes, at most 9 images |
| Random changes in tall trees | `0x3c31` | 4,964 operations, inode trees of all eight heights |
| Random plans | `0x3c41` | 800 plans with 5,826 committed operations, 261 dropped, at most 50 images |
| Listing during changes | `0x3c21` | 400 names |

**Power loss.** Seven operations in both orders, seeds `0x3c51` and `0x3c52`: a
creation with two root splits, mkdir, link, an unlink with contraction and root
collapse, a rename in one directory, a replacing move and an rmdir that empties
a directory. Each history has a recovery, the commit, a checkpoint and a second
recovery with the transaction still in the ring.

| Kind of state | Coverage |
| --- | --- |
| Whole blocks lost or kept | All subsets at every barrier, except 3 of 10 barriers of the creation with splits, which use prefixes, single blocks, single gaps and 32 random choices |
| Torn blocks | Each block at each of 7 sector boundaries, both ways, with and without the others. Plus 16 random masks per barrier |
| Device errors | Each read, write and flush from the first check to the end of the checkpoint, failing before and after its effect |
| Failed flushes that lose part of the cache | 168 random subsets, seed `0x3c53` |
| Read errors inside an operation in a plan | Each read. 16 plans stayed usable and 9 were spoiled |

Recovery always gave the whole state before or after the operation, and the
later one once acknowledged. [META2c.6](format2-crash.md) has the complete crash matrix with real
operations, also with integrity off.

**Sensitivity.** Each of these 27 faults was put into a scratch copy, one at a time, and
removed again. Every one fails at least one test:

| Fault | A failing test |
| --- | --- |
| Do not lower a separator for a key in a gap | `a_key_in_a_gap_lowers_the_separators_on_its_way` |
| Move the wrong separator, or drop the wrong child after a merge | `inode_and_directory_roots_split_together`, `every_device_error` |
| Never merge | `sparse_paths_merge_at_every_level` |
| Stop after one level when the root gives way | `the_tallest_trees_collapse_in_one_step` |
| Allow a ninth level | `a_ninth_level_is_refused` |
| Put an exchanged entry at the wrong place | `random_operations_*` |
| End a bucket one early, end at a hole, or take the last hole | `a_full_bucket_refuses_and_stays_searchable`, `the_lowest_hole_is_taken_and_no_hole_hides_a_name` |
| Shift the cookie by one | `a_listing_survives_changes_between_its_calls` |
| Allow one parent less in a walk | `parent_walks_are_bounded` |
| Blame every failure between trees on the plan, or on the group | `damage_between_trees_stops_the_group`, `a_mistake_in_a_plan_stays_in_the_plan` |
| Do not count a removed directory, or a replaced one in the links | `a_directory_moves_over_an_empty_one` |
| Reuse an inode number | `inode_and_directory_roots_split_together` |
| Keep the old parent, or skip the cycle check | `a_directory_moves_over_an_empty_one` |
| Do not subtract freed blocks from the size | `inode_and_directory_roots_split_together` |
| Do not undo a refused operation | `a_refusal_between_two_new_blocks_undoes_the_first` |
| Commit after an operation failed half-way | `a_half_done_operation_cannot_be_committed` |
| Let creations use the reserve | `nearly_full_small_groups` |
| Do not return a fresh block, or lose an image with it | `one_plan_grows_and_shrinks_the_same_trees` |
| Ignore open files | `other_groups_open_files_and_bad_attributes` |
| Do not check the slots for freed blocks | `budgets_refuse_whole_operations` |

The first run missed three of them (the gap, the undo and the returned block),
and the tests named here were added or extended for them. It also missed a
special case for a rename inside a full bucket. No test can reach that case
without 128 colliding hashes, so it was removed: such a rename is
`BucketFull`.

**First review of PR #48.** Five findings and one that turned up during the
corrections. The tests in
[review](../platform/simulator/tests/format2_names/review.rs) were first run
against the unchanged core of `aaf07cd`. There 17 of the 19 fail, in each
finding's part, and the two controls pass
(`contradictions_of_a_plan_stay_in_the_plan`, `whole_operations_need_no_recount`):

| Finding | On the reviewed revision | Now |
| --- | --- | --- |
| A surviving leaf became the root unread, and a chain lost its key range | `Changed` for a leaf with a foreign key, for a released leaf and for a bad staged one | Refused, with the source found |
| A returned block or image stayed promised | `NoSpace` for the third step with one block above the reserve. A limit of 4 with 3 images in use | Both succeed |
| Any edit of the caller hid committed damage between trees | The group went on beside an unchanged anchor | It stops |
| A ninth level was refused before the same leaf was tried | `Height` | Done with 3 images and no new block |
| Two names of one inode were not compared with it | `Unchanged` for an entry with a wrong type | Refused, and the group stops |
| A failed check below a root made by the running rename was looked up from that root in the committed state | A mistake of the plan stopped a sound group | Only the plan fails |

24 more faults were put into scratch copies of the corrected code: each new
check, bound, promise and question left out or changed. Every one fails at
least one test. Two of them passed at first, and the test of failed reads was
sharpened and `whole_operations_need_no_recount` added for them. A 25th, asking
the committed state again when there is no plan, changes nothing but the number
of reads.

**Second review of PR #48.** Two findings about counters. The 11 tests in
[counters](../platform/simulator/tests/format2_names/counters.rs) were run
against the core of `73313ab`: 9 fail, and the two controls pass
(`sound_counters_pass_every_check`, `a_directory_without_links_is_not_judged`):

| Finding | On the reviewed revision | Now |
| --- | --- | --- |
| The last name of a file goes while the anchor counts every inode as a directory | `Plan(Image)` from the anchor's codec behind the first change. The group went on | `Directories` before any change, and the group stops |
| A directory gets empty, or is used while empty, with three links | The operation succeeded | `LinkCount`, and the group stops |

Of 13 faults put into these checks, 12 failed a test at once. The last took a
file that only the plan has as evidence against the group, and
`a_planned_file_is_no_evidence_against_the_group` was added for it.

`failed_reads_leave_wrong_counters_open` counts the reads of each of 17 refused
operations for each place of the damage, then lets every one of them fail once.
Each time the error is that read's, nothing is written or flushed, and the
retry gives the answer. The group stops then if the damage is committed, and
goes on if only the plan has it.

| Place of the damage | Reads, each failed once | Answer from the same plan | From a new plan |
| --- | ---: | ---: | ---: |
| Committed, in pins | 77 | 53 | 24 |
| Committed, in the home blocks | 138 | 102 | 36 |
| Only in the plan | 134 | 104 | 30 |

The first version of this test took pins and homes in turns and ended with the
shorter one. So it missed 44 of the 138 reads with damage in the home blocks,
in 13 of the 17 cases. All of them passed when added, without a change to the
core. `sound_counters_pass_every_check` now also compares the result of each
operation in a plan with the expected one, where it only counted results
before.

## Costs

Counts from the tests, not times. The group has 4,000 files in one directory,
and both trees have three levels. "Cold" means right after a checkpoint. The
last column repeats the operation on other names while earlier blocks are still
pinned.

| Operation | Blocks visited | Device reads, cold | Images | Written, KiB | Reads and pin hits, warm |
| --- | ---: | ---: | ---: | ---: | --- |
| Create | 13 | 15 | 4 | 20 | 15, 0 |
| Mkdir | 13 | 15 | 4 | 20 | 10, 4 |
| Link | 16 | 19 | 3 | 16 | 14, 4 |
| Unlink, one of two names | 16 | 19 | 3 | 16 | 10, 8 |
| Unlink, last name | 16 | 19 | 4 | 20 | 14, 4 |
| Rmdir | 16 | 19 | 4 | 20 | 10, 8 |
| Rename in one directory | 20 | 23 | 4 | 20 | 16, 6 |
| Rename between directories | 24 | 27 | 4 | 20 | 18, 8 |
| Replacing rename | 34 | 39 | 6 | 28 | 24, 14 |
| Directory move | 26 | 34 | 5 | 24 | 19, 15 |

None of these except the directory move allocates, frees or searches the
bitmap. Each metadata-only commit has one flush. Images include the
anchor and bitmap blocks. Written bytes add the descriptor.

| Change of shape, cold | Visited | Reads | Staged hits | Images | New | Freed | Bitmap searches | KiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Create with two root splits | 6 | 10 | 1 | 8 | 4 | 0 | 4 | 36 |
| Mkdir, first entry of its parent | 3 | 7 | 1 | 4 | 1 | 0 | 1 | 20 |
| Unlink, merge and root collapse | 10 | 14 | 0 | 4 | 0 | 2 | 0 | 20 |
| Replacing directory move | 27 | 35 | 2 | 5 | 0 | 1 | 0 | 24 |
| Rmdir, last entry | 6 | 9 | 1 | 3 | 0 | 1 | 0 | 16 |

Every operation with a new block reads one summary block, or none if it is
still in memory.

| Tallest shapes | Height 2 | 4 | 7 | 8 |
| --- | ---: | ---: | ---: | ---: |
| Images when both paths split at every level | 11 | 17 | 26 | Refused |
| Images when both trees collapse to a leaf | 6 | 14 | 26 | 30 |

| Refusal or failure | Visited | Device reads |
| --- | ---: | ---: |
| Name exists, or does not | 5 | 7 |
| Directory below itself | 15 | 21 |
| Damage between trees, with the search for its source | 3 to 10 | 5 to 31 |
| The same beside the caller's own edits, including the reads of those edits | | At most 33 |
| Counters of trees with more than 30 blocks, beside an unchanged anchor or with damage in pins | | 32 to 43 |

A rename between two names of one file visits 7 or 8 blocks with 11 to 13 reads
in a group of a few blocks. It has one lookup more than before the review. The
check before a collapse reads the new root, if it is a leaf, and at most one
bitmap block. The second review added no read to an operation that succeeds.
An empty directory with a link too many is now found by its lookup. Then the
whole lookup is repeated in the committed state, with 11 reads in place of 6 in
the small test group. No budget changes.

**Repeated work.** An operation walks the same path more than once: a create
looks up the parent, reads the bucket, finds the place of the inode and of the
name, and walks to the parent's record again. The second walk of a name and the
second walk of a record could reuse the first. That needs a way to keep a path
valid across the other changes of the operation, and a page cache on the Linux
path would remove most of these reads anyway. A block that changes several
times is sealed each time but logged once.

### Reserve

Groups are filled with files of 10-byte names until a creation is refused. Then
names grow to 255 bytes until a rename is refused. Then everything is removed.

| Space | Reserve | Files | Free after creations | Renames done | Free after renames | Most new blocks, create and rename |
| ---: | ---: | ---: | ---: | ---: | ---: | --- |
| 64 | 32 | 385 | 32 | 197 | 8 | 2, 2 |
| 128 | 64 | 745 | 64 | 563 | 16 | 2, 1 |
| 1,200 | 512 | 8,650 | 513 | 4,300 | 128 | 3, 1 |

- Creations stop at the reserve and renames at a quarter of it, as META2c.1's
  shares say. Removal allocated no block at any point and emptied each group.
- The derived worst case is 16 new blocks for a creation and 8 for a rename.
  In the smallest group, 24 blocks between the two floors are open to renames
  alone, which covers three of the worst case.
- The shares are unchanged. META2c.3 has [measured file
  data](format2-mappings.md#near-full-groups). META2c.4 adds [those of
  reclamation](format2-orphans.md#near-full-groups).

## Fuzzing

[format2_tree_walk](../fuzz/fuzz_targets/format2_tree_walk.rs) has a fifth seed:
a group with four nested directories and eight names in one bucket of a tree
with three levels. The input edits records, counters, separators and entries and usually
seals the blocks again. Then it looks up names, lists directories whole and line by
line, and asks for ancestors. The target checks that each question ends within
its bound, that a found inode is live and has the type of its entry, that both
listings agree, and that an ancestor of a directory is also one of its parent.

## Owner decisions

Given on 2026-12-22 in the first review of PR #48:

1. One tree deletion frees at most `max(1, 2h - 2)` blocks. The
   [image limits](#budgets) stay, and an unlink keeps 28 release slots for two
   trees of the greatest height.
2. The shares of the reserve are accepted provisionally. Create, mkdir and link
   use `Ordinary` space, also for tree blocks, so new names cannot use up what
   overwrites need. A rename may use `TreeGrowth`, because it adds no name.
   Deletion needs no new block.
3. The merge threshold of a third and the full leaves at the right edge of the
   inode tree are accepted. Both are policy, not format.
4. Confirmed committed damage between trees stops the group.
5. An inode number is skipped if its creation is removed in the same plan and
   the plan commits.

## Open

- Stack: 13 KiB in a release build here, 15 since META2c.4, and [less than 4,096
  bytes since KCORE1d](kcore1.md#kcore1d-paths-and-names-in-little-stack), also with a kernel's flags as far
  as its report can see. File operations take more.
- The [limit](#operations) for counters of large trees beside the caller's own
  edits.
- META2c.5: [FSCK](format2-fsck.md), which recounts links, sizes, parents and buckets.
  Done.
- [META2c.6](format2-crash.md): the full crash matrix with real operations. Done.
- Operations across groups, permissions and hard links between groups.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --check`, workspace and fuzz | Pass |
| Clippy with `-D warnings`, workspace and fuzz, CI toolchain 1.100.0 | Pass |
| `cargo test --workspace --locked` | 573 passed, 0 failed, 35 ignored. The ignored tests need `/dev/fuse`, host tools or a large disposable image |
| New tests in debug and in release | 75 passed each |
| Format 2 codec, journal, device and META2c.1 tests in release | Pass, with all 85 tests of META2c.1 |
| i686 in release: codecs, journal, META2c.1, new tests | 77, 78, 85 and 75 passed |
| Core without default features, three no-OS builds, API docs with `-D warnings` | Pass |
| Comparison of the 71 dumped blocks | Pass |
| All 17 fuzz targets, 4,096 runs with the CI flags | Pass |
| `format2_tree_walk`, 4,096 runs with each of the seeds 116 to 118 | Pass |
| Relative links in `doc/`, `git diff --check` | Pass |

The first i686 run failed in the stack test alone. That C library gives a thread
slightly more stack than asked, so the test's search began too low. The search now
begins higher, and the limit it checks is the same.
