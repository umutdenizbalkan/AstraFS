# AFS-META2c.6 · Crash qualification with real metadata operations

**Sixth part of stage 3 of the [implementation plan](format1.md#implementation-plan),
provisional.** The names, files and orphans of format 2 are crashed here at every write
and flush, in every mode, with transactions that the real code builds. It adds no feature
and changes no layout. Everything runs in the simulator.

## Results in short

- **One bug, fixed.** New file data could take blocks that the newest transaction had
  just freed. [Below](#the-bug).
- No other rule was broken. Each crash gave the state before or after a transaction, and
  no refusal came without a fault.
- One damaged journal block gave the right state, a refusal, or the loss of the newest
  acknowledged transaction inside the [accepted
  window](format1.md#journal-damage-after-acknowledgement).
- One deterministic limit is **missed**: 4 KiB overwrite and `fdatasync` of a file with a
  mapping leaf, 20 KiB instead of 16. [Below](#deterministic-limits).

## The bug

`t` frees blocks and is acknowledged. `t + 1` writes its data into them before its commit.
The power goes, and one ring block of `t` is lost too. Recovery then falls back to the
state before `t`, which the policy allows. That state still uses the blocks, so it had
foreign contents or a broken mapping tree. It happened in all three modes.

[`window`](../platform/simulator/tests/format2_crash/window.rs) has the failing test, which
was committed before the fix. The owner approved the [rule](format1.md#reuse-of-freed-blocks)
on 2026-12-26: blocks that the newest transaction freed take no new data until the next
commit or a checkpoint. The [model](q6-q7-outcome.md#correction-of-2026-12-26-reuse-of-freed-blocks)
fails with the old rule and passes with the new one.

### What the rule costs in a nearly full group

200 rounds each in a group of 1,600 blocks, with the same tests before and after the change
([`near_full`](../platform/simulator/tests/format2_crash/near_full.rs)). *Spare* is what
ordinary data can still take.

**With the default reserve of 512 blocks nothing changed:** not one more checkpoint, commit
or refusal in any of the 24 runs. The other 48 runs set the reserve to 0. These changed:

| Work | Mode | Spare | Commits, old → new | Checkpoints, old → new |
| --- | --- | ---: | ---: | ---: |
| 128 KiB overwrites | Digests, two flushes | 40 | 200 → 346 | 3 → 5 |
| 128 KiB overwrites | Digests, two flushes | 8 | 800 → 800 | 12 → 799 |
| 128 KiB overwrites | Integrity off | 40 | 200 → 363 | 3 → 5 |
| 128 KiB overwrites | Integrity off | 8 | 26 → 26 | 200 → 226 |
| Truncate, append 128 KiB | Digests, two flushes | 8 | 400 → 595 | 6 → 9 |
| Truncate, append 128 KiB | Integrity off | 8 | 400 → 594 | 4 → 8 |
| Truncate, append 128 KiB | `DATA_CHECK` | 8 | 520 → 641 | 159 → 159 |

More commits means that a write was done in smaller parts. 4 KiB overwrites, and removals
of 1 MiB files followed by a new one, cost the same as before.

Space that waits for the next commit: 1 block after a 4 KiB overwrite, up to 33 after
128 KiB, and up to 258 after a step of reclamation. It counts as free. No operation
reported a full group that a checkpoint would have helped, and each refusal was tried
again behind a checkpoint to show it. The table for held blocks takes [2,048 bytes in two
flushes and 6,144 bytes with
`DATA_CHECK`](format2-journal.md#memory).

## Coverage before this milestone

*Real* means transactions of the real tree code. *Depth* counts crashes in a row.

| Suite | Operations | Modes | Subsets at a barrier | Torn | Depth | After the crash |
| --- | --- | --- | --- | --- | ---: | --- |
| [`format2`](format2-journal.md#coverage) | Fixtures: create, hole write, overwrite, conversion, replacing rename, unlink while open, two-step truncate, mkdir, long symlink | Both orders, integrity on | All up to 256 | Yes | 3, one history 5 | One recovery cut, dropped writes, one-block faults |
| [`format2_names`](format2-namespace.md#tests) | Real: create with splits, mkdir, link, unlink with collapse, rename, move, rmdir | Both orders, integrity on | All up to 256 | Yes | 2 | Device errors, failed flushes, half-done plans |
| [`format2_files`](format2-mappings.md#crash-results) | Real: copy on write in and out of the inode, conversion, punch and reuse, zero, leaf split, long truncate | All three | All up to 128 | Yes | 3 | Device errors, failed flushes, lost data blocks |
| [`format2_orphans`](format2-orphans.md#crash-results) | Real: first record, unlink while open, last close, replacing rename, long truncates, long removal, second leaf of records and back | All three | All up to 64 | Yes | 2 | Reclamation to the end, device errors, failed flushes |

Not repeated here: device errors, failed flushes, lost data blocks, and growth of the tree
of orphan records.

## What was missing

All of it is in [`format2_crash`](../platform/simulator/tests/format2_crash.rs).

| Gap | Closed by |
| --- | --- |
| Names with integrity off | `matrix` |
| Rename, link, unlink and removal of symlinks, short and long | `matrix`, on **planted** symlinks. Since META2c.7 also their [creation](#symlinks) |
| Append, write in chunks, short truncate, truncate of several steps with reclamation | `matrix` |
| Several operations in one transaction | `matrix`, `long` |
| Splits, root growth and collapse of names, inodes and mappings in all modes | `matrix`. Each case proves that the tree really grows and shrinks |
| A stop of the system that keeps the device cache, before each event | `matrix`, `deep`, `long` |
| Crashes in a recovery that installs, discards or restores a lost tail copy | `matrix` takes one image for each combination |
| Eight crashes in a row | `deep`, `long` |
| One lost journal block at each barrier of real histories | `faults`, `long` |
| Several groups with live transactions | `groups` |
| One model for names, files and orphans together | `truth` |
| FSCK before recovery, work after it, and reuse of blocks | `judge` |
| Long histories with crashes, and a fuzz target | `long`, `format2_crash` |
| Costs of real trees | `costs` |

No operation created a symlink at that time. META2c.7 added it, with [crash cases of its
own](#symlinks).

## How a result is judged

[`judge`](../platform/simulator/tests/format2_crash/judge.rs) does this for every image:

1. FSCK runs before recovery. Its counts and its newest transaction must be those of the
   expected state. It may report only what a crash leaves: a tail with one copy, and
   summaries or a flag that recovery corrects.
2. Recovery must find exactly the expected state, compared in every stored field.
3. The raw-block reader and FSCK with data checks must agree afterwards and find nothing.
4. On a sample, work goes on: reclamation to the end, up to 15 more steps with names,
   file data and checkpoints, and one more full check.

The expected states come from a session without a crash. There, after each transaction,
[`truth`](../platform/simulator/tests/format2_crash/truth.rs) has compared names, links,
sizes, times, mappings and contents with a model that shares no code with the core. Two
things it does not decide by itself: it takes the place of a new file block from the group
once and holds the group to it, and it uses the core's hash to check the key of a name.

`guard` reads the recorded writes of each session. New data must not hit a block of the
state before, one that the state before that still needs, or one with a live image.
Nothing may hit a block that a live data-check transaction holds, and the ring takes each
block once until the tail moves.

A transaction can be complete before its last flush returns. That also happens when a cut
transaction is tried again and part of its images are already there. The later state is
right then, and the judge decides by the contents.

## Crash matrix

14 cases, each a history with a checkpoint at its end, in three modes. The seeds are
`0x2c600001` to `0x2c60000e`. The [cases](../platform/simulator/tests/format2_crash/matrix.rs)
name their operations.

| Counts of the long run | Integrity off | Digests, two flushes | `DATA_CHECK` |
| --- | ---: | ---: | ---: |
| Transactions | 95 | 95 | 95 |
| Barriers | 872 | 869 | 888 |
| of them with every subset | 758 | 756 | 767 |
| Images with whole blocks | 11,284 | 11,039 | 12,509 |
| Images with one torn block | 24,324 | 24,356 | 24,236 |
| Random mixtures | 5,600 | 5,572 | 5,540 |
| Recoveries cut again, by kind of work | 84 | 84 | 84 |
| Stops of the system | 887 | 889 | 871 |
| of them followed by a power cut in the recovery | 121 | 120 | 133 |
| Images on which work went on | 1,221 | 1,213 | 1,264 |

**Bounds.** Every subset up to 256 combinations, so eight blocks. Larger barriers take all
prefixes, each single block, each single gap and 32 random choices. Each block is torn at
each of the 7 sector boundaries, both ways, plus 16 random masks per barrier. Recoveries
that are cut again use limit 64, 4 random choices and 4 masks. A torn block is a mixture of
512-byte sectors, never within one.

**Eight crashes in a row.** `deep` cuts a recovery at all barriers with every subset up to
64, takes 40 of the new states, and starts again, eight times. Three histories in three
modes, seed `0x2c603002`: 24 to 254 new states on a level and 813 recoveries in each mode,
all right. A stop with the cache alive after each write of these recoveries gave the same
state. Then each journal block is lost once in each last state: the right state or a
refusal, never another state.

**Three groups.** `groups` mixes the writes of three sessions in one cache, where a flush of
one group also makes the blocks of the others durable. 24 orders in each mode, seed
`0x2c604002`: 7,200 cuts, 4,952 of them with transactions in more than one group, and 2,451
cuts of the recoveries. Each group had its own right state, in any order of recovery.

## One damaged journal block

The fault is garbage, or what the block held before. There is at most one between two
completed recoveries, with any number of crashes.

`faults` loses each block of the tails and of the used ring after each write and flush of one
history and of its recoveries (seed `0x2c606002`):

| Mode | Power cut in | Right state | Refused | Newest transaction lost |
| --- | --- | ---: | ---: | ---: |
| Integrity off, and digests with two flushes | a commit | 1,783 | 716 | 518 |
| | the checkpoint | 544 | 1,230 | 18 |
| | a recovery | 27,153 | 33,922 | 980 |
| `DATA_CHECK` | a commit | 1,741 | 674 | 500 |
| | the checkpoint | 575 | 1,192 | 24 |
| | a recovery | 35,189 | 40,202 | 1,048 |

The random histories below try 16 damaged copies of an image and often go on with one:

| Mode | Right state | Refused | Newest lost | Went on, of them with a loss |
| --- | ---: | ---: | ---: | ---: |
| Integrity off | 24,973 | 1,226 | 247 | 838, 80 |
| Digests, two flushes | 25,336 | 1,184 | 209 | 827, 60 |
| `DATA_CHECK` | 25,197 | 1,257 | 210 | 818, 61 |

These numbers are no probabilities. The tests prefer the blocks that matter. Every loss was
the newest acknowledged transaction, from a fault in one of its own ring blocks, before a
next transaction or a floor proved it, and the state before it was whole. FSCK called every
refused image `corrupt` and named the same newest transaction as recovery on all others.

## Random histories

[`life`](../platform/simulator/tests/format2_crash/life.rs) picks names, files,
reclamation, combined plans, checkpoints and restarts. The groups have 90, 300 or 900
blocks and the smallest ring. The device stops at any write or flush, often in a recovery.

| Long run | Histories, restarts each | Transactions | Crashes, of them in a recovery | Most in a row | Full group |
| --- | --- | ---: | ---: | ---: | ---: |
| Integrity off | 40, 250 | 68,231 | 10,000, 6,441 | 27 | 12,923 |
| Digests, two flushes | 40, 250 | 70,562 | 10,000, 6,444 | 34 | 12,374 |
| `DATA_CHECK` | 40, 250 | 68,660 | 10,000, 6,439 | 24 | 13,349 |
| With faults, three modes | 45, 250 | 79,172 | 11,250, 7,313 | 23 | 14,143 |

Seeds: `0x2c601006` to `0x2c60102d`, with faults `0x2c602006` to `0x2c602014`. The ring was
written about 15 times over in each history. A failure prints its operations up to the first
wrong step, which is the shortest failing prefix of that seed, and a line for
`CRASH_REPLAY` that runs it again.

The fuzz target [`format2_crash`](../fuzz/fuzz_targets/format2_crash.rs) takes the same
choices from its input: five restarts, five operations between them, and none to two damaged
copies.

## Deterministic limits

The rows of [format1](format1.md#deterministic-limits) with real trees
([`costs`](../platform/simulator/tests/format2_crash/costs.rs)). The hybrid rows are off.
Bytes at sync time are the same in the three modes. Flushes are 2 in two-flush order and 1
with `DATA_CHECK`, and 1 in both for the rename. All flush limits are met.

| Synced operation | Where the mappings are | Bytes | Limit | |
| --- | --- | ---: | ---: | --- |
| 4 KiB overwrite and `fsync` | in the inode | 16 KiB | 20 KiB | Met |
| | in a leaf | 20 KiB | 20 KiB | Met |
| 4 KiB overwrite and `fdatasync` | in the inode | 16 KiB | 16 KiB | Met |
| | in a leaf | **20 KiB** | 16 KiB | **Missed** |
| 128 KiB overwrite and sync | in the inode | 140 KiB | 144 KiB | Met |
| | in a leaf | 144 KiB | 144 KiB | Met |
| Rename in one directory | one inode leaf | 12 KiB | 16 KiB | Met |
| | two inode leaves | 16 KiB | 16 KiB | Met |

The core has one kind of commit. It logs the inode for its times, also when only
`fdatasync` asks. A path without that is [open](TODO.md), and no limit was changed. An
overwrite in the middle of one extent splits it into three items. They leave the inode then,
and the file has a leaf from that write on.

### Longer workloads

Seed `0x2c605001`, one operation in each transaction, in a group of 3,000 blocks. *Homes*
are the deferred writes of metadata and summaries in checkpoints.

| Workload | Commits | KiB at sync, average and most | Checkpoints | Homes in all, most in one |
| --- | ---: | ---: | ---: | ---: |
| 4 KiB overwrites, random | 1,000 | 20.0, 28 | 15 | 75 to 76, 6 |
| 4 KiB overwrites, in order | 1,000 | 20.0, 28 | 15 | 69 to 83, 7 |
| 128 KiB overwrites | 250 | 144.0, 144 | 3; `DATA_CHECK` 16 | 12, 4; `DATA_CHECK` 64, 4 |
| 4 KiB appends | 250 | 20.2, 28 | 3 | 17 to 19, 7 |
| Creates | 500 | 20.5, 32 | 9 | 109, 15 |
| Renames | 500 | 19.1, 32 | 9 | 107, 14 |
| Unlinks of empty files | 500 | 17.1, 24 | 8 | 100, 14 |

Flushes at sync time never varied: 2 or 1 with data, 1 without. A checkpoint adds 3 flushes
and 4 tail blocks. A checkpoint that a commit asks for is not part of the bytes at sync time
above.

A recovery takes 4 flushes, 5 with a lost tail copy. Right after these workloads it wrote 35 to
207 blocks. It installs **every** image in the ring, in order, also older versions of the
same block, while a checkpoint writes only the newest one. That is right, but it costs more
writes than a mount needs. It is an [open item](TODO.md) for performance.

These are counts of writes, not times. They choose no default commit order.

## Do the tests notice?

Each change was made alone in a scratch copy, and the short selection had to fail.

| Broken rule | Caught by, among others |
| --- | --- |
| No flush between the data and its descriptor | `matrix` in both two-flush modes |
| No flush at the end of a commit | `matrix`, `deep`, `groups`, `long` |
| No flush between the homes and the final tail | `matrix`, `deep`, `long` |
| Freed blocks do not wait for the next commit | `window::the_state_before_a_lost_transaction_is_whole`, `long`, `matrix` |
| Blocks of a data-check transaction do not wait for a checkpoint | `matrix`, `groups` and `long` with `DATA_CHECK` |
| New data may take the home of a live image | `long` in all modes |
| No orphan record for an unlinked file | `matrix`, `long` |
| Recovery accepts data with a wrong digest | `matrix` with `DATA_CHECK` |
| A read accepts data with a wrong digest | `format2_files::damage::a_damaged_file_block_fails_alone` |
| A tail is written once | Nearly all |
| A lost tail copy is not restored | `deep`, `faults`, `long`, `matrix` |
| No gap evidence | `faults`, `long`, `window::the_next_commit_ends_the_hold` |
| A checkpoint writes homes before its floor record | `faults` in all modes |
| A recovery writes no floor record | Nearly all |

Two of these were not caught at first. The checkpoint order needs a crash in the checkpoint,
one lost ring block, and a home that only the newest transaction changed. `faults` was
written for that. The rule for live images is checked twice, by the allocator and by the
writer, so the change has to remove both checks.

## Symlinks

META2c.7 added the [creation of symlinks](format2-namespace.md#symlinks) and these tests.
The seeds and histories above stay as they were.

- Four cases of the matrix, `0x2c60000f` to `0x2c600012`: short targets, long targets
  with reclamation and reuse of their blocks, a plan with symlinks, writes and a rename
  over one of them, and a long symlink that splits the roots of names and inodes.
- `long::symlinks_*`: random histories in which an eighth of the choices are symlinks
  with targets of 1, 40, 111, 112, 113, 600 or 4,095 bytes. They have crashes at any
  event, restarts and damaged journal blocks. Seeds from `0x2c701000`.
- The [fuzz target](../fuzz/fuzz_targets/format2_crash.rs) makes them in half of its
  histories.

The model knows a long target as a file of one block, with the same rules for its place,
its bytes and its generations.

AFS-POSIX1 added [four cases and a random history with attributes](#attributes).

Results of 2026-12-26, all right:

| Run | Transactions | Crashes | Of them in a recovery | Most in a row |
| --- | --- | --- | --- | --- |
| Short histories, three modes | 6,341 | 720 | 471 | 17 |
| Long histories, three modes | 81,449 | 11,250 | 7,288 | 23 |

The four matrix cases have 6,199 power cuts and 679 kernel crashes in the short
selection. No defect of the core was found.

## Attributes

[AFS-POSIX1](posix1.md) added these. The seeds and histories above stay as they were.

- Four cases of the matrix, `0x2c600013` to `0x2c600016`: attributes of a file, a directory, the root and a file
  without a name; FIFO, socket and devices with links, replacement and removal; several sizes, attributes and new
  names in one transaction; and a new size with attributes, equal, longer, and shorter in several steps.
- `long::attributes_*`: random histories in which a third of the choices are attributes, sizes with attributes, or
  inodes without contents. Seeds from `0x2c801000`.
- The [fuzz target](../fuzz/fuzz_targets/format2_crash.rs) makes symlinks in a third of its histories and attributes in another.

The model has its own mode, owner, times and device number for each inode, and the judge compares all of them, the root's too.
A state with a new size and old attributes is neither the one before nor the one after, so it fails.

Results of 2026-12-29, short and long selection together, all right:

| Run | Transactions | Crashes | Of them in a recovery | Most in a row |
| --- | ---: | ---: | ---: | ---: |
| Four new cases, three modes: every subset at 1,013 of 1,114 barriers, else samples | 174 | 36,768 | - | - |
| `long::attributes_plain`, short and long | 34,535 | 3,990 | 2,634 | 16 |
| `long::attributes_digests`, short and long | 34,499 | 3,990 | 2,585 | 18 |
| `long::attributes_data_check`, short and long | 35,490 | 3,990 | 2,596 | 18 |

The histories also read 41,294 images with one damaged journal block: 38,426 gave the right state, 2,457 were refused, and 411 lost the newest
transaction, which is the [accepted window](q6-q7-outcome.md#policy). The whole matrix, old cases included, passed again.

## What runs where

| Where | What |
| --- | --- |
| CI, `core` | The short selection: all cases with every subset up to 32, 6 histories of 40 restarts per mode with and without faults, eight crashes in a row, groups, limits, a nearly full group |
| CI, `format2-crash`, three parts | The short and the long tests: `operations`, `histories`, `faults` |
| CI, `fuzz-format2 (crash)` | 2,048 inputs, seed 13 |
| By hand only | `NEARFULL_ROUNDS=200` and `COST_ROUNDS=1000`, which gave the tables above, the broken rules, and the fuzz target with more seeds |

```sh
cargo test --locked --release -p astrafs-simulator --test format2_crash -- --include-ignored
```

## Limits

- Simulator and portable core. No mount, no real device, no thread. One operation runs at a
  time in a group, and none spans two groups.
- Faults hit one journal block. Damaged homes, lost file data and two faults at once are
  outside this policy. [Files](format2-mappings.md#crash-results) and
  [FSCK](format2-fsck.md) have tests for the first two.
- Barriers with more than eight blocks are sampled as stated.
- The matrix uses small groups with one bitmap block and one summary block. Groups with more
  are in the [other suites](format2-trees.md).
- The format stays unfrozen. META2c.7 is next.

## Checks run

| Check | Result |
| --- | --- |
| `cargo fmt --check` and Clippy with `-D warnings`, workspace and fuzz, CI toolchain 1.100.0 | Pass |
| `cargo test --workspace --locked`, without optimization | 852 passed, 0 failed, 63 ignored. 27 of the ignored tests are the long ones here. The others need `/dev/fuse`, host tools, a large disposable image or a long model search |
| The 27 long tests, release | All passed, in 9.6 minutes on 4 cores |
| Format 2 in release: codecs, journal, trees, names, files, orphans, check, crashes | 80, 80, 90, 75, 112, 60, 36 and 45 passed |
| The same on i686, before 64-bit became a requirement | The same numbers passed |
| Core without default features, three no-OS builds, API docs with `-D warnings` | Pass |
| The dumped blocks and the eleven golden images against the Python encoders | Pass |
| All 21 fuzz targets, 4,096 runs with the CI flags. `format2_crash` also with the seeds 14 to 16 | Pass |
| Relative links in `doc/`, `git diff --check` | Pass |

**Not run locally:** the mounted, PERF and READ1 jobs, which this change does not touch, and the
real `fsck` dispatcher with the helpers, which CI runs.
