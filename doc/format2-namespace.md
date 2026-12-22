# AFS-META2c.2 · Dynamic inode and directory trees

**Second part of stage 3 of the [implementation plan](format1.md#implementation-plan),
provisional.** Files and directories of one group now live in inode and
directory trees that grow and shrink through real operations. The changes use
the [view, claims and allocator](format2-trees.md) of META2c.1 and commit
through [journal 5](format2-journal.md). Everything runs in the simulator. No
mount, CLI, probe or default uses it, and the layout is unchanged.

**Limits first.** Files stay empty: no operation writes, truncates or frees
file data. The last name of an open file, or of a file with blocks, is refused
with a typed error until META2c.4. There is no format 2 FSCK, no mount and no
operation across groups. The known [Q6 and Q7
outcomes](format2-journal.md#known-limits) apply unchanged. META1, META2, the
rest of META2c and the freeze stay open. The results are bounded simulator
runs, not a proof, and nothing was timed.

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
against bytes. The mapping and orphan trees can use the same engine later.
Here only inodes and directories do.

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
free.

**Removal.** From the leaf up:

- An empty block leaves the tree, and its parent loses an entry.
- A block below a third of its capacity takes in one neighbor under the same
  parent, the left one if there is one. If both fit, they become one block at
  the left address. Else they share their items evenly and one separator moves.
- A root with one child gives way to it, repeatedly if the child has one child
  too. The last entry of a directory frees the whole tree.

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
| Link | The entry, the file's and the parent's record |
| Unlink, rmdir | The entry, the parent's record, the file's record or its removal with the anchor |
| Rename, with or without replacing | New entry, old entry, both parents, the moved inode, the replaced one |

- `next_inode` only rises, so a committed number never returns. Number
  2^56 - 1 is issued once and then `InodeNumbers` follows. An aborted plan
  issues nothing.
- A new inode's generation is the sequence of its transaction.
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
| `NotFound`, `Exists`, `NotDirectory`, `NotEmpty` | `ENOENT`, `EEXIST`, `ENOTDIR`, `ENOTEMPTY` |
| `IsDirectory` | `EISDIR`, `EPERM` for a hard link |
| `Root`, `CrossGroup`, `Links` | `EBUSY`, `EXDEV`, `EMLINK` |
| `BucketFull`, `Height`, `InodeNumbers`, `Plan(NoSpace)` | `ENOSPC` |
| `Open`, `Data` | None. The caller needs META2c.4 |
| `View` | `EIO` |

A rename between two names of one inode changes nothing and reports
`Unchanged`. Without permission to replace it is `Exists`.

**Damage between trees.** A walk cannot see that an entry names a missing
inode, that types differ, that a subdirectory names another parent, that
parents do not reach the root, or that a counter is wrong. The operations
check these where they pass. The rule of
[META2c.1](format2-trees.md#source-of-a-failed-check) holds: the same question
is put to the committed state. If that fails too, the group stops. If only the
plan is wrong, the group goes on. A failed read decides nothing. The counts of
links and inodes are not recomputed online. That is FSCK's work.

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
| Link | 23 + 2 = 25 | 28 | 3 |
| Unlink, rmdir | 2 × 15 + 2 = 32 | 53 | 30 |
| Rename without a target | 23 + 15 + 3 = 41 | 81 | 5 |
| Replacing rename | 1 + 2 × 15 + 4 = 35 | 81 | 6 |
| Final inode removal, inside an unlink | 15 + 1 = 16 | 49 | Not counted alone |

All documented limits hold and stay as they are. An operation promises the
documented number and gives back what it does not use. The code refuses to go
past the promise.

**One documented bound is too low.** [Budgets](format1.md#budgets) says that a
deletion frees at most `h` blocks. Counterexample: a tree of height 8 whose root
has two children, each a chain of seven blocks with one entry. Removing the item
of one chain frees its 7 blocks and the root. The other chain then has one
child at every level, so 6 more nodes go and its leaf becomes the root: 14
blocks. The revised bound is `max(1, 2h - 2)`. It fits the image limits, because
these blocks are freed and not written. The caller's list of released extents
needs 28 slots for an unlink. The code checks this before the first change. The
text of `format1.md` keeps its number until review.

## Memory

| Memory | Bytes on a 64-bit target |
| --- | --- |
| `Workspace`, from the caller | 77,824: two paths of eight pages, one neighbor, two outputs |
| Stack of any operation in the crash cases, release build | 13 KiB, measured by overflowing child processes in steps of 1 KiB. 62 KiB in a debug build and 12 KiB on i686 in release |
| Allocator and plan | As in [META2c.1](format2-trees.md#costs) |

Nothing depends on the number of files, the length of a directory or the size
of the volume. There is no table of inodes or names.

## Tests

[format2_names.rs](../platform/simulator/tests/format2_names.rs) has 45 tests.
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
later one once acknowledged. The complete crash matrix with real operations is
META2c.6.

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
- The shares are unchanged. META2c.3 and META2c.4 have to add the needs of file
  data and reclamation.

## Fuzzing

[format2_tree_walk](../fuzz/fuzz_targets/format2_tree_walk.rs) has a fifth seed:
a group with four nested directories and eight names in one bucket of a tree
with three levels. The input edits records, counters, separators and entries and usually
seals the blocks again. Then it looks up names, lists directories whole and line by
line, and asks for ancestors. The target checks that each question ends within
its bound, that a found inode is live and has the type of its entry, that both
listings agree, and that an ancestor of a directory is also one of its parent.

## Points for review

1. The [bound on freed blocks](#budgets) in `format1.md`.
2. Create, mkdir and link use the purpose `Ordinary`, also for tree blocks. So
   new names cannot use up the space that overwrites need. A rename uses
   `TreeGrowth`, because it adds no name. Removal needs no space.
3. The merge threshold of a third and the full leaves at the right edge of the
   inode tree. Both are policy, not format.
4. An operation stops the group when it meets committed damage between trees,
   such as a wrong parent. META2c.1 did this only within a tree.
5. An unused inode number is skipped if its creation is removed in the same
   plan. The committed counter moves past it.

## Open

- META2c.3: file mappings, and the owner of an extent moved to another logical
  address.
- META2c.4: orphans, open files without a name, files with blocks.
- META2c.5: FSCK, which recounts links, sizes, parents and buckets.
- META2c.6: the full crash matrix with real operations.
- Operations across groups, permissions and hard links between groups.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --check`, workspace and fuzz | Pass |
| Clippy with `-D warnings`, workspace and fuzz, CI toolchain 1.100.0 | Pass |
| `cargo test --workspace --locked` | 543 passed, 0 failed, 35 ignored. The ignored tests need `/dev/fuse`, host tools or a large disposable image |
| New tests in release | 45 passed |
| Format 2 codec, journal, device and META2c.1 tests in release | Pass, with all 85 tests of META2c.1 |
| i686 in release: codecs, journal, META2c.1, new tests | 77, 78, 85 and 45 passed |
| Core without default features, three no-OS builds, API docs with `-D warnings` | Pass |
| Comparison of the 71 dumped blocks | Pass |
| All 17 fuzz targets, 4,096 runs with the CI flags | Pass |
| `format2_tree_walk`, 4,096 runs with each of the seeds 107 to 109 | Pass |
| Relative links in `doc/`, `git diff --check` | Pass |

The first i686 run failed in the stack test alone. That C library gives a thread
slightly more stack than asked, so the test's search began too low. The search now
begins higher, and the limit it checks is the same.
