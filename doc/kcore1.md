# AFS-KCORE1 — A core for a kernel driver

The same core should serve the simulator, a Linux server in user space, a Linux kernel driver and YARM. It decides which
bytes it needs and what they mean. The host schedules, submits, waits, cancels and stores.

**KCORE1a, this record, is the first step.** An exact lookup in a committed tree of format 2 can return to its host for each
device read and go on later. The stacks of the other operations are measured in bytes. **KCORE1 stays open.** Nothing here
is a kernel module, a stable interface or a C ABI. The format has not changed and is not frozen.

- [What works now](#what-works-now)
- [The contract of a waiting lookup](#the-contract-of-a-waiting-lookup)
- [Requirements and tests](#requirements-and-tests)
- [Stack](#stack)
- [CPU time and device calls](#cpu-time-and-device-calls)
- [Who owns which memory](#who-owns-which-memory)
- [A compile-only probe with kernel flags](#a-compile-only-probe-with-kernel-flags)
- [Residual dependencies on older formats](#residual-dependencies-on-older-formats)
- [Data digests against the kernel source](#data-digests-against-the-kernel-source)
- [What comes next](#what-comes-next)
- [Open decisions](#open-decisions)

## What works now

[`PendingLookup`](../core/src/format2/tree/resume.rs) takes a typed root and a key of one of the four trees. It ends, fails
with a typed error, or hands out a request for one home block and returns. The synchronous
[`lookup`](../core/src/format2/tree.rs) keeps its interface. Both run the same code: `copy_pinned` prefers a pin, `Step::judge` checks a block
and `Step::turn` selects the next one. There is no second walker.

```text
host                                      core
start(now, page) ───────────────────────► pinned blocks are copied and checked
        ◄──────────── Read(request for 518)  the first block without a pin
returns, unwinds its stack, does other work
the backend fills the page of the request
resume(now, request.filled(518, 4096)) ─► ticket, view, block and bytes are checked,
        ◄──────────── Done(item, path, page)  and the walk goes on from that block
```

A trace of the test with a [root that moves](../platform/simulator/tests/format2_resume/moving.rs). A real allocator moves an inode
leaf from block 517 to 817 and later to 917. The mapping leaf 518 stays. Three lookups follow each step.

| State | Inode leaf | Mapping leaf | Home reads, each one a suspension |
| --- | --- | --- | --- |
| First commit, no checkpoint | 517, pinned | 518, pinned | None |
| After its checkpoint | 517 | 518 | 517, 518, 518 |
| Next commit moves the root, no checkpoint | **817, pinned. Its home is stale** | 518 | 518, 518 |
| Recovered from the device bytes | 817, pinned | 518, pinned | None |
| After a checkpoint | 817 | 518 | 817, 518, 518 |
| Moved again | 917, pinned | 518 | 518, 518 |
| After a checkpoint | 917 | 518 | 917, 518, 518 |

The mapping leaf has a pin again after the recovery, since the ring still holds its image from before the checkpoint.

**Changes of the core's interface.** All are additions but one:

- `format2::tree::resume` is new. It is a pilot and can change.
- `View::settled` gives the committed state of a view without a plan. The sealed trait `Committed` has a new method `instance`.
- `Offline::at` is no longer a `const fn`, because each value gets a number of its own.

**What did not change:** planned and quiet views, searches in order, scans, and every write, publication, checkpoint and recovery. They
are synchronous. So are seeks and scans of a committed tree.

## The contract of a waiting lookup

| State | Who has the page | What can happen |
| --- | --- | --- |
| New | The host | `start` takes the page |
| Waiting | The request. Then its completion | `resume`, `cancel`, or drop the lookup |
| Finished with a result | The result, which lends the item. `into_page` gives the page back | |
| Finished with an error | The error, with the page | |
| Cancelled while waiting | Still the request | The late completion gives the page back, without a result |

**Identity.** A request has a ticket: the number of its lookup and of the request in it. The lookup's number comes from one
counter of the program, so no two are the same. A completion with another ticket comes back unused, also for the same block. It does not
end the lookup that waits. Then the block number and the count of bytes that the host reports must match, or the lookup
ends with `Completion`. The core cannot know whether a backend reported the truth. If it did not, the
address in the block, its checksum and its place in the tree are checked as before.

**Coherence.** The lookup remembers two things: the instance of the writer, and the newest sequence. It compares both
before it looks at returned bytes.

- After a **commit** the lookup is stale. Its blocks could be free and in use for something else.
- After a **recovery or a new admission** the writer is another instance, even if the sequence and all bytes are the same. The lookup is
  stale, and the new writer is not stopped.
- Two **identical images** have two writers and so two instances.
- A **checkpoint** changes neither, and the lookup goes on. A request goes out only for a block without a pin. A checkpoint writes the homes
  of pins, the summaries and the tail, and none of them is this block. So the read gives the same bytes before, during and
  after it. The path is still that of the same committed tree. Blocks that the walk still needs may have lost their pin. Then their home is
  current, and it asks for them.
- A **stop** of the group or a failed device ends the lookup as `Stopped`, also when everything is in memory.

The order of the checks is: ticket, read error, instance, stop, sequence, block and length, contents. So a read error is never bad metadata, and
only damage in a block of the current state stops the group.

**Pages.** The page is a value of the host's type that moves: `&mut Block`, a box, or a handle of a kernel page. The request
owns it while the backend can touch it. Nobody else can use it before. The core never holds it while the host runs. The crate documentation
has four programs that the compiler has to refuse: two completions, reuse in flight, a write after the completion and a copy of a waiting lookup.
A host that drops a request in flight has to know that its backend is done, as with any buffer.

**No borrow while waiting.** A waiting lookup holds no reference to the device, the writer or a stack frame. It can move
to another thread. The host may take and release its own locks for each call. It must give `resume` the state of one moment, and no commit may run during
the call. The borrow of the writer sees to that in Rust, and an adapter has to do it with a lock.

**Shutdown.** Cancel the lookups, wait for all reads, and take the pages out of the completions. `DelayedReads::drain` of the
[simulator's driver](../platform/simulator/src/delayed.rs) does that.

### How writes could follow

This is a sketch. None of it is built.

- A write is a request with a ticket that owns its bytes until the completion. An ordered step may have many in flight.
- A flush is a request with a **phase**: payload, commit, install or tail. It may go out only when all writes before it have completed. The completion of
  the flush, and not of the writes, is what allows the next phase.
- **A failed operation may have taken effect.** A failed or lost write or flush leaves an outcome that nobody knows. The
  machine stops the group, as the synchronous writer does, and it never sends the operation again on its own. Only a recovery decides.
- A cancelled commit is not undone. After the first write of a descriptor a caller can only stop waiting for the result.
- Pins become visible at the same point as today: after the flush that commits.

## Requirements and tests

All in [`format2_resume`](../platform/simulator/tests/format2_resume.rs), if nothing else is said.

| Requirement | Test |
| --- | --- |
| A. A real root that moves, before and after a checkpoint and a recovery, three modes | `moving::a_moved_root_is_found_through_its_pin_then_at_home` |
| B. Four kinds, eight heights, at home, pinned and mixed: hits, gaps, boundaries, misses below the first separator, empty roots, 12 kinds of damage at each depth. Item, path, claims, error, counts, addresses, stop | `reference::lookups_give_what_they_gave_before` |
| B. Two lookups that wait at once, in every order | `schedule::two_lookups_wait_at_once_in_every_order` |
| C. Each read fails once, then a new lookup | `schedule::each_read_fails_once` |
| C. Another lookup's completion for the same block, late and repeated ones | `schedule::a_completion_of_another_lookup_is_refused` |
| C. Wrong block, short read | `schedule::a_wrong_or_short_reply_gives_no_metadata` |
| C. A stop or a failed device at every step | `schedule::a_stop_is_seen_at_every_step` |
| C. Commit, recovery, identical image while a read waits | `schedule::a_lookup_belongs_to_one_state_of_one_writer` |
| C. Checkpoint while a read waits | `schedule::a_checkpoint_does_not_disturb_a_lookup` |
| C. Cancellation and reuse of the page | `schedule::a_page_stays_with_the_backend_after_a_cancellation` |
| C. 256 random schedules with a bound on steps, no request left | `schedule::random_schedules` |
| D. Damage of a committed tree against a mistake of a plan | `schedule::damage_stops_writers_and_not_readers`, `schedule::plans_and_admissions_have_no_waiting_lookups`, and all fixtures of [`format2_trees::walk`](../platform/simulator/tests/format2_trees/walk.rs), which now ask both drivers |
| Hostile blocks | The fuzz target [`format2_tree_walk`](../fuzz/fuzz_targets/format2_tree_walk.rs) compares both drivers |

**The reference is independent of the change.** [`lookups.txt`](../platform/simulator/tests/format2_resume/lookups.txt) has the results of 39,672 lookups,
saved with the unchanged core of `3b7ba56`: a line with sums for each tree, and a hash over every detail. A second model in the tests reads
the raw bytes, searches from one end to the other and uses no code of the walk. In the random schedules, 6,036 lookups ended with a result, 1,788
became stale and 1,260 were cancelled. In 2,552 steps at least two waited at once.

**Sensitivity.** Each change was made in a copy, which then ran `format2_resume` and `format2_trees`. The unchanged copy passed all 112 tests that were selected.
All 16 changes were noticed.

| Change | Noticed by |
| --- | --- |
| Prefer a stale home to a pin | `moving::a_moved_root…`, `reference::…`, `pins::every_kind_of_block_prefers_its_pin` and 28 more |
| Accept any ticket. Number requests without the lookup | `a_completion_of_another_lookup_is_refused`, `a_page_stays_with_the_backend…`, `random_schedules` |
| Accept a wrong block. Accept a short read | `a_wrong_or_short_reply_gives_no_metadata` |
| Drop the inherited upper bound | `reference::…`, `walk::reference_a_inherited_interval`, `pins::a_bad_pin_does_not_expose_its_home` |
| Ignore the instance. Ignore the sequence. Judge before both | `a_lookup_belongs_to_one_state_of_one_writer` |
| Ignore a stop at a completion, or everywhere | `a_stop_is_seen_at_every_step` |
| Take a read error for damage | `each_read_fails_once` |
| Damage does not stop the group | `damage_stops_writers_and_not_readers`, `reference::…` |
| Start again from the root at each completion | 15 tests |
| Forget a cancellation | `a_page_stays_with_the_backend_after_a_cancellation` |
| A wrong level in a claim | 13 tests |

## Stack

**Base:** `3b7ba56`, the merge of PR #60. Nothing came between it and this work. The harness was added first, in `acaa7af`, with the core unchanged.
Both sides ran it with this command, on x86-64 Linux, in the default release profile without other flags, with stable Rust 1.97.0 and 1.101.0:

```sh
cargo test --locked --release -p astrafs-simulator --test format2_resume --test format2_names \
  --test format2_files --test format2_orphans --test format2_fsck stack_use -- --nocapture
```

Bytes. Where the two compilers differ, both values are given: 1.97, then 1.101.

| Operation | Base | Now | Ceiling |
| --- | ---: | ---: | ---: |
| Lookup, synchronous, eight levels | 6,237, 6,381 | 3,843, 3,699 | 3,920, new |
| Lookup that returns for each read, the deepest call | - | 1,971 | 2,048, new |
| Namespace, in bytes | 15,741, 15,786 | 15,552, 15,408 | 15,840, new |
| Namespace, the older measurement in whole KiB | 15 KiB | 15 KiB | 15 KiB |
| Files | 14,112, 14,157 | 13,446, 13,491 | 14,224 |
| Orphans | 14,544, 14,589 | 14,355, 14,157 | 14,656 |
| Check and summary repair, offline only | 13,824, 13,869 | the same | 13,952 |
| Commit with 250 images | 9,792, 9,693 | 9,747, 9,693 | 9,860, new |
| Commit with 200 blocks of data | 9,792, 9,738 | 9,747, 9,738 | 9,860, new |
| Checkpoint | 2,016 | 2,016 | 2,100, new |
| Recovery | 10,368 | 10,269, 10,368 | 11,264, new |

No older ceiling has moved. The numbers of the task were 15 KiB, 14,166, 14,598 and 13,869. They are confirmed to within a step of the measurement, and each belongs to its own test case.

**How it is measured.** A child process runs the operation on a thread that has part of its stack taken. A search finds the most that can be taken. The same with an idle
thread is subtracted. Setup happens on another thread, and the child checks that the operations succeeded. A device that does nothing but copy takes 0 to 45 bytes. The search has steps of 16 bytes,
and results move by up to 54 with the start of the stack.

**What these numbers are not.** They are high-water marks of the paths that the tests take, not bounds for all inputs. They contain the simulator's
device and the test's caller, and no VFS, FUSE or block layer. "15 KiB for names" is one operation on a plan that is already open. The commit comes after it. So it is not the depth of a system call on a mount.
The namespace result can lie above 15 KiB because the older one is a difference of two rounded numbers.

**The largest transaction.** The commit test uses 250 images. That is the most that a descriptor holds (`MAX_IMAGES`), so no legal transaction has more. The data test commits 200 blocks
of the 256 that `DATA_CHECK` allows, in four extents of at most 64. It is not the largest case.

**The two arrays overlap.** `Allocator::commit` has a frame of 4,320 bytes and `GroupWriter::stage` one of 4,272. Each has an array of 250 entries of
16 bytes, and the first calls the second. The disassembly shows the calls `Allocator::commit`, `GroupWriter::commit`, `stage`, so
both frames are live at once. Together they are 8.6 of the 9.7 KB. One list that the caller owns would save about 8 KB.

**The recovery has more room under its ceiling**, because its value depends on how the compiler splits the crate. Changes to the lookup that did not touch it moved it up to 11,178. With
one codegen unit it was 9,603 before and after.

**Why the lookup needs less.** The base built the result with its path in two frames at once. Internal searches now keep no path. A public `lookup` still
returns 1,432 to 1,672 bytes by value.

## CPU time and device calls

One core, an in-memory device without a cost, Rust 1.101.0, eight pairs of runs in alternating order with nothing beside them. In each run, 40 rounds, and the fastest counts.
Nanoseconds for one lookup, then the median of the eight ratios and their range.

| Lookup | Base | Now | Now / base | Waiting driver / base |
| --- | ---: | ---: | --- | --- |
| Inode, one pinned leaf | 1,860 | 1,862 | 1.002 (0.996–1.128) | 1.004 (0.998–1.388) |
| Extent, one pinned leaf | 1,929 | 1,922 | 0.996 (0.995–1.128) | 0.996 (0.995–0.997) |
| Inode, four levels at home | 7,844 | 7,869 | 0.997 (0.974–1.029) | 1.003 (0.999–1.035) |
| Inode, eight levels at home | 15,996 | 15,472 | 0.994 (0.967–1.000) | 0.998 (0.955–1.005) |
| Directory, eight levels at home | 15,424 | 15,595 | 0.996 (0.994–1.033) | 0.991 (0.964–1.031) |

All sixteen cases have medians between 0.988 and 1.004. Single pairs went from 0.95 to 1.39, and sometimes the host ran a whole round at half speed. No regression shows above that
noise. The checksum takes most of the 1.9 µs of each block. The test is `timing::cpu`, ignored by default.

**Device calls** are those of the base for every one of the 39,672 lookups: the same addresses in the same order, at most eight visits, no write and no flush. A
completion continues at its block, so nothing is read or checked twice.

**Memory of the waiting driver:** the state is 592 bytes with an alignment of 8, and a test keeps it at 640 or less. A request with a boxed page takes 32, a completion 48. One page for each lookup is
live. The core allocates nothing, and it has no allocator.

## Who owns which memory

The largest, to choose the next reductions.

| Memory | Size | Owner and lifetime | For the next steps |
| --- | ---: | --- | --- |
| `mutate::Workspace`: two paths of 8 blocks, one neighbor, two outputs | 77,824 | The caller, for an operation. Reused | `new` builds it **by value**: up to 19 pages on a stack before they reach the heap, if the compiler does not elide it. A kernel needs initialization in place, and 19 single pages would do |
| `journal::storage::Buffers`: 6 blocks | 24,576 | The caller, for the life of a writer | `default` builds it by value, as above |
| `alloc::Buffers`: summary, bitmap, mask | 12,288 | The caller, for the life of an allocator | As above |
| `Pages` of the pins | At most `R - K` pages for a ring of `R` blocks | The caller. `reserve(count)` may fail and must keep earlier pages | It asks for a total and never gives back. A kernel has to be able to fail here and to shrink |
| `Pages` of a plan | At most 250 | The caller, until the commit | The same trait |
| Array in `Allocator::commit` | 4,000 | Frame, during the whole commit | **First to go**, with the next |
| Array in `GroupWriter::stage` | 4,000 | Frame, before the first write | One list from the caller |
| `Lookup` by value | 1,432 to 1,672 | Frame of each caller | Fill the path of the caller, or keep none |
| `recover_observed`, `scan::classify` | 3,584, 3,072 | Frames, one above the other | Move their tables to `Storage` |
| `Plan`, `Allocator` | 504, 304 | The caller | - |
| `PendingLookup` and its page | 592 and 4,096 | The host, from `start` to the end | - |

`mkfs::group_block` has 4,160 bytes in its frame and is for the formatter. FSCK is offline. Neither has to fit into a kernel thread.

## A compile-only probe with kernel flags

A Linux tree was available, so the real core was compiled with the command line that this tree uses for a Rust module. This is
**not** a build of a module: nothing was linked with the kernel, loaded or run.

| | |
| --- | --- |
| Tree | `v7.4-rc7`, commit `0c2bc7e77f8a46125d6da37a048612fe7dd4be24`, x86-64 `defconfig` with `RUST`, `SAMPLES_RUST` and `SAMPLE_RUST_MINIMAL=m` |
| Tools | rustc 1.101.0, bindgen 0.73.2, clang and lld 18.1.3. The tree asks for rustc 1.85.0, bindgen 0.71.1 and LLVM 17.0.1 at least |
| Built from the tree | Its `core`, bindings and `kernel` crate, and the sample `rust_minimal.o` |
| Core with the flags of the sample, unchanged | **Fails.** The kernel gives edition 2021 to modules, and the core needs 2024: 32 `let` chains and one temporary that lives too long |
| The same with `--edition=2024` | **Compiles**, against the kernel's `core`, without SSE, with the kernel code model, one codegen unit, `-Coverflow-checks=y`, and only the kernel's four unstable features allowed. `-Dwarnings` was off: the kernel wants a comment on each public item |
| [`probe.rs`](../tools/kcore1_probe/probe.rs) | Compiles. Its calls make the compiler produce lookups, a commit, a checkpoint, a recovery and a create |

[`run.py`](../tools/kcore1_probe/run.py) repeats it. It also sums frames along the direct calls:

| Entry | Largest sum of frames | Largest frame in it |
| --- | ---: | ---: |
| Waiting lookup, `start` or `resume` | 2,480 | 480 |
| Lookup, synchronous | 7,760 | 3,552 |
| Checkpoint | 1,360 | 528 |
| Recovery | 6,272 | 4,576 |
| Commit | 9,720 | 4,368 |
| Create of a file, without its commit | **18,384** | 5,280 |

These come from the disassembly. They leave out the calls through `dyn` and the kernel's own functions, and they do not know which path an input can take. So they are neither measured use nor
proved bounds. They do say this: **the kernel thread of x86-64 and AArch64 has 16 KiB, and a create alone may not fit.** The kernel also warns above 2,048 bytes in
one frame (`CONFIG_FRAME_WARN`), and ten frames are larger, three of them the probe's own. The waiting lookup stays below.

**Panics.** Twelve functions that panic are still referenced: index checks, overflow, `unwrap`. The fuzz targets have not reached one with bad input. That is no proof, and a kernel would stop at one.

## Residual dependencies on older formats

Format 2 builds without them. In a copy of the crate, all modules but `format2`, `device` and `checksum` were removed. One name was missing:
`crate::journal::Phase`, a parameter of `BlockDevice::flush_for`. Only the older journal calls that method. With an empty enum in its place, the copy compiled.

So a build for a kernel needs three steps: move `flush_for` into a trait of the older formats or behind a feature that is on by default, gate the older modules in the same way, and build both variants in CI. `Block`, the device
traits and CRC32C stay shared. The userspace build stays as it is.

## Data digests against the kernel source

[Format 1's list](format1.md#data-checksums-in-the-kernel) was compared with `v7.4-rc7`. It holds, with these additions:

- **Buffered and `mmap` writeback.** `folio_clear_dirty_for_io()` write-protects the mappings, and `iomap_writeback_folio()` sets the writeback bit before it calls
  `writeback_range`. So a digest computed in `writeback_range` or later is over stable bytes, **if** `SB_I_STABLE_WRITES` is set. A digest computed before that is not.
  Pages that another device writes to through a pin (`GUP`) do not wait for this bit. That case is open.
- **Direct I/O.** `IOMAP_DIO_BOUNCE` copies user memory for writes. For reads it is needed too: otherwise a program can change the bytes between the transfer and the check, which looks like damage. It also
  sees bytes that were not checked yet.
- **Verification before the bytes are visible.** The earlier review found no precedent for buffered reads through iomap. **There is one:** XFS with block integrity. `fs/xfs/xfs_ioend.c` supplies `submit_read`, verifies in its own
  completion and calls `iomap_finish_ioends()` only then. The digest there comes from the device, and ours from the mapping. A driver has to keep the digests of the extents with the
  read until its completion.
- **A second read path.** A buffered write to a part of a block reads the rest synchronously through `iomap_write_ops::read_folio_range`, not through the read operations. It needs the same check, or
  damaged bytes become dirty and get a new digest.
- **A part of a folio fails.** iomap records the state of each block, so good blocks become up to date and a bad one does not. The driver must call `iomap_finish_folio_read()` for each
  block with its own error. The default completion gives one result to the whole bio.
- **Publication.** The digest belongs to the mapping. It may be committed only after the data has been written and flushed, or together with it under `DATA_CHECK`. The writeback bit has to stay set until the device has
  the bytes, not until the commit. How long a changed block may wait for its transaction is open.

Costs to measure: waits of writers for stable pages, the bounce copy, and the digest in a completion.

## What comes next

Each step is a PR of its own. The order can change when a number says so.

| Step | Contents | It is done when |
| --- | --- | --- |
| **1b. Commit lists** | The two arrays of 4,000 bytes become one list of the caller. No other change of the journal | The commit takes less than 2,048 bytes in this harness, with the same writes, flushes and crash results |
| **1c. Format 2 alone** | A feature for the older formats, on by default. The probe in CI or as a documented manual run | A build without them compiles with the kernel's flags, and the userspace tests are unchanged |
| **1d. Paths and namespace** | No path by value. Large frames of the editor split. Buffers initialized in place | Each chain meets the budget below, and no frame is above 2,048 bytes |
| **1e. Recovery and reclamation** | Their tables go to caller storage. Failure of each reservation is tested | The same, plus a failure at each reservation leaves a state that is known |
| **1f. More reads** | Seeks, scans, summaries and bitmaps return for each read, with this contract | The tests of this page for each of them, and the same traces as before |
| **1g. Preparation** | An operation can wait in the middle of a plan | A plan that waits and is then stale changes nothing. **Decision before it:** one waiting operation for each group, or several |
| **1h. Ordered writes** | Requests for writes and phase-tagged flushes, first beside the synchronous writer | The simulator controls each one. The crash suites run on both and agree. **Only then** a writer switches |
| **1i. Checkpoint and recovery** | The same for these | The same crash suites, with a restart at each step |
| **1j. Digest design** | The answers to the open points above | A written design, checked against the kernel that KERNEL1 will use |

**A provisional budget.** The kernel's stack is 16 KiB. VFS, writeback, reclaim and the block layer below us share it with an adapter. A first target is **4 KiB for each call chain of the core**, about a quarter. Its only basis is that
simple division. A chain that starts in reclaim may have less. The real callers have to be measured in the selected kernel before anyone relies on it. Today the waiting
lookup and the checkpoint meet it, and the namespace, files, orphans, commit and recovery do not.

No kernel module and no bindings belong to KCORE1. They are KERNEL1, after RFC1.

## Open decisions

- **The counter.** Lookups and writers get their numbers from one static 64-bit counter. Its use is relaxed and it does not run out in practice. The alternative is that the host gives the numbers, and then a mistake
  of the host can mix up two lookups.
- **The edition.** Ask for edition 2024 in the kernel's build of this crate, or write the core for 2021.
- **The budget** of 4 KiB, once the callers are measured.
- **The kernel** to build for. `v7.4-rc7` was the newest tag on 2026-12-30. KERNEL1 should name a release.
- **The boundary** between C and Rust stays provisional until RFC1.
