# AFS-META2c.1 · Tree traversal and group allocation

**First part of stage 3 of the [implementation plan](format1.md#implementation-plan),
provisional.** This page records the shared traversal of format 2's four
trees, the transaction-local block allocator and their connection to the
[journal 5 writer](format2-journal.md). Everything runs in the simulator.
No mount, CLI, probe or default uses it, and the layout is unchanged.

**Limits first.** This stage has no inode or directory operation. The
transactions here move a root block and change one file with one mapping
leaf. The [Q6 and Q7 outcomes](format2-journal.md#journal-damage) apply
unchanged. The figures below come from the ring of `J - 2` blocks and two tail
blocks, before the [change of 2026-12-25](q6-q7-outcome.md). Commits cost the same
since then, and a checkpoint writes two blocks more. META1, META2, the rest of META2c and the freeze stay open. The
results are bounded simulator runs, not a proof, and nothing was timed.

## Scope

| Part | Contents | State |
| --- | --- | --- |
| META2c.1 | Traversal, allocation, journal integration | This page |
| META2c.2 | Inode and directory changes, split and merge, names, parents | [Done in the simulator](format2-namespace.md) |
| META2c.3 | File mappings, copy on write, unwritten blocks, tails, merging queries | [Done in the simulator](format2-mappings.md) |
| META2c.4 | Orphans, multi-step truncate, reclamation | [Done in the simulator](format2-orphans.md) |
| META2c.5 | Format 2 FSCK, ownership, summary repair, whole-volume golden images | [Done offline](format2-fsck.md) |
| META2c.6 | The META2b crash matrix and costs with real trees | [Done in the simulator](format2-crash.md) |
| META2c.7 | Opt-in Linux mount without the fixed tables | Open |

## Code

All three modules are `no_std`, forbid unsafe code and allocate nothing.

| Path | Contents |
| --- | --- |
| [view.rs](../core/src/format2/view.rs) | One group's current blocks, by origin |
| [tree.rs](../core/src/format2/tree.rs) | Roots, `lookup`, `Cursor`, the claims that a release needs |
| [alloc.rs](../core/src/format2/alloc.rs) | `Allocator`, `Plan`, purposes and budgets |
| [journal/writer.rs](../core/src/format2/journal/writer.rs) | New: a stop after a metadata error, and queries for the reuse rules |

## The view

A `View` takes each block from the first of these that has it:

1. the plan's own staged version, only in that plan's view;
2. the newest committed pin (`GroupWriter::pinned`);
3. the device home.

- This holds for the anchor, internal nodes, leaves and bitmap blocks. Only
  the chosen bytes are judged. A bad pin is an error even when its old home
  is valid.
- Committed generations are bounded by the newest acknowledged sequence, not
  by the checkpoint `c`. A plan's view also admits its own sequence.
- A view starts from a writer, from the admission of a finished recovery, or
  from `Offline`, which states that an image has no live transactions. There
  is no way to read homes and call them recovered.
- A device that needs a reopen ends every read, also those that a pin would
  answer. A metadata error on the committed state stops later commits and
  checkpoints of that group and leaves reads and other groups alone.
  `GroupWriter::is_stopped` reports both.
- A failed check in a plan's view stops the group only if the committed
  state fails without the plan, see [below](#source-of-a-failed-check).
- A cursor and a claim carry the state they were made in. A claim from the
  committed state holds for every plan on that state until the next commit,
  whatever the plans edit. A claim from a plan's view holds only for that
  plan, and only until its next edit. Elsewhere it is refused as `Stale`, and
  the plan that receives it stays unchanged. The part of an extent claim
  follows the same rule.

### Source of a failed check

A plan's view compares staged blocks with committed ones. The kind of the
error does not tell which side is wrong: a staged parent with a wrong level
makes a sound inode leaf fail its checksum, and a damaged inode record fails
C4 below an unrelated staged anchor. So the committed state is asked:

1. A staged block took part if it is on the path to either side of the
   comparison, or if the tree's root is no longer the one that the committed
   anchor or inode names. If none did, the error is damage.
2. Otherwise the same place is read in the committed tree, from its
   committed root and without the plan. For a block these are the paths to
   both ends of its interval and to its first two keys. For an overlap they
   are the committed extents at or before both keys, and the one before
   those. For a claim on a free block see below.
3. If the committed tree fails there, or has the same overlap or name, the
   group stops. If it is sound, only the plan is wrong. The caller gets the
   same error in both cases and has to abort the plan.

All codec checks and checksum coverages stay as they are. Without a plan
nothing is read again. With one the search happens only after a failed check
and reads at most this many blocks at the greatest height, of which 18 find
the committed root:

| Failed check | Blocks |
| --- | ---: |
| A tree block | 50 |
| An overlap of two extents, three predecessor searches | 66 |
| A claimed tree block is free | 26, or 27 if the plan has staged it |
| A claimed extent has a free block, one predecessor search | 34 |

It uses the caller's page and scans no tree. A failed read during the search
decides nothing: the error is the read error, and the same cursor or a repeated
lookup asks again.

META2c.2 releases blocks that the plan has staged. Such a block can start with
another key in the committed tree, so its committed version is read first. That
is the 27th block. The check of a
[new root](format2-namespace.md#changing-a-tree) uses the first line for each
block on the way and the third for the bitmap. A rename that has just made a
new root looks in the tree that the committed record names, also at most 50.

**Claims on free blocks.** A release refuses a tree block or an extent that
the bitmap calls free. The plan may have restructured the tree since the last
commit, so the claim keeps what does not depend on that:

- A block claim keeps the first key of the checked block, not the separator
  above it. A staged block cannot be released, so a claimed block has the same
  bytes in the committed tree and that key leads to it there.
- An extent claim keeps its first logical block, also for a part. The
  committed extent that covers the logical block of the free one decides,
  wherever it starts. Splitting, joining, shortening and lengthening an
  extent keep that relation. The first free block of the claim is judged.

**The extent before a key.** `lookup_floor` finds the last item at or before a
key. Its invariant: every key of a subtree is at least the subtree's separator
and below the next one, and no block below a root is empty. A parent may name
a block by a lower key than the block's own first separator, at several levels
in a row, so a path can end in a gap at any level. The answer is then the last
item of the subtree left of the deepest turn that had one. The search
remembers only that turn, reads its subtree in the same page and ends there.
It visits at most 8 and then 7 blocks, 15 in all, within the 16 per search
that the table above allows. When the leaf for the key has an item, it costs
the same as an exact lookup. A failed read ends it without a result, and a
repeated search starts again.

This judges the places above, not the whole tree. For an extent that a plan
moves to another logical block, META2c.3 adds a
[record of the committed place](format2-mappings.md#owners-of-moved-extents).
A damaged block that a plan
has linked at an unrelated place, and whose own first keys are damaged too,
is not blamed on the group until a walk of the committed state reaches it.

## Traversal

The caller supplies one page for a lookup and one page per level for a
cursor. A traversal reserves nothing else.

- `lookup` finds an exact key. `Cursor::seek` starts at a lower bound and
  `next` or `take` continues, so a seek into a gap moves on to the next
  subtree. No step restarts at the root, recurses or assumes neighboring
  leaves.
- Each block is checked against its type, level, address, owner and owner
  generation, the generation bound, its place as root or not, and the
  half-open key interval inherited from all ancestors. A child outside the
  dynamic area is refused before it is read. A separator is a lower bound
  and need not occur as a key.
- A path has at most eight blocks. In a scan every accepted block has a key
  of its own interval and the intervals are disjoint, so no block passes
  twice. A caller can set a smaller visit limit, and `Limit` differs from
  damage.
- The mapping cursor also refuses extents that overlap across leaves.
- **Not checked:** other subtrees of a lookup, bitmap ownership, counters
  and references between trees. [FSCK](format2-fsck.md) checks these.

## Allocation

An `Allocator` is a group's ledger, at most one per writer. A `Plan` is one
transaction being built.

1. `begin` promises the worst case first: images, memory and blocks by
   purpose. `join` adds another operation to the same plan.
2. `allocate`, `release_block`, `release_extent`, `put`, `put_new` and
   `set_anchor` stage changes in memory.
3. `commit` checks that every new metadata block has an image and that data
   goes only to blocks the plan allocated for data. It then commits through
   the writer. `abort` drops the plan and publishes nothing.

**What decides.** A block is free if its bit is clear in the current bitmap.
Blocks chosen by open plans, and blocks that the live ring still needs, are
excluded. Summary entries only order the search. The anchor's free count is
not used.

**Promises count bits.** `begin` and `join` succeed only if the ledger has
counted enough clear bits in the acknowledged bitmap to cover the request,
all open promises and the floor of each purpose. The count starts at the
first bitmap block and stops as soon as it suffices. It is kept: later
promises go on from there, a commit adjusts it, and a checkpoint leaves it
alone. `free_blocks` takes the same count [to the end](format2-fix3.md#f9-exact-free-space) for `statfs`. A call that reaches the work limit returns `Budget`, and the next call
continues. A group whose first bitmap blocks are full pays for reading them
once.

**Runs.** One allocation is one run inside one bitmap block. It may be
shorter than asked, down to `least`. The caller continues with the end of
the run as the next goal. The search goes from the goal to the end of its
bitmap block, then the part before it, then the following bitmap blocks.

**Long searches.** One call does at most 1,024 units of work, plus one
summary read for the last block. A unit is a bitmap block examined or a
summary block read. When the units run out, the plan keeps the position, the
pass and what it has found. Repeating the request, with the same goal or with
`resume` as the goal, continues and ends with the answer of an unrestricted
search. With `M` bitmap blocks and `S` summary blocks it examines at most
`2M + 1` blocks. While nobody else uses the ledger it reads each summary
block at most three times and checks each pinned bitmap block once more. The
number of calls is that work divided by the limit, rounded up.

The position is dropped when the request changes, when the plan changes, when
any plan takes or gives back a run, and at a commit or checkpoint. Other plans
that begin, search or abort without holding a run do not disturb it. A failed read keeps it.

**Refusals.**

| Result | Meaning |
| --- | --- |
| `NoSpace` | The promise does not fit. The whole bitmap was counted |
| `Fragmented` | The whole bitmap was searched, and every free run is too short |
| `Exhausted` | The whole bitmap was searched, and nothing is free. A promise has counted its blocks, so this means that the bitmap changed behind the writer |
| `Budget` | The work limit of one call was reached. Says nothing about space. Repeat the call |
| `CheckpointRequired` | Ring space, pins, or free blocks that the ring still holds. The plan stays usable |
| `View` | A read or a check failed |
| `Stale` | Another transaction committed first |

**Reserve.** `default_reserve` is unchanged. How much of it each purpose
leaves free is a policy in memory, not part of the format:

| Purpose | Leaves free | Usable of 63 blocks with reserve 32 |
| --- | --- | ---: |
| `Ordinary` | The reserve | 31 |
| `Overwrite` | 1/2 | 47 |
| `TreeGrowth` | 1/4 | 55 |
| `Deletion` | Nothing | 63 |

The shares are a first choice without workload evidence. The tests show only
that a group whose ordinary space is gone can still overwrite, grow a tree
and delete. META2c.2 [measured](format2-namespace.md#reserve) names and trees,
and META2c.3 [file data](format2-mappings.md#near-full-groups). META2c.4 adds
[orphans and reclamation](format2-orphans.md#near-full-groups). The shares stay as they are.

**Images.** A plan holds at most 250 distinct homes. A second version of a
home takes no second place. `Operation` carries the
[per-operation limits](format1.md#transactions).

**Releases.** A release needs a claim from a checked walk of the same state.
Released bits stay set until commit, so a plan cannot reuse them. Two
overlapping releases, an extent outside the group, a block the plan has just
allocated or staged, and a claim from an earlier state are refused. A clear
bit under a claimed block is damage and stops the group. A claim proves only
that this tree names the block. Shared blocks between trees are found by the
later mapping checks and FSCK.

**Reuse.** The allocator asks the writer for its rules and adds none. A live
image keeps direct file data away from its home. The written and freed
blocks of a data-check commit with data are held against all uses until a
checkpoint tail is durable. A metadata-only commit adds no such hold under
either order. In both orders new file data also stays away from what the newest
transaction freed, until the next commit or a checkpoint
([rule](format1.md#reuse-of-freed-blocks)). Held blocks count as free. When a
search finds only them it asks for a checkpoint.

**Anchor.** Its free count is advisory, so an allocation alone does not log
the anchor. When something else changes the anchor, the plan writes its own
count into it. That count comes from the summaries until the ledger has
counted the whole bitmap.

### Summary damage

An entry that differs from its bitmap block is compared with both homes, so
the expected lag before a checkpoint is not reported. A real difference is
returned by `take_report` and counted. Reads repair nothing.

**When repair happens.** The owner decided on 2026-12-22 that online checking
is read-only:

- `audit` and every ordinary read report a real difference with zero writes
  and zero flushes.
- A checkpoint, like recovery, refreshes the entries of the bitmap blocks
  that it installs. An entry of any other bitmap block stays as it is, even
  when its summary block is rewritten for a neighbor. If the summary block
  fails its own checks, the rewrite rebuilds all of its entries, as before.
- Explicit repair of untouched entries belongs to the offline
  [format 2 FSCK](format2-fsck.md#summary-repair), with a preview by default and an
  explicit apply.

`untouched_entries_stay_wrong` in
[allocate.rs](../platform/simulator/tests/format2_trees/allocate.rs) shows
the first two rules. Until repair, an entry that says too much costs a wasted
read. One that says too little can cost a full search. Neither changes an
answer.

## Tests

[format2_trees.rs](../platform/simulator/tests/format2_trees.rs) has 85
tests in nine modules.

| Requirement | Tests |
| --- | --- |
| Reference A: lookups and seeks 0 to 100, scan, five damaged variants | [walk](../platform/simulator/tests/format2_trees/walk.rs): `reference_a_*`; [pins](../platform/simulator/tests/format2_trees/pins.rs): `reference_a_through_committed_pins` |
| Four trees against sorted models | walk: `*_against_sorted_models` |
| Full fan-out, height 8, one-child nodes, addresses beyond 2^32 | walk: `full_fanout_and_full_height` |
| Damaged trees, overlap across leaves, failed reads, limits | walk: `malformed_trees`, `extents_overlap_across_leaves`, `failed_reads_and_limits_keep_the_position` |
| Pins before homes, for every kind of block | pins: `every_kind_of_block_prefers_its_pin`, `a_bad_pin_does_not_expose_its_home` |
| Failure in group two | pins: `a_failure_in_group_two_leaves_group_one` |
| Reference B: root change visible after commit, before the checkpoint and after recovery from the device | [moves](../platform/simulator/tests/format2_trees/moves.rs): `reference_b_views_and_costs` |
| Interrupted commit, checkpoint and recovery | moves: `commit_subsets_are_all_or_nothing`, `crash_states_of_moves_checkpoint_and_recovery` |
| Uncertain I/O, each operation failing, cached reads after a shared failure | moves: `uncertain_commits_stop_every_view`, `every_operation_can_fail`, `shared_failure_ends_cached_reads` |
| Allocation against a separate bitmap and reuse model | [random](../platform/simulator/tests/format2_trees/random.rs) |
| Promises against the reserve with a wrong summary, competing plans, failed joins | allocate: `a_wrong_summary_cannot_open_the_reserve`, `promises_read_little_of_a_large_group` |
| Searches with small work limits against unrestricted ones, and what drops their progress | [search](../platform/simulator/tests/format2_trees/search.rs) |
| Claims of two plans, after an edit and after a commit | [claims](../platform/simulator/tests/format2_trees/claims.rs): `claims_belong_to_their_view` |
| N3, wrong levels, wrong links and overlaps, each with its source | [source](../platform/simulator/tests/format2_trees/source.rs) |
| Owner of a free block after moved separators, splits and longer extents | source: `moved_separators_do_not_hide_committed_blocks`, `split_extents_keep_their_committed_owner`, `joined_extents_are_judged_block_by_block`, `a_long_committed_overlap_is_found_past_a_removed_extent`, `split_extents_do_not_hide_a_committed_overlap`, `a_free_leaf_of_a_plan_stays_with_the_plan`, `a_failed_read_leaves_the_owner_open` |
| The last item at or before a key: gaps at every level to height 8, a sorted list as reference, failed reads | [floor](../platform/simulator/tests/format2_trees/floor.rs): `a_gap_at_two_levels_leads_to_the_subtree_before`, `gaps_at_every_level_up_to_the_full_height`, `predecessors_against_a_sorted_list`, `a_failed_read_can_be_repeated` |
| Splits and overlaps across nested gaps, at home and in pins | floor: `a_split_across_nested_gaps_keeps_its_owner`, `an_overlap_across_nested_gaps_keeps_its_source`, `a_failed_second_path_leaves_the_owner_open` |
| Staged and committed damage told apart | claims: `free_extents_are_judged_by_who_names_them`, `staged_damage_stays_with_the_plan`, `committed_overlaps_stop_the_group`, `a_staged_parent_does_not_hide_broken_homes` |
| Boundaries at 32,224 and 1,007, wrong hints, reserve, limits, releases, holds, memory | [allocate](../platform/simulator/tests/format2_trees/allocate.rs) |

**Fixtures and real operations.** The trees of `walk` are built by
[grove.rs](../platform/simulator/tests/format2_trees/grove.rs) through the
codecs. Their checksums are compared with the published reference values,
and damaged variants are edited as raw bytes. The file in `random` and `allocate` starts from
planted metadata, because no create operation exists. Selection, bitmap
changes, commits, checkpoints and recoveries are the real engine.

**Reference values.** The seven checksums of reference A and both descriptor
checksums of reference B match. The optional script `meta2c1_vectors.py` was
not available here, so its byte dump was not compared.

**Crash coverage.** The 16 subsets of the four commit blocks are exhaustive
for both allocations: eight keep the old end, seven are discarded and one is
complete. The other states mix exhaustive and sampled cases:

| Run | Seed | States | Barriers exhaustive for whole blocks | Whole | Torn | Of these sampled |
| --- | --- | ---: | --- | ---: | ---: | ---: |
| Two moves and a checkpoint | `0x2c1b` | 615 | 7 of 7 | 71 | 544 | 96 |
| Recovery | `0x2c1c` | 321 | 4 of 4 | 77 | 244 | 48 |

Other seeds: `0x2c11` to `0x2c14` for the walks, `0x2c1d` for random moves,
`0x2c21` to `0x2c23` for the allocation model, and `0x2c31` to `0x2c34` for
the predecessor searches. No divergence remained to reduce.

**Sensitivity.** Each fault was put into a scratch copy and removed again:

| Fault | Failing tests |
| --- | --- |
| Drop the inherited upper bound | 2: `reference_a_inherited_interval`, `a_bad_pin_does_not_expose_its_home` |
| Prefer the home over a pin | 23, among them both reference tests with commits and the three model tests |
| Promise space from the summary | 6, five of them in allocate, among them `a_wrong_summary_cannot_open_the_reserve` |
| Do not move the count along with a commit | 4, among them two model tests |
| Accept a claim from any plan's view | `claims_belong_to_their_view` |
| Forget the position of a search | 8, seven of them in search |
| Keep the position when the state changes | `saved_progress_follows_the_state` |
| Blame every failed check on the group | 12 in source, floor and claims |
| Blame none that a staged edit is near | 16 in source, floor and claims |
| Decide by the kind of error, as before the second review | 3 in source |
| Look only at the first leaf of an overlap | `an_overlap_from_the_right_leaf_alone_stays_with_the_plan` |
| Look only at its second leaf | 2, among them `staged_damage_stays_with_the_plan` |
| Look only at the ends of a block's interval | `a_wider_interval_does_not_hide_damage` |
| Ignore that the plan names another root | 2 in source |
| Never blame the group for a claim from a plan's view | 7 in source, floor and claims |
| Keep the separator in a block claim | 2, among them `moved_separators_do_not_hide_committed_blocks` |
| Look up an extent by its exact key | 6, among them `split_extents_keep_their_committed_owner` |
| Ignore the offset of a claimed part, or of its free block | `joined_extents_are_judged_block_by_block` |
| Search again for the key before the lowest separator, as before the fourth review | All 7 in floor |
| Do not take a second path, or take the wrong subtree | 10, among them all 7 in floor |
| Remember the highest turn instead of the deepest | `predecessors_against_a_sorted_list` |
| Accept any extent at that place | 4 in source, floor and claims |
| Compare an overlap with one neighbor only | `split_extents_do_not_hide_a_committed_overlap` or `a_long_committed_overlap_is_found_past_a_removed_extent` |
| Every abort drops the progress of other searches | `empty_plans_do_not_disturb_a_search` |
| No abort drops it | `saved_progress_follows_the_state` |
| Ignore a device failure on cached reads | 3 in moves |
| Ignore live images for file data | 2: `data_check_commits_hold_their_blocks`, `reference_b_views_and_costs` |

## Costs

Counts from the tests, not times.

| Step | Cost |
| --- | --- |
| Lookup at height 8 | 8 visits, 8 reads without pins, 1 page |
| Scan of reference A | 7 visits for 8 records |
| First allocation of a small group | 1 summary read, 1 bitmap read to count and 1 to search |
| First promise in a group of 266,570 bitmap blocks | The anchor, 266 summary reads and 9 to 17 bitmap reads, see below |
| Later promise there | The anchor for `begin`, nothing for `join`, until more blocks must be counted |
| Later allocation | At most 1 summary and 1 bitmap read when the nearest hint is right |
| Entry says 0 free, wrongly | The search read becomes a fallback read |
| Source of a failed check in a plan's view, two-level trees | 8 reads for an overlap, 9 for a wrong level from the parent, 7 for a claimed block and 8 for a claimed extent. 10 for a claimed extent behind two gaps in a three-level tree. None without a plan |
| Last item at or before a key, height 8 | 8 visits like a lookup, 15 at most |
| Checkpoint after reference B | 7 writes, 3 flushes, 1 read |
| Recovery of reference B, six images | 9 writes, 4 flushes |
| Commit of 250 images | 251 writes, 1 flush |

The bitmap reads of the first promise depend on the floor. The fixed blocks
fill the first eight bitmap blocks and part of the ninth in this group, whose
reserve is 262,144 blocks:

| Purpose of a one-block promise | Bitmap reads |
| --- | ---: |
| `Ordinary` | 17 |
| `Overwrite` | 13 |
| `TreeGrowth` | 11 |
| `Deletion` | 9 |

The summary reads are the 265 blocks for the anchor's count, and the first
one again to compare it with the counted blocks. Before the PR #46 review
this promise read no bitmap block and trusted the summaries.

| Memory | Bytes on a 64-bit target |
| --- | --- |
| Allocator with its three work pages | 12,592, and 24 per open run |
| Plan | 384, and 4,104 per promised image |
| Released extents | One slot each, given by the caller |
| Commit | No list of its own since [KCORE1b](kcore1.md#kcore1b-a-commit-without-lists). It was 4,000 bytes on the stack |

There is no index of blocks and no copy of the bitmap. The
[Q8 limits](format2-journal.md#fixed-reservation) are unchanged.

## Fuzzing

[format2_tree_walk](../fuzz/fuzz_targets/format2_tree_walk.rs) starts from
64 valid trees, 16 of each kind with heights up to 7. The input edits
separators, children, headers and whole blocks and usually seals them again.
The target checks that a walk ends, accepts no block twice and returns
ascending keys, and that lookups and seeks agree with an accepted scan.
Allocation is covered by the model tests. META2c.2 adds [names, listings and
parent walks](format2-namespace.md#fuzzing).

## Open points

- Offline repair of untouched summary entries, [done in
  META2c.5](format2-fsck.md#summary-repair).
- The shares of the reserve, once later stages supply needs.
- A caller cannot give back a single fresh block. Only an abort does. The
  [tree engine](format2-namespace.md#changing-a-tree) of META2c.2 can.
- One serialized writer per group. Concurrent plans are supported only as
  promises: the first commit makes the others stale.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --check`, workspace and fuzz | Pass |
| Clippy with `-D warnings`, workspace and fuzz, CI toolchain 1.100.0 | Pass |
| `cargo test --workspace --locked` | 498 passed, 0 failed, 35 ignored. The ignored tests need `/dev/fuse`, host tools or a large disposable image |
| New tests in release | 85 passed |
| Format 2 codec, journal and device tests in release | Pass |
| i686 in release: codecs, journal, new tests | 77, 78 and 85 passed |
| Core without default features, three no-OS builds, API docs with `-D warnings` | Pass |
| Comparison of the 71 dumped blocks | Pass |
| All 17 fuzz targets, 4,096 runs with the CI flags | Pass |
| `format2_tree_walk`, 8,000 runs with seed 106 | Pass. Before the fourth and the third review's fixes seeds 105 and 104 passed 8,000 runs each, before the second review's seed 103 passed 30,000 runs, and before the first review's seeds 101 and 102 passed 60,000 each |
| Relative links in `doc/`, `git diff --check` | Pass |
