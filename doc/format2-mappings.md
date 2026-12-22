# AFS-META2c.3 · File contents and mappings

**Third part of stage 3 of the [implementation plan](format1.md#implementation-plan),
provisional.** Regular files of one group now have contents. Their blocks,
extent trees and inodes change through the [allocator](format2-trees.md), the
[tree engine](format2-namespace.md#changing-a-tree) and [journal
5](format2-journal.md) of the parts before. Everything runs in the simulator.
No mount, CLI, probe or default uses it, and the layout is unchanged.

**Limits first.** A truncate that needs more than one transaction is refused
before any change, and so is the last unlink of a file with blocks. Both wait for
META2c.4. There is no format 2 FSCK, no mount, no background writeback and no
operation across groups. NOCOW, hybrid data images, snapshots, reflinks and
delayed allocation are not part of this. The known [Q6 and Q7
outcomes](format2-journal.md#known-limits) apply unchanged. META1, META2, the
rest of META2c, the default commit order and the freeze stay open. The results
are bounded simulator runs, not a proof. Nothing was timed.

## Code

The modules are `no_std`, forbid unsafe code and allocate nothing.

| Path | Contents |
| --- | --- |
| [files.rs](../core/src/format2/files.rs) | `Files`: `read`, `map`, `write`, `preallocate`, `zero`, `punch`, `truncate` |
| [query.rs](../core/src/format2/query.rs) | The mapping query, reads with digest checks, `OpenFile` with the mapping sequence, `FileData` with the new blocks of a plan |
| [alloc.rs](../core/src/format2/alloc.rs) | New: evidence for data in existing unwritten blocks, records of moved extents, a check for blocks that an open plan has taken from a live tree |
| [tree.rs](../core/src/format2/tree.rs) | New: limited cursors, a step back to an earlier item, claims for inline items |

## Operations

A call on a range does one **chunk** in the caller's plan: as much from the
start of the range as the budget, the plan's memory and the free space allow. It
returns the bytes done, and the caller repeats it for the rest.

| Range | Write | Preallocate | Zero | Punch |
| --- | --- | --- | --- | --- |
| Hole | New blocks | New blocks, unwritten | New blocks, unwritten | Stays |
| Unwritten | The same blocks | Stays | Stays | Freed |
| Written before | New blocks, the old ones are released | Stays | New unwritten blocks | Freed |
| Written by this plan | The same blocks | Stays | The same blocks, unwritten | Freed, usable at once |
| Written, only a part of the block | Copy on write with the rest kept | Stays | Copy on write with zeros | Copy on write with zeros |

- **Generations.** New written blocks get the transaction's sequence twice. A
  conversion keeps the allocation generation and sets the data generation.
  Unwritten blocks have data generation 0. Parts of a split item keep both.
- **Bytes past the size** never reach a reader. Each new version of a block has
  zeros there. A shorter size leaves the old bytes in the last block, because
  the size hides them. An operation that makes the file longer first rewrites
  that block with zeros past the old size, in the same transaction.
- **Size and times.** The size grows to the end of each chunk, unless the
  caller keeps it. A change sets the modification and change time and adds one
  to the change counter. A call that changes nothing leaves the inode and the
  plan as they were. That includes a truncate to the present size, unless it
  frees blocks beyond it.
- **Reads** give zeros for holes and unwritten blocks without a device read.
  With integrity each written block is checked against its digest before its
  bytes reach the caller.

**A step** changes one item, one hole, or the items of one leaf that go. It
first checks and reserves everything: the images, the blocks, the slots for
released and converted extents, the pages, the old bytes it keeps, and the exact
number of new tree blocks. A refusal up to there undoes the step. A failure
after the first change leaves the plan `Unfinished`, and only an abort follows.
If a refusal comes after some steps, the chunk ends there with the bytes done,
and the next call meets the refusal. One detail: a tail that was already cleared
stays cleared in the plan even if the first step after it is refused. Readers
cannot see the difference.

**Data set.** `FileData` holds the plan's new blocks, one page each. Later steps
of the plan change or remove them there, so that the commit gets exactly the
blocks that the last mappings name as new. The writer compares both again and
refuses any difference.

| Error | Linux |
| --- | --- |
| `Range`, `NotRegular` | `EINVAL` |
| `TooLarge` | `EFBIG` |
| `Damaged`, `Unread` | `EIO`, for this block. The group goes on |
| `Steps` | None. The caller needs META2c.4 |
| `Inode` | As for [names](format2-namespace.md#operations) |

## Forms of the mapping

| Form | Condition |
| --- | --- |
| Empty | No item |
| In the inode | At most two items in 112 bytes. With digests that is one item of up to 9 blocks or two of up to 4 blocks together. Unwritten items have no digests |
| Tree | Everything else, up to 8 levels |

Each change ends in the smallest form that fits. A tree returns to the inode
when its only leaf fits there, also right after it has lost its upper levels.
Then the leaf is freed in the same transaction. Splits, merges and new roots are
those of the common engine. A new item joins its neighbor on disk if both are
adjacent in the file and on the device, have the same state and both
generations, and stay within 64 blocks with digests or 2^21 without.

Items of other writers may end behind the first key of the next leaf. Before
such an item changes, it is cut at that key and its rest goes into the next
leaf.

## Ownership

The allocator still accepts file data only for blocks that the plan has
allocated, with one addition: `convert` takes a claim on an existing unwritten
extent. The claim comes from a checked item of the present view. The blocks must
be set in the bitmap, not released, and not allocated or claimed by any plan.
The plan keeps the claim, so blocks that it writes, zeroes and writes again need
no second one. An arbitrary existing block stays forbidden.

**A new contradiction.** If the bitmap wrongly calls a mapped block free, a plan
can allocate it before anything looks at the mapping. A claim on that block
from before the plan now counts as a contradiction with the bitmap and is judged
like the others. Until now it was reported as a mistake of the caller.

### Owners of moved extents

A failed check of the bitmap asks the committed state [who owns the
block](format2-trees.md#source-of-a-failed-check). That search starts from the
logical block. It fails when the plan has moved the extent to another one, which
PR #47 recorded. `relocate_extent` closes this. The plan keeps one record per
moved extent: physical start, length and the committed logical block. It is
keyed by physical blocks, so splits, joins, parts and changes of the form do not
matter. A block that moves twice keeps its first record. The table is the
caller's, and a full one refuses before the move.

A record only says where to look. The search reads the committed inode and one
path, or two if the place is in a gap, and compares the item it finds with the
block. So a wrong record cannot blame the group, and a mistake that only the plan
has stays with the plan. No search reads a whole file or tree.

No operation here moves an extent inside its file. Hand-built plans test the
records. **Limit:** a caller that moves an extent without a record gets the old
behavior: the plan is blamed and the group goes on.

## Mapping query

`map` follows [the contract](format1.md#mapping-query). An answer spans items
that are adjacent in the file and on the device and share a state, whatever
their generations and wherever a leaf ends.

- It visits at most 17 leaves of the mapping, the first one included. Then it
  returns what it has, and the next query starts at `offset + length`.
- `offset` can lie before the requested byte. The item that covers it may begin
  leaves earlier, behind separators that lie below the first keys. One step back
  finds it, with the predecessor search of META2c.1. The leaf before that step
  counts too.
- The answer is not cut to the requested length. The caller may do that.
- `Read` ends at the size with `Eof`. `Write`, `Zero` and `Report` show the
  mapping up to the largest file size, so blocks allocated beyond the size are
  visible.
- `Write` reserves nothing. The write itself chooses the blocks in its plan.

**Sequence.** `OpenFile` holds a 64-bit number in memory. Nothing stores it.

- Every change of the mapping, the size or a file block in a plan gives a new
  number. So does the end of that plan, by commit or abort, when the caller calls
  `settle`.
- An answer is valid while its number is the present one. The caller compares
  and uses it under the same lock of the inode that changes take. The `&mut` of
  each changing call asks for that lock.
- One `OpenFile` has to live as long as any cached answer about the inode. A new
  one starts at 0 and cannot judge old answers.

## Budgets

`h` is the height, at most 8. Before each step the chunk counts what is staged
and adds the step's worst case. If a limit could be passed, the chunk ends.

| Step | Images at most | New mapping leaves | Bitmap blocks |
| --- | ---: | ---: | ---: |
| Growth | `2h + 1` tree blocks, 1 inode leaf, bitmap blocks as at the right | 2 | `h + 1` for the tree, 2 for the old and the new run |
| Removal | `2h` tree blocks, 1 inode leaf, bitmap blocks as at the right | 2 | `2h - 2` for the tree, 2 for the run |

| Limit per chunk | Documented | Enforced as | Largest measured |
| --- | ---: | --- | ---: |
| Images | 98 | Present images plus `3h + 4` below 98 | 56 |
| Mapping leaves | 32 | Present leaves plus 2 | 31 |
| Bitmap blocks | 48 | Present blocks plus the worst case of the step | 44 |
| New data blocks, `DATA_CHECK` | 256 per transaction | Pages left for the plan | 256 |
| Images of a truncate | 195 | The survey below, and the plan's promise | 125 |

- An old run is cut at the end of its bitmap block, and a new run never crosses
  one. So a step changes at most two bitmap blocks for file data.
- With full use of the leaf and bitmap limits a chunk of one range has 32 leaves,
  48 bitmap blocks, at most two inner blocks for each of 7 levels at the edges
  of the range, a new root and the inode leaf: 96. That is below 98, and the check
  before each step enforces 98 whatever the shape is. **No bound had to be changed.**
- The first step always has room: `3h + 4 = 28` images and 16 bitmap blocks. With
  a cleared tail before it, two steps need less than 98 and 48.
- Truncate counts all leaves, bitmap blocks and slots before its first change. More
  than 32 leaves or 128 bitmap blocks give `Steps`. Tree blocks that it frees are
  not logged. A caller can punch the range in chunks first and truncate then.
- A chunk ends after 1,024 steps in any case.

**What survives an interruption.** Each chunk is atomic with its plan. After a
crash the file has the chunks of the committed transactions, in order: a prefix
of the range from its start, with the size and times of the last one. A block is
never half old. A caller that needs more has to put the chunks into one plan,
as far as 250 images and the data limit allow.

## Memory

| Memory | Bytes on a 64-bit target |
| --- | --- |
| `FileWork`, from the caller | 81,704: the 77,824 of names, and 3,880 for up to four items with their digests and the survey of a truncate |
| `FileData`, from the caller | One page and 16 bytes for each new block of the plan. Fewer give shorter chunks |
| `OpenFile` | 32 |
| Records of moved extents | 24 each |
| Stack of any operation, query and read in the crash cases, release build | 13 KiB in steps of 1 KiB, 11 KiB on i686, measured as [before](format2-namespace.md#memory) |

Nothing depends on the size of the file, its number of items or the volume.

## Tests

[format2_files.rs](../platform/simulator/tests/format2_files.rs) has 48 tests,
and [relocate.rs](../platform/simulator/tests/format2_trees/relocate.rs) 5. They run in
three modes: two flushes without digests, two flushes with digests, and the
data-check order with digests.

**Independent parts.** The [model](../platform/simulator/tests/format2_files/model.rs)
knows only blocks. For each it holds the bytes, whether they are written, both
generations and the place on the device, and derives them from the operation
alone. The [checker](../platform/simulator/tests/format2_names/world.rs) parses the raw
blocks with its own code and its own XXH64. It recomputes all file bytes,
digests, mapping items, block counts, owners and the bitmap. Free blocks hold a
known pattern, so any use of them shows.

| Requirement | Tests |
| --- | --- |
| A. Inline to tree by copy on write, and back | `a_inline_to_tree_by_copy_on_write` |
| B. Unwritten conversion over old bytes | `b_unwritten_conversion` |
| C. One write over all three states | `c_mixed_range` |
| D. Offsets beyond 4 GiB up to the largest size | `d_sparse_large_file` |
| E. Queries over more than 17 leaves | `e_query_*`, five tests |
| Forms, 64-block items, 2^21-block items | [forms](../platform/simulator/tests/format2_files/forms.rs) |
| Generated operations against the model | `single_operations_*`, `several_operations_in_one_plan` |
| Trees of any legal shape and height | `trees_of_any_legal_shape_*` |
| Budgets, near-full groups | [limits](../platform/simulator/tests/format2_files/limits.rs) |
| Each resource, competing and stale plans, exact data set | [refusals](../platform/simulator/tests/format2_files/refusals.rs) |
| Damage and failed reads, in metadata and in file blocks | [damage](../platform/simulator/tests/format2_files/damage.rs) |
| Moved extents | [relocate](../platform/simulator/tests/format2_trees/relocate.rs) |
| Power loss, device errors, lost flushes, decision table | [crash](../platform/simulator/tests/format2_files/crash.rs) |
| Costs, memory, stack | [costs](../platform/simulator/tests/format2_files/costs.rs) |

| Generated runs, release build | Amount |
| --- | --- |
| One operation per plan, two files | 3,000 operations in 6 runs, seeds `0x3c01` to `0x3c06`: 2,645 ended in a tree and 355 in the inode |
| Up to six operations on two files and on names in one plan, a third of the plans dropped | 900 plans with 2,071 committed operations, seeds `0x3c11` to `0x3c13` |
| Planted trees of 1 to 8 levels, ten operations each | 192 trees, 1,920 operations, seeds `0x3c31` to `0x3c33` |

Debug builds do a quarter of these. Every chunk or plan is followed by a full
check of the group, all file bytes, and a walk of the mapping with each intent.

### Crash results

Seven cases, each in all three modes: inline to tree and back, two unaligned
writes into unwritten blocks, a write over all three states, a punch with reuse
of the hole, a zeroed range and growth over a partial tail, two leaf splits, and
a truncate over several leaves. Each has one to three transactions, a
checkpoint, and a recovery of the last one.

| Failure | Coverage |
| --- | --- |
| Whole blocks lost or kept | **Exhaustive** at 242 of 246 barriers. The other four use prefixes, single blocks, single gaps and random choices. 2,667 sets in all |
| Torn blocks | 16,956 states: each block at each of 7 sector boundaries, both ways, with and without the others |
| Random masks | **Sampled:** 3,392, seeds `0x3c21` to `0x3c23` |
| Device errors, first operation of each case | Each read, write and flush once, before and after its effect: 384 while planning, 6 of them after a finished part, 326 in the commit, 420 in the checkpoint |
| Failed flushes that lose part of the cache | **Sampled:** 372 random subsets, seed `0x3c24` |
| Read errors inside an operation in a plan | Each read. 142 plans stayed usable and 29 were spoiled |

Recovery always gave the whole state before or after a transaction, and the
later one once acknowledged. A second recovery changed nothing.

`a_lost_file_block_follows_the_decision_table` damages a new file block after its
commit and at each flush of the following checkpoint:

| Order | Successor | Discarded | Installed with the block damaged |
| --- | --- | ---: | ---: |
| `DATA_CHECK` | No | 2 | 6 |
| `DATA_CHECK` | Yes | 0 | 8 |
| Two flushes | No | 0 | 8 |
| Two flushes | Yes | 0 | 8 |

Nothing is discarded once a floor is durable. A damaged block fails its own
reads, and a new write of the block makes the file whole.

This is a selection. The full crash matrix with real operations is META2c.6.

### Attribution

`damage_is_found_behind_the_changes_of_a_plan` clears the bitmap bits of mapped
blocks. Then a plan promotes, contracts, splits or joins the mapping and meets
the block. The group stops in all 6 cases, and with a sound bitmap the same plan
succeeds. Each of 63 reads failed once, and the next try gave the answer. The
tests of moved extents do the same for two moves, a swap, parts and a change of
the form.

This test found the contradiction [above](#ownership). The tests also found that a
write into an item which passes the end of its leaf's keys was taken for a write
into a hole, and that a chunk promised blocks anew for each run and ran out of
slots. Both were fixed before this record.

### Sensitivity

Each of these 22 faults was put into a scratch copy, one at a time, and removed
again. Every one fails at least one test:

| Fault | Failing tests, one named |
| --- | --- |
| Conversion takes a new allocation generation, or keeps the old data generation | 16 and 19, `b_unwritten_conversion` |
| Overwrite in place | 24, `a_inline_to_tree_by_copy_on_write` |
| Old blocks are not released | 20, `a_inline_to_tree_by_copy_on_write` |
| The tail is not cleared before growth, or bytes past the size are kept | 10 and 9, `d_sparse_large_file` |
| The rest of a block comes from unwritten storage | 10, `b_unwritten_conversion` |
| A conversion needs no evidence | 19, `b_unwritten_conversion` |
| A block taken from a live tree is not judged | 1, `damage_is_found_behind_the_changes_of_a_plan` |
| Records of moved extents are ignored | 4, `a_moved_extent_keeps_its_committed_owner` |
| Queries merge across a physical gap, or across states | 18 and 16, `e_query_stops_at_each_border` for the second |
| Queries do not merge | 15, `e_query_merges_across_items_and_leaves` |
| Queries have no leaf limit | 2, `e_query_limit_with_planted_leaves` |
| Queries do not look at the leaf before | 23, `e_query_through_nested_gaps` |
| Items join on disk with different generations | 11, `neighbors_join_within_one_transaction` |
| Digests are not checked | 1, `a_damaged_file_block_fails_alone` |
| The sequence stays after a change | 1, `several_operations_in_one_plan` |
| New tree blocks are not charged | 5, `a_nearly_full_group_overwrites_and_deletes` |
| Zeroed blocks stay in the data set | 2, `repeated_changes_in_one_plan` |
| Bitmap blocks are not counted | 2, `chunks_stay_within_their_budget` |
| An item from an earlier leaf is not found by a write | 4, `trees_of_any_legal_shape_plain` |

The cost and crash tests were left out of these runs.

## Costs

Counts from the tests, not times. The file has more than 1,000 items in 21 leaves
without digests and 25 with them. All blocks are read from the device, right after
a checkpoint. The counts are the same in the three modes, except where two numbers
stand.

| Operation | Blocks visited | Device reads | of the file | Images | New data blocks written | Device writes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 KiB into a hole | 4 | 8 | 0 | 3 | 1 | 5 |
| 4 KiB overwrite | 4 | 8 | 0 | 3 | 1 | 5 |
| 100 bytes overwrite | 4 | 9 | 1 | 3 | 1 | 5 |
| 4 KiB conversion | 4 | 7 | 0 | 2 | 1 | 4 |
| 256 KiB overwrite | 4 | 8 | 0 | 3 | 64 | 68 |
| 256 KiB append | 4 | 8 | 0 | 3, 4 with a leaf split | 64 | 68, 69 |
| 1 MiB preallocation | 4, 5 | 8, 9 | 0 | 3, 5 with a leaf split | 0 | 4, 6 |
| 4 KiB zero | 4 | 8 | 0 | 3 | 0 | 4 |
| 4 KiB punch | 4 | 7 | 0 | 3 | 0 | 4 |
| Truncate by 256 blocks | 8 | 10 | 0 | 3 | 0 | 4 |
| Query | 3 | 4 | 0 | | | |
| Read 4 KiB | 3 | 5 | 1 | | | |
| Read 256 KiB | 3 | 68 | 64 | | | |

A commit with data has two flushes in the two-flush order and one in the
data-check order. One without data has one flush in both. Device writes include the
descriptor.

A query over 3,000 items that are contiguous but differ in their generations
needs 4 answers over 63 leaves without digests and 5 over 69 leaves with them.

### Near-full groups

One file gets a block in every second place until a write is refused. Then 200
random blocks are overwritten, and everything is deleted.

| Mode | Free at first | Blocks written | Free then, all reserved | Overwrites done | Free after the deletion |
| --- | ---: | ---: | ---: | ---: | ---: |
| Without digests | 698 | 340 | 350 | 200 | 698 |
| With digests, both orders | 698 | 339 | 350 | 200 | 698 |
| Without digests | 1,298 | 769 | 512 | 200 | 1,298 |
| With digests, both orders | 1,298 | 766 | 512 | 200 | 1,298 |

- Fresh writes stop at the reserve. Tree growth for a fresh write may use part of
  the reserve, but did not need it here.
- Each overwrite took one new block and gave the old one back. The old block is free
  for others only after a checkpoint covers the release, so a row of overwrites
  needs checkpoints. The group asks for them.
- The shares are unchanged and stay provisional. META2c.4 has to add reclamation
  before they are tuned.

## Fuzzing

[format2_files](../fuzz/fuzz_targets/format2_files.rs) is a new target. It starts
from 15 groups: three modes, each with an empty file and four planted trees with one
to eight levels. On a sound group the input chooses operations and offsets up to
the largest size, and the model and the checker of the tests judge each chunk.
On a damaged group it edits records, bitmap and mapping blocks and usually seals
them again. Then queries end within their bound, each answer covers its offset
and continues, and a refused operation writes nothing.

## Points for review

1. A truncate of more than one step is refused with its counts. It does not free a
   part, because a shorter size with blocks behind it would need an orphan record.
2. Only `Read` queries end at the size.
3. An answer is not cut to the requested length, and a write intent reserves
   nothing.
4. A refusal after some progress ends the chunk and is not reported until the next
   call.
5. A truncate to the present size that frees nothing changes no time.
6. A file block that fails its digest or its read does not stop the group.
7. A mapped block that an open plan has allocated counts as damage of the
   bitmap if the claim is older than the plan.

## Open

- Stack: see [KCORE1](TODO.md). A kernel build needs less than this.
- Each run in a hole takes a slot in the allocator's table until the plan ends. A
  small table shortens plans with many holes.
- META2c.4: truncates with several steps, orphans, files with blocks and no name.
- META2c.5: FSCK, which recounts blocks and owners of whole trees.
- META2c.6: the full crash matrix with real operations.
- Clearing of set-user-ID bits on a write belongs to the mount.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --check`, workspace and fuzz | Pass |
| Clippy with `-D warnings`, workspace and fuzz, CI toolchain 1.100.0 | Pass |
| `cargo test --workspace --locked`, debug | 626 passed, 0 failed, 35 ignored. The ignored tests need `/dev/fuse`, host tools or a large disposable image |
| Release: codecs, journal, trees, names, files | 77, 78, 90, 75 and 48 passed |
| i686 in release, the same | 77, 78, 90, 75 and 48 passed |
| Core without default features, three no-OS builds, API docs with `-D warnings` | Pass |
| Comparison of the 71 dumped blocks | Pass |
| All 18 fuzz targets, 4,096 runs with the CI flags | Pass |

Not run here: the mounted, fstests and performance suites, because nothing in
their paths changed. CI runs its mounted and performance jobs. The new tests
lengthen two jobs, so the time limits of `core` and `fuzz` rise from 15 to 20
minutes.
