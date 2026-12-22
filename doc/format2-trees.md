# AFS-META2c.1 · Tree traversal and group allocation

**First part of stage 3 of the [implementation plan](format1.md#implementation-plan),
provisional.** This page records the shared traversal of format 2's four
trees, the transaction-local block allocator and their connection to the
[journal 5 writer](format2-journal.md). Everything runs in the simulator.
No mount, CLI, probe or default uses it, and the layout is unchanged.

**Limits first.** No inode or directory operation exists yet. The
transactions here move a root block and change one file with one mapping
leaf. The known [Q6 and Q7 outcomes](format2-journal.md#known-limits) apply
unchanged. META1, META2, the rest of META2c and the freeze stay open. The
results are bounded simulator runs, not a proof, and nothing was timed.

## Scope

| Part | Contents | State |
| --- | --- | --- |
| META2c.1 | Traversal, allocation, journal integration | This page |
| META2c.2 | Inode and directory changes, split and merge, names, parents | Open |
| META2c.3 | File mappings, copy on write, unwritten blocks, tails, merging queries | Open |
| META2c.4 | Orphans, multi-step truncate, reclamation | Open |
| META2c.5 | Format 2 FSCK, ownership, whole-volume golden images | Open |
| META2c.6 | The META2b crash matrix and costs with real trees | Open |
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
- A cursor and a claim carry the state they were made in. After another
  commit, or another change to the plan, they return `Stale`.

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
  and references between trees. FSCK (META2c.5) owns these.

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

**Runs.** One allocation is one run inside one bitmap block. It may be
shorter than asked, down to `least`. The caller continues with the end of
the run as the next goal. The search goes from the goal to the end of its
bitmap block, then the part before it, then the following bitmap blocks.

**Refusals.**

| Result | Meaning |
| --- | --- |
| `NoSpace` | The promise does not fit. The free count was confirmed from the bitmap |
| `Exhausted`, `Fragmented` | The whole bitmap was searched |
| `Budget` | 1,024 bitmap blocks were searched in one call. Says nothing about space and names where to go on |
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
and delete. META2c.2 to META2c.4 must supply measured needs before tuning.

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
either order.

**Anchor.** Its free count is advisory, so an allocation alone does not log
the anchor. When something else changes the anchor, the plan writes its own
count into it.

### Summary damage

An entry that differs from its bitmap block is compared with both homes, so
the expected lag before a checkpoint is not reported. A real difference is
returned by `take_report` and counted. Reads repair nothing.

**Repair boundary, for review.** A checkpoint rewrites the entries of the
bitmap blocks that it installs. A wrong entry of a bitmap block that no
transaction touches survives, even when its summary block is rewritten for a
neighbor. The smallest reproducer is `untouched_entries_stay_wrong` in
[allocate.rs](../platform/simulator/tests/format2_trees/allocate.rs).
[FORMAT1](format1.md#free-space) says that such a block is rebuilt and
reported. An entry that says too much costs a wasted read. One that says too
little can cost a full search before a refusal, never a wrong refusal. An
online repair would need a rule for writing a summary block without a
bitmap change. This stage adds none. The choice belongs to the owner, and
offline repair to META2c.5.

## Tests

[format2_trees.rs](../platform/simulator/tests/format2_trees.rs) has 50
tests in five modules.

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

Other seeds: `0x2c11` to `0x2c14` for the walks, `0x2c1d` for random moves
and `0x2c21` to `0x2c23` for the allocation model. No divergence remained to
reduce.

**Sensitivity.** Each fault was put into a scratch copy and removed again:

| Fault | Failing tests |
| --- | --- |
| Drop the inherited upper bound | 2: `reference_a_inherited_interval`, `a_bad_pin_does_not_expose_its_home` |
| Prefer the home over a pin | 18, among them both reference tests with commits and the three model tests |
| Trust the summary | 6 in allocate, among them both hint tests, `refusals_are_distinct` and `untouched_entries_stay_wrong` |
| Ignore a device failure on cached reads | 3 in moves |
| Ignore live images for file data | 2: `data_check_commits_hold_their_blocks`, `reference_b_views_and_costs` |

## Costs

Counts from the tests, not times.

| Step | Cost |
| --- | --- |
| Lookup at height 8 | 8 visits, 8 reads without pins, 1 page |
| Scan of reference A | 7 visits for 8 records |
| First allocation of a small group | 1 summary read, 1 bitmap read |
| First promise of a group | All summary blocks once, as a mount does. 265 reads for 266,570 bitmap blocks |
| Later allocation | At most 1 summary and 1 bitmap read when the hint is right |
| Entry says 0 free, wrongly | 1 recount read and 1 fallback read more |
| Checkpoint after reference B | 7 writes, 3 flushes, 1 read |
| Recovery of reference B, six images | 9 writes, 4 flushes |
| Commit of 250 images | 251 writes, 1 flush |

| Memory | Bytes on a 64-bit target |
| --- | --- |
| Allocator with its three work pages | 12,576, and 24 per open run |
| Plan | 240, and 4,104 per promised image |
| Released extents | One slot each, given by the caller |
| Commit | A 4,000-byte list on the stack |

There is no index of blocks and no copy of the bitmap. The
[Q8 limits](format2-journal.md#fixed-reservation) are unchanged.

## Fuzzing

[format2_tree_walk](../fuzz/fuzz_targets/format2_tree_walk.rs) starts from
64 valid trees, 16 of each kind with heights up to 7. The input edits
separators, children, headers and whole blocks and usually seals them again.
The target checks that a walk ends, accepts no block twice and returns
ascending keys, and that lookups and seeks agree with an accepted scan.
Allocation is covered by the model tests. Parent walks and names stay open
for META2c.2.

## Open points

- The [repair boundary](#summary-damage) for untouched summary entries.
- The shares of the reserve, once later stages supply needs.
- A plan cannot give back a single fresh block. Only an abort does. META2c.2
  decides whether splits need more.
- Data into existing unwritten blocks is refused until META2c.3.
- One serialized writer per group. Concurrent plans are supported only as
  promises: the first commit makes the others stale.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --check`, workspace and fuzz | Pass |
| Clippy with `-D warnings`, workspace and fuzz, CI toolchain 1.100.0 | Pass |
| `cargo test --workspace --locked` | 463 passed, 0 failed, 35 ignored. The ignored tests need `/dev/fuse`, host tools or a large disposable image |
| New tests in release | 50 passed |
| Format 2 codec, journal and device tests in release | Pass |
| i686 in release: codecs, journal, new tests | 77, 78 and 50 passed |
| Core without default features, three no-OS builds, API docs with `-D warnings` | Pass |
| Comparison of the 71 dumped blocks | Pass |
| All 17 fuzz targets, 4,096 runs with the CI flags | Pass |
| `format2_tree_walk`, 60,000 runs each with seeds 101 and 102 | Pass |
| Relative links in `doc/`, `git diff --check` | Pass |
