# AFS-KCORE1 — A core for a kernel driver

The same core should serve the simulator, a Linux server in user space, a Linux kernel driver and YARM. It decides which
bytes it needs and what they mean. The host schedules, submits, waits, cancels and stores.

**KCORE1a is the first step.** An exact lookup in a committed tree of format 2 can return to its host for each
device read and go on later. The stacks of the other operations are measured in bytes. **[KCORE1b](#kcore1b-a-commit-without-lists)** takes the lists and the recursive sort out of a commit. **[KCORE1c.1](#kcore1c1-format-2-alone)** removes all formats before format 2. **[KCORE1c.2](#kcore1c2-the-kernels-flags)** compiles what is left with the flags of a Linux kernel. **[KCORE1d](#kcore1d-paths-and-names-in-little-stack)** brings lookups and all operations on names below 4,096 bytes of stack. **KCORE1 stays open.** Nothing here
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
- [KCORE1b: a commit without lists](#kcore1b-a-commit-without-lists)
- [KCORE1c.1: format 2 alone](#kcore1c1-format-2-alone)
- [KCORE1c.2: the kernel's flags](#kcore1c2-the-kernels-flags)
- [KCORE1d: paths and names in little stack](#kcore1d-paths-and-names-in-little-stack)
- [What comes next](#what-comes-next)
- [Decisions of 2026-12-30](#decisions-of-2026-12-30)
- [Corrections after the reviews](#corrections-after-the-reviews)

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
| The next commit moves the root, no checkpoint | **817, pinned. Its home is stale** | 518 | 518, 518 |
| One more commit, of the mapping leaf | 817, pinned | 518, pinned | None |
| Recovered from the device bytes. This replays both transactions into the homes | 817 | 518 | 817, 518, 518 |
| Moved again | 917, pinned | 518 | 518, 518 |
| After a checkpoint | 917 | 518 | 917, 518, 518 |

One of the lookups looks for an inode and two for extents. So 518 is read twice. A recovery leaves no pins: it writes the images of the ring to their homes.

**Changes of the core's interface**, against `3b7ba56`. All are additions but one:

- `format2::tree::resume` is new. It is a pilot and can change.
- The sealed trait `Committed` has a new method `instance`. `View::settled`, the committed state of a view without a plan, is `pub(crate)` and not part
  of the interface.
- `Offline::at` is no longer a `const fn`, because each value gets a number of its own.

The first review changed one signature within the pilot: `Now::new(device, base)` borrows the device for as long as the `Now` lives. It used to copy the
device's answer. See [corrections](#corrections-after-the-reviews).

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
[counter of the program](#decisions-of-2026-12-30). A completion with another ticket comes back unused, also for the same block. It does not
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
- A **stop of the device**, `requires_reopen`, is final and concerns every group on it. A run asks the device before it looks at a page that has arrived, and before it copies a pin or
  requests a block. It ends as `Stopped`, also when everything is in memory, and a page that has arrived is not looked at. So its bytes
  never count as damage of the group.
- A **stop of the writer** after a failed write or flush does the same for the lookups of its group.
- **Damaged metadata** only stops the changes. The group takes no more commits or checkpoints, and lookups that do not meet the damage go on. The public
  `GroupWriter::is_stopped` is true in both cases and does not tell them apart.
- `Now` borrows the writer and the device and copies no answer. A host can keep one and still learn of a failure on a shared device. With exclusive access to
  the device, Rust makes it drop the `Now` before the next read.

**The order of the checks** is not the same for the two entries:

- **`resume`**, which delivers a completion: ticket, read error, instance, stop, sequence, block and length, contents. So a read error is never bad metadata, and only
  damage in a block of the current state stops the group.
- **`start`**, which has no ticket and no read: instance, sequence, stop. An old sequence and a failed device at once give `Stale`.

After that, both ask for a stop again before each pin and each request. `health::a_failed_device_keeps_the_order_of_the_checks` verifies both orders.

**Pages.** The page is a value of the host's type that moves: `&mut Block`, a box, or a handle of a kernel page. The request
owns it while the backend can touch it. Nobody else can use it before. The core never holds it while the host runs. The crate documentation
has five programs that the compiler has to refuse: two completions, reuse in flight, a write after the completion, a copy of a waiting lookup, and a `Now` kept
across a read of a device that the host has to itself.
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
| C. A shared device fails before the start, during a read or inside a run. The host has kept its `Now`, or has a new one. Good and damaged bytes | `health::a_failure_after_the_read_is_seen_at_the_delivery`, `health::a_failure_before_the_start_is_seen`, `health::a_failure_in_the_middle_of_a_run_is_seen` |
| C. A failed device and a foreign ticket, an old state, a read error or a wrong block at once | `health::a_failed_device_keeps_the_order_of_the_checks` |
| C. Commit, recovery, identical image while a read waits | `schedule::a_lookup_belongs_to_one_state_of_one_writer` |
| C. Checkpoint while a read waits | `schedule::a_checkpoint_does_not_disturb_a_lookup` |
| C. Cancellation and reuse of the page | `schedule::a_page_stays_with_the_backend_after_a_cancellation` |
| C. 256 random schedules with real commits and checkpoints, and a shutdown with a bound | `schedule::random_schedules` |
| D. Damage of a committed tree against a mistake of a plan | `schedule::damage_stops_writers_and_not_readers`, `schedule::plans_and_admissions_have_no_waiting_lookups`, and all fixtures of [`format2_trees::walk`](../platform/simulator/tests/format2_trees/walk.rs), which now ask both drivers |
| Hostile blocks | The fuzz target [`format2_tree_walk`](../fuzz/fuzz_targets/format2_tree_walk.rs) compares both drivers |

**The reference is independent of the change.** [`lookups.txt`](../platform/simulator/tests/format2_resume/lookups.txt) has the results of 39,672 lookups,
saved with the unchanged core of `3b7ba56`: a line with sums for each tree, and a hash over every detail. A second model in the tests reads
the raw bytes, searches from one end to the other and uses no code of the walk.

**The random schedules** have up to six lookups that wait, and 160 steps each. The test keeps its own list of pins: a commit adds to it and a checkpoint
empties it. With the raw blocks it says for each run which home comes next. Requests that are already out stay as they are. Each number is a separate count of one run of all 256:

| Counted | |
| --- | ---: |
| Lookups that started | 10,460 |
| They ended at once, without a read | 888 |
| ... with a result after at least one read | 5,724 |
| ... stale after a commit | 2,292 |
| ... cancelled or dropped | 1,556 |
| Commits. Those with new versions of tree blocks | 756. 368 |
| Checkpoints, all with work. Tree blocks that they wrote | 432. 4,168 |
| Checkpoints while a current lookup waited: its read was not served yet, or was | 160, 196 |
| Lookups that waited so and then found their answer, in the same order | 184, 240 |
| Steps after which two or more lookups waited, and schedules with such a step | 30,960, 256 |
| Lookups that the shutdown finished or cancelled | 1,100 |
| Pages of cancelled lookups that the shutdown got back at the end | 128 |

The test asserts one end for each lookup, and a minimum for each kind of event. These values are of one run and are no limits.

**Sensitivity.** Each change was made in a copy, which then ran `format2_resume` and `format2_trees`. The unchanged copy passed all 116 tests that were selected.
All 18 changes of the core and the 4 of the random schedules were noticed.

| Change | Noticed by |
| --- | --- |
| Prefer a stale home to a pin | `moving::a_moved_root…`, `reference::…`, `pins::every_kind_of_block_prefers_its_pin` and 28 more |
| Accept any ticket. Number requests without the lookup | `a_completion_of_another_lookup_is_refused`, `a_page_stays_with_the_backend…`, `random_schedules` |
| Accept a wrong block. Accept a short read | `a_wrong_or_short_reply_gives_no_metadata` |
| Drop the inherited upper bound | `reference::…`, `walk::reference_a_inherited_interval`, `pins::a_bad_pin_does_not_expose_its_home` |
| Ignore the instance. Ignore the sequence. Judge before both | `a_lookup_belongs_to_one_state_of_one_writer` |
| Ignore a stop at a completion, or everywhere | `a_stop_is_seen_at_every_step`, `health::…` |
| Copy the device's answer into `Now`, as before the review | All four of `health::…` |
| Ask the device only at a completion | `health::a_failure_before_the_start_is_seen`, `health::a_failure_in_the_middle_of_a_run_is_seen`, `a_stop_is_seen_at_every_step` |
| In the test: no checkpoint, or the guard of the first version. A checkpoint that does nothing. A list of pins that a checkpoint does not empty | `random_schedules` |
| Take a read error for damage | `each_read_fails_once` |
| Damage does not stop the group | `damage_stops_writers_and_not_readers`, `reference::…` |
| Start again from the root at each completion | 15 tests |
| Forget a cancellation | `a_page_stays_with_the_backend_after_a_cancellation` |
| A wrong level in a claim | 13 tests |

## Stack

This is the record of KCORE1a. [KCORE1b](#results) has newer numbers for commits and lookups, and [KCORE1d](#results-1) for lookups and names.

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
| Commit with 250 images | 9,792, 9,693 | 9,747, 9,648 | 9,860, new |
| Commit with 200 blocks of data | 9,792, 9,738 | 9,747, 9,693 | 9,860, new |
| Checkpoint | 2,016 | 1,728, 2,016 | 2,100, new |
| Recovery | 10,368 | 10,368, 8,829 | 11,264, new |

No older ceiling has moved. The numbers of the task were 15 KiB, 14,166, 14,598 and 13,869. They are confirmed to within a step of the measurement, and each belongs to its own test case.

**How it is measured.** A child process runs the operation on a thread that has part of its stack taken. A search finds the most that can be taken. The same with an idle
thread is subtracted. Setup happens on another thread, and the child checks that the operations succeeded. A device that does nothing but copy takes 0 to 45 bytes. The search has steps of 16 bytes,
and results move by up to 54 with the start of the stack.

**What these numbers are not.** They are high-water marks of the paths that the tests take, not bounds for all inputs. They contain the simulator's
device and the test's caller, and no VFS, FUSE or block layer. "15 KiB for names" is one operation on a plan that is already open. The commit comes after it. So it is not the depth of a system call on a mount.
The namespace result can lie above 15 KiB because the older one is a difference of two rounded numbers.

**The largest transaction.** The commit test uses 250 images. That is the most that a descriptor holds (`MAX_IMAGES`), so no legal transaction has more. The data test commits 200 blocks
in 50 runs of 4, in both orders. That is neither the most data nor the most images. The recovery test has two more: the transaction of 250 images, and one with the 256 blocks
of data that `DATA_CHECK` allows, in 4 runs of 64.

**The two arrays overlap.** `Allocator::commit` has a frame of 4,320 bytes and `GroupWriter::stage` one of 4,272. Each has an array of 250 entries of
16 bytes, and the first calls the second. The disassembly shows the calls `Allocator::commit`, `GroupWriter::commit`, `stage`, so
both frames are live at once. Together they are 8.6 of the 9.7 KB. KCORE1b removed both.

**The recovery has more room under its ceiling**, because its value depends on how the compiler splits the crate. It is generic and so compiled into the test program. New tests
alone moved it from 10,368 to 8,829 with 1.101, and changes to the lookup up to 11,178. With
one codegen unit it was 9,603 before and after.

**Why the lookup needs less.** The base built the result with its path in two frames at once. Internal searches now keep no path. A public `lookup` still
returns 1,432 to 1,672 bytes by value.

**Three kinds of numbers.** This section has high-water marks of real runs. The [probe](#a-compile-only-probe-with-kernel-flags) has sums over machine code, which are estimates. There is
no proved bound for any operation.

## CPU time and device calls

One core, an in-memory device without a cost, Rust 1.101.0, eight pairs of runs in alternating order with nothing beside them. In each run, 40 rounds, and the fastest counts.
The clock is monotonic, so this is elapsed time and not CPU time, whatever the title says.
Nanoseconds for one lookup, then the median of the eight ratios and their range.

| Lookup | Base | Now | Now / base | Waiting driver / base |
| --- | ---: | ---: | --- | --- |
| Inode, one pinned leaf | 1,860 | 1,862 | 1.002 (0.996–1.128) | 1.004 (0.998–1.388) |
| Extent, one pinned leaf | 1,929 | 1,922 | 0.996 (0.995–1.128) | 0.996 (0.995–0.997) |
| Inode, four levels at home | 7,844 | 7,869 | 0.997 (0.974–1.029) | 1.003 (0.999–1.035) |
| Inode, eight levels at home | 15,996 | 15,472 | 0.994 (0.967–1.000) | 0.998 (0.955–1.005) |
| Directory, eight levels at home | 15,424 | 15,595 | 0.996 (0.994–1.033) | 0.991 (0.964–1.031) |

All sixteen cases have medians between 0.988 and 1.004. Single pairs went from 0.95 to 1.39, and sometimes the host ran a whole round at half speed. No regression shows above that
noise. These runs were made before the lookup asked the device at each step. Eight more pairs compared the code before and after that change: medians from 0.992 to
1.019 for all 32 cases, and single pairs from 0.53 to 1.83 on a noisier host. The checksum takes most of the 1.9 µs of each block. The test is `timing::cpu`, ignored by default.

**Device calls** are those of the base for every one of the 39,672 lookups: the same addresses in the same order, at most eight visits, no write and no flush. A
completion continues at its block, so nothing is read or checked twice.

**Memory of the waiting driver:** the state is 592 bytes with an alignment of 8, and a test keeps it at 640 or less. A request with a boxed page takes 32, a completion 48. One page for each lookup is
live. The core allocates nothing, and it has no allocator.

## Who owns which memory

The largest, to choose the next reductions. This is the state of KCORE1a and KCORE1b. [KCORE1d](#who-owns-what) has the working memory of today.

| Memory | Size | Owner and lifetime | For the next steps |
| --- | ---: | --- | --- |
| `mutate::Workspace`: two paths of 8 blocks, one neighbor, two outputs | 77,824 | The caller, for an operation. Reused | `new` builds it **by value**: up to 19 pages on a stack before they reach the heap, if the compiler does not elide it. A kernel needs initialization in place, and 19 single pages would do |
| `journal::storage::Buffers`: 6 blocks | 24,576 | The caller, for the life of a writer | `default` builds it by value, as above |
| `alloc::Buffers`: summary, bitmap, mask | 12,288 | The caller, for the life of an allocator | As above |
| `Pages` of the pins | At most `R - K` pages for a ring of `R` blocks | The caller. `reserve(count)` may fail and must keep earlier pages | It asks for a total and never gives back. A kernel has to be able to fail here and to shrink |
| `Pages` of a plan | At most 250 | The caller, until the commit | The same trait |
| Array in `Allocator::commit` | 4,000 | Frame, during the whole commit | **Gone** since [KCORE1b](#the-order-in-one-byte-for-each-image). The order is in the mask page of `alloc::Buffers` |
| Array in `GroupWriter::stage` | 4,000 | Frame, before the first write | **Gone** |
| `Lookup` by value | 1,432 to 1,672 | Frame of each caller | Fill the path of the caller, or keep none |
| `recover_observed`, `scan::classify` | 3,584, 3,072 | Frames, one above the other | Move their tables to `Storage` |
| `Plan`, `Allocator` | 504, 304 | The caller | - |
| `PendingLookup` and its page | 592 and 4,096 | The host, from `start` to the end | - |

`mkfs::group_block` has 4,160 bytes in its frame and is for the formatter. FSCK is offline. Neither has to fit into a kernel thread.

## A compile-only probe with kernel flags

A Linux tree was available, so the real core was compiled with the command line that this tree uses for a Rust module. This is
**not** a build of a module: nothing was linked with the kernel, loaded or run. This section is the record of KCORE1a. [KCORE1c.2](#kcore1c2-the-kernels-flags) has the newest numbers and all commands.

| | |
| --- | --- |
| Tree | `v7.4-rc7`, commit `0c2bc7e77f8a46125d6da37a048612fe7dd4be24`, x86-64 `defconfig` with `RUST`, `SAMPLES_RUST` and `SAMPLE_RUST_MINIMAL=m` |
| Tools | rustc 1.101.0, bindgen 0.73.2, clang and lld 18.1.3. The tree asks for rustc 1.85.0, bindgen 0.71.1 and LLVM 17.0.1 at least |
| Built from the tree | Its `core`, bindings and `kernel` crate, and the sample `rust_minimal.o` |
| Core with the flags of the sample, unchanged | **Fails.** The kernel gives edition 2021 to modules, and the core needs 2024: 32 `let` chains and one temporary that lives too long |
| The same with `--edition=2024` | **Compiles**, against the kernel's `core`, without SSE, with the kernel code model, one codegen unit, `-Coverflow-checks=y`, and only the kernel's four unstable features allowed. `-Dwarnings` was off: the kernel wants a comment on each public item |
| [`probe.rs`](../tools/kcore1_probe/probe.rs) | Compiles. Its calls make the compiler produce lookups, a commit, a checkpoint, a recovery and a create |

```sh
# In the kernel tree, with its .config: make LLVM=1 samples/rust/rust_minimal.o
RUSTUP_TOOLCHAIN=1.101.0 python3 -I tools/kcore1_probe/run.py LINUX_TREE OUT_DIR   # A new or empty directory
python3 -I tools/kcore1_probe/test_run.py   # The analysis alone, without a tree
```

[`run.py`](../tools/kcore1_probe/run.py) repeats all of it. It also follows the machine code of each probe and adds up what is on the stack at each call. **Every sum here is partial.** It is at
least this much on the edges that the script can follow, if an input can take that path. It is no upper bound and no measured use.

| Entry | Sum on the known edges | Largest frame in it | Not known below it, besides `memcpy`, `memset`, `bcmp` and panics |
| --- | ---: | ---: | --- |
| Waiting lookup, `start` or `resume` | 2,416 | 464 | Calls through `dyn` in 4 functions, a jump in 1 |
| Lookup, synchronous | 8,120. Without a plan 7,760 | 3,552 | `dyn` in 9, recursion |
| Checkpoint | 1,384 | 528 | `dyn` in 3 |
| Recovery | 6,256 | 4,592 | `dyn` in 7 |
| Commit | 9,720. See the sort below | 4,368 | `dyn` in 8, recursion |
| Create of a file, without its commit | **18,744**. With recursion about 20,920 | 5,280 | `dyn` in 23, recursion |

The deepest paths:

- **Waiting lookup:** probe 448, `run` 432, `check` 224, `check_body` 352, `InodeRecord::decode` 464, `check_type` 176, `item` 224, `read` 48, `read_payload` 48.
- **Create:** probe 4,848, `Editor::create` 5,280, `live_directory` 2,272, `lookup` 3,552, `exact` 400, `load` 496, `source` 544, `named` 736, `View::anchor` 208, `Anchor::decode` 208, `envelope::check` 112, `checksum` 64,
  `update` 24.
- **Commit:** probe 4,368, with `Allocator::commit` inside it, `GroupWriter::commit` 416, `stage` 4,288, `Descriptor::encode` 176, `decode` 272, `check` 112, `checksum` 64, `update` 24.
- **Recovery:** probe 4,592, of which 4,560 are in use at the call, `check_metadata_image` 384, `check_body` 352, then as for the waiting lookup.
- **Checkpoint:** probe 304, `install` 528, `reseal` 128, `Summary::decode` 224, `check` 112, `checksum` 64, `update` 24.

**What the unknown edges are.** The targets of `dyn` calls in the core itself, `Committed`, `Staged` and `Health`, take at most 48 bytes each. The others are the host's: its pages and its device. Their stack belongs to an adapter and is
not in any sum. The probe's `Dev` is a stub. The panics end in the kernel's `core`, and nothing comes back from them.

**The core has two recursions that nobody had recorded:**

- **A failed check under a plan.** `tree::source` looks at the same place in the committed tree again, through `named`, `exact` and `load`, which can call `source`. The second view is quiet, and there `source` returns at once. So a path goes
  around at most once more. With each function twice the sum is 20,920. Without a plan `source` returns the first time, so the plain lookup has at most the 7,760 on known edges.
- **The sort in `Allocator::commit`.** `sort_unstable_by_key` calls its `quicksort`, with 864 bytes a level. The library of 1.101.0 allows `2 * log2(n)` levels before it changes to heapsort. That is 14 for 250 images, so 15 frames and about
  17,400 bytes with the commit's own. The measured commit does not show it, since six levels still take less than the path through `stage`. No input is known that goes deep, but nothing in the core rules it out.
  [KCORE1b](#kcore1b-a-commit-without-lists) replaced it.

They say this much: **the kernel thread of x86-64 and AArch64 has 16 KiB, and a create alone may not fit.** The kernel also warns above 2,048 bytes in
one frame (`CONFIG_FRAME_WARN`), and ten frames are larger, three of them the probe's own. No frame of the waiting lookup is.

**How the script reads the code.** It uses the relocations that belong to a `call` or a jump, and finds the target by section, addend and the symbols of that object. An address that is only loaded is not a call. It follows
every path through a function with the depth of the stack. A jump to another function gives the frame back first. Indirect calls, recursion, undefined functions and changes of the stack pointer that it does not understand are
reported at every caller, and the result says `PARTIAL`.

The code after a call counts only if the callee can return. The script begins with no function that returns and repeats until no answer changes. Each round uses the answers of the round before, so
the order of functions and branches has no effect. A cycle without a base case never returns. A function with an end that the script does not understand may return.

[Nineteen tests](../tools/kcore1_probe/test_run.py) with small objects run in CI. Each of fifteen mistakes put into the script made at least one of them fail.

**Panics.** Twelve functions that panic are still referenced: index checks, overflow, `unwrap`. The fuzz targets have not reached one with bad input. That is no proof, and a kernel would stop at one.

## Residual dependencies on older formats

Format 2 builds without them. In a copy of the crate, all modules but `format2`, `device` and `checksum` were removed. One name was missing:
`crate::journal::Phase`, a parameter of `BlockDevice::flush_for`. Only the older journal calls that method. With an empty enum in its place, the copy compiled.

**Superseded on 2026-12-30.** This page then proposed a Cargo feature for the older formats, on by default, and a build of both variants in CI. The owner
decided to [retire those formats](format1.md#o6-legacy-cutover) instead. [KCORE1c.1](#kcore1c1-format-2-alone) removed them together with `flush_for`, so this dependency is gone.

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

## KCORE1b: a commit without lists

**Base:** `c22c19e`, the merge of PR #61, with nothing in between. A commit made two lists of 250 entries on the stack, sorted the first with a recursive
quicksort, and checked its images below both. It took 9,792 bytes. **It takes at most 1,971 now**, and writes the same bytes to the same addresses in the
same order. No public interface, no format and no memory of a caller has changed.

### The order in one byte for each image

A plan keeps its images in slots, in the order in which they were staged. [`by_home`](../core/src/format2/journal/images.rs) writes the slot numbers in
ascending home order into the first bytes of the allocator's mask page, `alloc::Buffers::mask`. Slots stay where they are, and so does everything that uses their numbers: homes, pages, the released extents.

- **Capacity.** At most 250 images fit into a transaction, so a slot fits into a byte. The compiler checks that, and `by_home` refuses more homes than a transaction or its output has room for.
- **Sort.** Heapsort in a loop, with a few integers of its own and at most `2 n (log2 n + 1)` comparisons for any input. The most in 7,000 lists was 3,363 for 250 images.
  Equal homes would go by slot. A plan has none, and the last check of the descriptor refuses them as before.
- **The writer** reads images through a small private trait. [`GroupWriter::commit`](../core/src/format2/journal/writer.rs) passes the list of its caller, whose order stays. The allocator passes homes, order and pages. Both then run the same code.
- **The descriptor** is encoded into its output page from the records that the pins just got. The public `Descriptor::encode` calls the same code with a slice, so the rules exist once.

**Lifetimes of the borrowed page:**

| When | Who uses the mask page |
| --- | --- |
| Begin, allocations and releases of any plan | Each use fills it before it reads it |
| `check_backing`, at the start of a commit | One bit for each new block. Its last pass is over before the seal |
| `seal` | Not used. It clears released bits in the images of the plan and restamps them |
| `by_home`, after the seal | Writes the order. It borrows the page until the writer returns |
| The writer | Reads the order. It has pages of its own for the descriptor and the data |
| After it, also after `CheckpointRequired` | Free again. Another plan can use it |

So **every call of `commit` makes the order again**, also for a plan that is already sealed. Its images cannot change any more, but the page can. The seal happens once, and so do the releases: a sealed plan skips it.

#### Calls for pages

A commit asks the store of the plan for each page more than once. For an image at the first attempt that is **5 + w** calls of `page`: one to find its mappings, `w` for the check that no new block has two names, and one each for its presence, the check of the writer, the pin and the write.
`w` is 0 for an image that names no new or converted block. For the others it is the number of windows of 32,768 such blocks. On a plan that is sealed the first two are over, so it is 4. The seal calls `page_mut`. The writer's own store has counters of its own.

| [Attempt](../platform/simulator/tests/format2_commits/costs.rs) | Bitmap block | Mapping leaf with 200 new blocks | `page_mut` of the writer |
| --- | ---: | ---: | ---: |
| The first one, it succeeds, three modes | 5 | 6 | 2 |
| The first one, refused with `CheckpointRequired` | 3 | 4 | 0 |
| The second one, refused again | 2 | 2 | 0 |
| After a checkpoint, it succeeds | 4 | 4 | 2 |

**What if the answers differ?** `Pages` now says that `page` gives the same bytes until `page_mut`, and the commit holds a shared reference to the store in all that time. The code handles one break of this rule, a page that is gone, which is `None`.
It does not notice a store that gives other bytes, so it promises nothing for one.

- **Gone before the first write:** a refusal. No operation was issued and nothing is pinned, and the same plan can be committed again when the page is back. If the seal was over, the plan stays sealed: it can be committed or dropped, not edited.
- **Gone when the image is to be written:** the descriptor is out by then, and maybe some images. The error is `WriteError::Structure` at `Step::Commit`, which is no damage on the device. The writer stops, and nothing is pinned. The next recovery decides. It is never a clean refusal.

### The checks below the lists

Without the lists a commit still took 3,114 bytes, most of them for the checks of an inode leaf. A decoded record of 256 bytes was on the stack three times, and the compiler had put the steps of a commit into one frame.

- The fields of a record are checked, then its type, then its fork, one after the other. The copy of the record is gone when the items of the fork are read. The order of all checks and each error are the same.
- The steps of a commit are functions that the compiler may not merge, so only one of them is on the stack at a time.
- In the writer, the items of an image are read right after its check, and the same check of the same bytes does not run a second time. The allocator's own check, before the seal, is still there. That check of
  the writer is where most of the time went that a commit saves.

### Results

Release build, the [harness above](#stack), on one machine. Bytes with Rust 1.97, then 1.101.

| Operation | `c22c19e` | Now | Ceiling |
| --- | ---: | ---: | ---: |
| Commit, 250 images | 9,792, 9,648 | **1,728, 1,728** | 1,880, was 9,860 |
| Commit, 200 blocks in 50 runs of 4 | 9,792, 9,693 | **1,782, 1,728** | 1,880, was 9,860 |
| Commit, 250 images that are not in order, three orders | 9,792, 9,648 | 1,728, 1,728 | 1,880, new |
| Commit, 256 blocks in 4 runs with `DATA_CHECK` | 9,792, 9,648 | 1,782, 1,683 | 1,880, new |
| Commit, [extents in the inode leaf](#extents-in-the-inode-leaf), three modes | 9,792, 9,693 | **1,971, 1,827** | 2,040, new, this row alone |
| Lookup, synchronous | 3,843, 3,699 | 3,456, 3,312 | 3,550, was 3,920 |
| Lookup that returns for each read | 1,971 | 1,584 | 1,680, was 2,048 |
| Checkpoint | 2,061, 2,016 | 2,016 | 2,100 |
| Recovery | 10,368, 8,829 | 9,891, 8,586. 9,837 with 1.97 after the last tests were added | 11,264 |
| Namespace | 15,552 | 15,165, 14,976 | 15,840 |
| Files | 13,446 | 13,446, 13,581 | 14,224 |
| Orphans | 14,355 | 13,968, 13,770 | 14,656 |
| Check and summary repair | 13,824 | 13,590, 13,626 | 13,952 |
| Making the three kinds of buffers, apart from any commit | 243, 234 | 243, 234 | 340, new |

These are marks of real runs and no bounds, as [before](#stack). For the last four base values only 1.97 was run again. An unoptimized build still copies whole buffers: 196,740 bytes for the last row. That is as before, and no commit does it.

#### Extents in the inode leaf

A review found that no other commit in this table decodes a mapping item inside an inode record. Their inode leaves have records without any, and their file data has a mapping leaf.
So the last row has a [fixture of its own](../platform/simulator/tests/format2_resume/inline.rs). One leaf of the plan holds a regular file with two written extents of two blocks, a long symlink with one, and a short symlink whose target is in the record. All five blocks are new.
It commits them in the two-flush order without and with digests, and with `DATA_CHECK`. The three modes take the same.

- **With Rust 1.97 it takes more than the 1,880 bytes of the others.** This is the deepest path in the build. Its parts on known edges are `Allocator::commit` 128, `finish_plan` 240, `name_once` 336, `check_mappings_of` 256, `check_mappings` 304, `check_records` 240, `DataFork::check` 160,
  `InlineItems::parse` 176 and `read_payload` 40, together 1,880. The mark also has the closure of the test and the search step of the harness.
- **It is the items and not the layout of the build.** With the test helpers as they were before, and with each mode alone, the result is the same. The same plan without an inline item, or with the file's mapping in a tree, takes 1,728 with both compilers.
- **So this row has a ceiling of its own**, 2,040. The ceilings of the other rows stay. It is below the 2,048 that KCORE1b asks for, by 77 bytes at the mark, and no proof of a bound.
- **What was measured is checked after it, on another stack:** the pinned leaf has the sequence of this commit, the four fork formats and the bytes of each item and digest are as planned, the new data and the traffic are right, and a recovery from the device alone finds the same.
  A file with an empty fork or with a tree of its own fails this check. One wrong bit in any of the five blocks is refused in both modes with digests.

**With the kernel's flags**, on the same tree and compiler as the [probe](#a-compile-only-probe-with-kernel-flags):

| | `c22c19e` | Now |
| --- | ---: | ---: |
| Commit, sum on known edges | 9,720, partial | 1,984, partial |
| Largest frame in it | 4,368 | 416 |
| Recursion in it | The sort | None. No sort of the library is left in the object |
| Not known below it | `dyn` in 8 functions, `memcpy`, `memset`, panics | `dyn` in 9, the same and `bcmp` |
| Waiting lookup, sum | 2,416 | 1,808 |
| Recovery, sum | 6,256 | 5,096 |
| Lookup, checkpoint, create | 8,120, 1,384, 18,744 | The same |
| Frames above 2,048 bytes | 10 | 8. `stage` and the commit are gone |
| Cycles in the whole object | 4 | 2: the pair in a failed check under a plan, and four functions for inodes |

The path of the 1,984, with the bytes in use when each function calls the next one: probe 224, `commit_finished` 416, `check_items` 224, `NewItems::check` 208, `check_metadata_image` 256, `check_records` 288, `DataFork::check` **96**, `parse` 176, `read` 48. Then the whole frame of `read_payload`, 48.
All are plain calls, so nothing is taken off for a jump. `DataFork::check` has a largest frame of 112. That is at its other call, of `InlineItems::read`, which passes two arguments on the stack. An earlier version of this page listed the 112, and its list then made 2,000. The sum was right.

**Elapsed time** of a commit in a small benchmark, against a device that costs nothing. It is time by a monotonic clock, not CPU time. A sample is the shortest of 40 rounds, and there are ten pairs of samples in alternating order, Rust 1.97, nothing beside them. The table has the medians in µs and the median of the ratios.
The clock also runs over one lookup of an environment variable in each round, on both sides.

| Images | `c22c19e` | Now | Ratio |
| ---: | ---: | ---: | ---: |
| 3 | 18.0 | 15.3 | 0.85 |
| 22 | 135.4 | 109.6 | 0.81 |
| 250, in order | 1,555.9 | 1,240.8 | 0.80 |
| 250, shuffled | 1,549.3 | 1,242.6 | 0.80 |

| Other costs | Before | Now |
| --- | --- | --- |
| Writes and flushes, metadata alone | 1 for each image and 1, one flush | The same |
| Calls of `Pages::page`, `page_mut` of the plan, metadata alone, at the first attempt | 2 for each image, 1 | 5 for each image, 1. [Other cases](#calls-for-pages) |
| Allocations in the core | None | None. It has no allocator |
| Memory of the caller | - | The same. Up to 250 of the 4,096 bytes of a page that was there |
| Stack | 8,000 bytes for two lists | None for lists |

### Tests

The answers come from the code before the change. The [tests](../platform/simulator/tests/format2_commits.rs) were written and committed first (`4983b1a`), with the core unchanged. That run wrote [18 files](../platform/simulator/tests/format2_commits/main),
with one line for each result: the value or typed error, hashes of the operations and of all bytes written, also of those overwritten later, the state of writer, ledger and pins, and what a recovery makes of the bytes.
The candidate is compared with these files and cannot write them in a normal run. In addition, 232 MB of full operations and bytes of both sides were compared once and are equal. That copy is not in the repository.

A second check does not depend on any run: `Follower` computes from the format where each block of a commit goes and what its descriptor says, with its own CRC32C.

| Requirement | Test |
| --- | --- |
| Every count from 1 to 250 in seven orders and four kinds of addresses, exact permutation, dirty output, limits, comparisons | Unit tests of [`images.rs`](../core/src/format2/journal/images.rs). The reference counts smaller homes and sorts nothing |
| Direct transactions keep their order: 1, 2, 3, 17, 249 and 250 images, five orders, three modes. High addresses | [`direct`](../platform/simulator/tests/format2_commits/direct.rs) `the_order_of_the_caller_stays`, `homes_above_four_billion_blocks` |
| Ring wrap, later pins, a long transaction before a short one, padding | `around_the_ring`, `a_long_plan_and_then_short_ones` |
| Plans go out in home order, entry by entry against ring, home, checksum and pin | [`plans`](../platform/simulator/tests/format2_commits/plans.rs) `a_plan_goes_out_in_home_order` |
| Bitmap images changed by the seal in the last slots, a sealed retry behind a checkpoint, another plan in between, releases once | `a_sealed_plan_waits_for_a_checkpoint`, `a_plan_that_waited_counts_its_releases_once` |
| 200 blocks in 50 runs, 256 in 4 runs, 257 refused, a wait for `DataCount` | `plans_with_data` |
| Refusals write nothing: counts, duplicates, bad images and data, freed and held blocks, limits, missing pages, a stopped device | [`refusals`](../platform/simulator/tests/format2_commits/refusals.rs) |
| A store that loses a page between two looks: 20 refusals before the first write, 5 uncertain commits behind it | `a_page_goes_away_between_two_looks`. It has no counterpart in the old code |
| Each device operation fails before and after its effect, as an I/O error and as a power cut | [`crash`](../platform/simulator/tests/format2_commits/crash.rs), every operation of representative commits |
| Power fails at each flush | `power_fails_at_every_flush`. Survivors of whole blocks are exhaustive for the two-flush order. Torn blocks and part of the `DATA_CHECK` cases are samples |
| Real names and a clean check by format 2's FSCK | `names_and_a_clean_check` |
| Page accesses and device calls, a seal that happens once | [`costs`](../platform/simulator/tests/format2_commits/costs.rs) |
| Extents in an inode leaf | [`inline`](../platform/simulator/tests/format2_resume/inline.rs) |

**Can a seal add an image?** The task assumed so. In the present code it cannot: only a release adds to the table of released extents, and it stages the bitmap block at once. The seal changes the bytes of such images and of the anchor.
The order is still made after it, from the complete plan.

**Sensitivity.** Sixteen mistakes, one at a time, against these tests and an unchanged control that passed. Fifteen made at least one test fail: two slots swapped, the page of another slot, the last image left out, an order kept from before the checkpoint, a direct
transaction sorted, padding kept, a pin published before the flush, releases counted twice, no supersede, a clean refusal after writes, no sort, only the low 32 bits of a home, entries of older pins, a wrong checksum, new data not matched. **The first run missed one:**
releases counted twice. The test read a counter that does not reach the anchor, and a new test now does. **One stayed unseen in that run:** a second
seal in the attempt after a refusal. This page then said that it changes nothing. That holds for the bytes, but a seal also asks for its pages again and counts as an edit in the version of the plan.

**Added after a review:** `a_sealed_plan_waits_for_a_checkpoint` compares the version of the sealed plan before and after the second refusal, and `a_seal_happens_once` counts the calls of `page_mut`. The fixture has two bitmap blocks and the anchor to change, so the first attempt makes 3, and all later ones 0.
The unchanged core makes the same 3 and 0. Three mistakes, with a control that passed:

| Mistake | Tests that fail |
| --- | ---: |
| Check the backing and seal again in each later attempt. This is the one that was missed | 3 |
| Only seal again in each later attempt | 2 |
| Seal twice in the first attempt. The first run did not have it | 2 |

**Not covered.** The device tests are in memory, and no kernel ran this code. A bound for the stack does not exist. The `DATA_CHECK` survivors are samples, as the baseline's are. The stack ceilings hold for x86-64 release builds. The AArch64 and RISC-V jobs
run the same tests with debug assertions, where the limit is 128 KiB.

## KCORE1c.1: format 2 alone

**The formats before format 2 are out of the source.** That is header versions 0 and 1, journal versions 1 to 4 and catalog versions 1 to 4, with their engine, commands, mount,
experiments, fuzz targets and CI jobs. The owner [decided](format1.md#o6-legacy-cutover) this on 2026-12-30, because AstraFS is experimental and nobody relies on
such an image. There is no compatibility crate, feature, conversion or read-only mount. **Format 2 did not change:** header version 2, journal version 5, features, limits, two flushes by default, integrity
off by default. It stays experimental, unfrozen and an explicit choice.

### The last revision with the older formats

`f8af307d37038dbf377583c4e2ee0487c0fe2b6a`, [the merge of PR #62](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). It has no tag: the push of an annotated `legacy-formats-final` was refused with HTTP 403, so the
full SHA is the reference. To build its tools, which are also the reference v3 of [timed comparisons](format2-mount.md#the-reference-v3):

```sh
git worktree add --detach DIR f8af307d37038dbf377583c4e2ee0487c0fe2b6a
cd DIR
cargo build --locked --release --workspace --bins      # astrafs, astrafs-linux, astrafs-mkfs, astrafs-fsck
```

It was built here with Rust 1.97.0 and its own `Cargo.lock`, whose contents are those of today. CI builds with the stable toolchain, 1.101.0 at the time.

### What went and what covers it now

Rust lines, with tests: core 43,870 to 35,239, simulator 66,388 to 59,601, Linux 40,031 to 26,775, fuzzing 4,957 to 4,123.

| Removed | What it tested | On format 2 |
| --- | --- | --- |
| Core: `allocator`, `btree`, `metadata`, their models, `v0` (35 tests), unit tests of the tree (2) | Structures in memory and the older header | [Trees and allocator](format2-trees.md#tests), [names](format2-namespace.md#tests), [files](format2-mappings.md), and [header copies](../core/tests/format2/header.rs), each against a model or an independent reader |
| Simulator: `journal`, `journal_crash`, `recovery`, `crash`, `header_repair`, `metadata`, `allocator` (47 tests) | Commit, replay and crashes of the redo journal | [Journal 5 and recovery](format2-journal.md), the [crash matrix](format2-crash.md). Header repair does not exist for format 2 and is an [open entry](TODO.md) |
| Simulator: `files`, `paged` with incremental, groups, repair and PERF2 (about 70 tests) | File operations, catalogs, several groups | [Files](format2-mappings.md), [orphans](format2-orphans.md), [groups in the crash suite](format2-crash.md) and [FSCK](format2-fsck.md). Catalogs have no counterpart |
| Five tests of `device` that used the older engine | A new device is fresh once | `only_a_new_device_is_fresh_and_only_once`. The other 12 tests of the simulator itself stay |
| Linux: 27 tests of `images`, `group_writers`, `concurrent`, `large_file`, 30 unit tests of the older mount and its groups | Commands, locks, independent groups, streams above 4 GiB | [Commands and refusals](../platform/linux/tests/images.rs), [limits](../platform/linux/tests/format2_mount/limits.rs) with a file above 4 GiB, `a_long_dense_stream_has_a_partial_end` |
| Linux: `mounted` (34 tests) | The older mount: appends, exclusive names, shared mappings, late errors, a failed device under two groups, overlapping reads, killed readers, cancelled checks | [`shared`](../platform/linux/tests/format2_mount/shared.rs) and [`mapped`](../platform/linux/tests/format2_mount/mapped.rs), **ported before the removal**, beside the [older suites of format 2](format2-mount.md#tests). Writeback mode and the interrupt of a running read have no counterpart |
| Examples PERF1 to PERF4, CONC3 and READ1 with about 31 tests | Experiments with the older commit and its read dispatcher | Retired: their subject is gone. The records and rows stay. [`matched`](../platform/linux/examples/matched/run.sh) keeps the access plans and their test |
| Fuzz targets `header`, `catalog`, `recovery`, `paged`, `publication`, `group_repair` | Decoders, replay, publication and repair of the older formats | `format2_header`, the seven decoders of blocks, `format2_replay`, `format2_journal`, `format2_tree_walk`, `format2_files`, `format2_crash` and `format2_fsck`. All 15 targets and their runs are as before |
| Doc examples of six records, compiled by CI | Interfaces of the older engine | Nothing. The records link to the last revision |

**Kept and shared:** `Block`, `Geometry`, the device traits, `FreshImage`, CRC32C, the simulator's device, the image layer with its locks and checks, and the pinned FUSE library.

### Interfaces and commands

- **Core.** The crate root exports `BLOCK_SIZE`, `Block`, `BlockDevice`, `FreshImage`, `Geometry`, `GeometryError`, `ReadBlocks`, `SharedReadBlocks` and `format2`. Gone are `fs`, `group`, `journal`, the types of the
  allocator, tree, metadata, header and volume, `BlockDevice::flush_for`, `Geometry::data_range`, `format2::header::is_format2` and the feature `experimental-commit`. New is `CopiesError::OtherVersion { found }`.
- **`flush_for`** told a device the phase of an older commit, for the statistics of the examples. Its default called `flush`, which is what format 2 always calls. `flush` has the same contract, and the simulator still stops at
  and counts each of its boundaries. Phases for ordered writes belong to step 1h.
- **Linux library.** `cli`, `format2`, `Image`, `ReadOnlyImage` and `FsckError` stay. Everything for the older formats is gone:
  - `format`, `format_paged`, `format_incremental`, `format_grouped`, `inspect`, `inspect_volume`, `fsck`, `fsck_volume`, `preview_repair`, `apply_repair` and `RepairError`.
  - `mount`, `mount_group`, `mount_groups`, `CacheMode`, `Workspace`, `MIN_BLOCKS`, `MIN_PAGED_BLOCKS`, `GroupVolume` and `GroupWriter`.
  - `FsckError::Check` and `FsckError::kind`. The variants `Open` and `InvalidLength` are the same.
  - The module `perf` and the features `perf-counters`, `commit-experiments` and `deferred-admission`.
- **`format2` in the Linux library.** `detect` and `SummaryError::NotFormat2` are gone. `check` returned `Result<Option<Checked>, CheckError>`, with `None` for an image that is not format 2. It returns
  `Result<Checked, CheckError>` now. For such an image it returns `CheckError::Header`, and `header_status` of the core says whether that is another version, a blank image or damage.
- **Commands.** `astrafs-linux`, `astrafs inspect`, `repair --header`, `--replay` and `--catalog`, and `--paged`, `--incremental` and `--writeback` are gone. `cargo run -p astrafs-linux` starts `astrafs`.
  `format`, `mkfs.astrafs` and `mount` [need the opt-in](management.md#the-astrafs-command). All of these are usage errors before any path is opened.
- **Changed answers.** `check`, `repair` and `fsck.astrafs` no longer fall back to the older checker. [One table](management.md#images-that-are-not-format-2) has the answers to all other images. For an old image, `check` said what was in it and now
  exits with 8. A blank image had the cause `Journal(Volume(NoValidHeader(...)))` and now has `blank_image`, both with 4. Reports and exit codes for volumes of format 2 are the same.

### Comparison with the revision before

The base was built apart. Its own results were written first, with fixed identities, clocks and inputs. The 18 reference files of KCORE1b and the golden images are not touched.

| Comparison | Result |
| --- | --- |
| A program compiled against both cores: a fresh group, a pending replay, pins before a checkpoint, a checkpoint, recovery from the bytes alone, refusals and errors, and two groups, in all three modes. Whole images, reports, each write and flush in order, reads | 75 files, all equal |
| `check`, `check --data`, the preview of `repair --summaries` and `fsck.astrafs -n` on these images: output and exit code | 288, all equal |
| One mount of each mode under `strace`: calls on the image | The same writes and flushes in the same order: 448 and 120, 455 and 120, 450 and 80. **Two reads fewer**, 534 for 536. The command used to read both headers to guess the format, and then the volume read them again. A [test](../platform/linux/tests/format2_mount/recovery.rs) now asks for exactly one read of each |

### Refusals

[34 small images](../platform/linux/tests/images/refusals.rs) hold both older header versions, all four layouts, a grouped image and pending older journals, unknown versions and features, blank and damaged copies, and a valid copy beside a foreign one in both orders. The old
[headers and journals](../platform/simulator/tests/format2/other_versions.txt) were written by the tools of the last revision and did not change since. No test needs an old program.
[`archive.rs`](../platform/simulator/tests/format2/archive.rs) checks that they hold what their names say, with a CRC32C of its own: both header copies, the role, version, sequence and checksum of the 14 control blocks of the journals, and a
hash of each whole image. The two pending images have sequences 1 and 2, and all others 1 and 1. **The first version of this page claimed such a check, and there was none for the journals.**

| Where | What is checked |
| --- | --- |
| [Core](../core/tests/format2/versions.rs), [simulator](../platform/simulator/tests/format2/versions.rs) | The actual selector decides. The open reads the capacity and the two header blocks, and returns the refusal. Nothing invokes recovery then, and there is no write and no flush. A valid copy beside a blank or damaged one still opens as degraded |
| [Commands](../platform/linux/tests/images/versions.rs) | Exit code, text, equal bytes, and 31 obsolete or incomplete command lines on absent, empty, foreign and valid paths |
| [Mount](../platform/linux/tests/format2_mount/refusals.rs) | 102 refused mounts: no mount appears and no byte changes. A new volume then mounts, changes, syncs, unmounts and checks clean |

### Resources

| | Before | After |
| --- | ---: | ---: |
| Stacks of [KCORE1b](#results), 1.97 and 1.101 | 1,728 to 1,782 for a commit, 1,971 and 1,827 with inline extents | **All 14 values equal**, on both compilers. All ceilings are as they were |
| `astrafs`, release, 1.97 | 2,966,664 bytes, 530 symbols of the older engine | 2,365,024 bytes, none |
| `fsck.astrafs` | 848,160 bytes, 87 such symbols | 721,824 bytes, none |
| Packages below `astrafs-linux`, features of fuser, nix and rustix | - | The same |

The base of the sizes was built with the feature `perf-counters`, so a small part of the difference is that feature.

### CI

| | Before | After |
| --- | ---: | ---: |
| Linux checks | 23 | 18. `perf2`, `perf3`, `read1`, `perf4`, `conc3` and `mounted` went, and `format2-mount (shared)` came |
| RISC-V checks | 2 | 2 |
| Workspace tests, debug, with doc tests | 1,099 | 914, of which 16 came with the [review](#after-the-review) |
| Ignored tests of `format2_mount`, all of which run in the matrix | 82 | 97 |

Two new steps compare the lists of the matrix with what exists: the 15 fuzz targets, and the modules of the mount tests. The RISC-V pilot requires exactly the two suites that the core has, named tests of this step, and
bitmap tests of format 2 in place of those of the older allocator. The branch rules of the repository name no check.

### Sensitivity

Each mistake alone, in a copy, with a control that passed.

| Mistake | Noticed by |
| --- | --- |
| A valid copy beside another version is accepted, or named another version | 3 tests each |
| Another version alone is reported as damage | 3 tests |
| `format` and `mount` without the opt-in, or `mkfs.astrafs` with it in another place | 2 tests each |
| A fuzz target or a mount suite is lost from the matrix | The two new steps |
| A core suite is empty, lost, or empty before a doctest that passes. An older suite is back. A required test is missing or ignored | The checker of the RISC-V job, ten logs |
| One of the checks of the v3 program is left out | `a_mislabeled_program_does_not_stand_for_v3`. **At first three of four were not noticed**, and this test is new |
| Calls for v3 go to the candidate | One of them alone fails, since format 2 knows no such image. **All of them together, with the options of format 2, at first gave rows with the label v3.** Now the pinned program has to recognize the image, and the process of the mount has to be that program |

### After the review

A review of `500ee5d` found four gaps in the tools and tests. The engine did not change. Each case was reproduced first.

**The script of the [matched workloads](format2-mount.md#the-reference-v3).** It documented an empty `WORK` and never looked, so it removed an image and cleared rows that were there. That was so before this step, and `--v3` added a third file.
Zero trials were a success. Four commands could fail without an effect: `git status`, `cmp`, `inspect` and `sha256sum`. Now the arguments, the directory and the whole order are checked before anything is written, one `mkdir` claims the
directory, and each of the four has to succeed. The images moved from `WORK` to `WORK/scratch`.
A second look at `7d6a602` found that a path with a newline at its end, also behind a link, lost it in the shell. The script then wrote into the neighbor without the newline, or ran and recorded another program than the one that was
given, or looked at another checkout. It [uses exactly the given paths](../platform/linux/tests/matched_order/paths.rs) now.

| Mistake, alone in a copy | Before | Now |
| --- | --- | --- |
| An occupied `WORK`, with and without `--v3`. Zero trials. One of the four commands fails | The first trial began, or the run was a success | Refused, and no byte changes |
| One of 15 guards of the script is taken out | - | [Tests](../platform/linux/tests/matched_order/work.rs) of the [script](../platform/linux/tests/matched_order/reference.rs) fail for each, and pass with all of them. One guard had no test at first |
| A clean image has the name of a pending one | The refusal tests passed | [`archive.rs`](../platform/simulator/tests/format2/archive.rs) fails at the sequence of block 3 |
| After a full device, the file lost its last block, or has another byte in its hole or right after `before` | [`a_full_device_is_no_full_volume`](../platform/linux/tests/format2_mount/shared.rs) passed | It compares all five blocks and fails |

In the last test the first request after the failure had to fail, and only a printed line told how. It is `EIO` by the [mapping of errors](format2-mount.md#errors): `ENOSPC` is only an answer of the allocator. The test requires that now.
It had been so in all three modes on both architectures.

### Limits

- Nothing was built with the kernel's flags in this step. [KCORE1c.2](#kcore1c2-the-kernels-flags) did that after it.
- No timed run was made and no timed gate is closed. The [matched workloads](format2-mount.md#the-reference-v3) ran once with and once without v3, to test the script.
- `fstests` did not run again. Its helper changed only in the options that it passes, and its mode for version 3 is gone.
- The limits of the mount are as they were: [aborts when the library gets no memory](production-readiness.md#platform-boundaries), the moment between the last look and an unmount, missed timed limits, and no test on a device.
- The port found one difference that was not written down: [a killed reader can wait for the device](format2-mount.md#open).

## KCORE1c.2: the kernel's flags

The core of format 2 alone and all seven entries of the probe compile with the command that a configured Linux tree uses for its own Rust module,
except for the listed changes. The compiler makes real objects for x86-64, against the `core` of that tree. **It is a compile and no more.** Nothing was linked, loaded or run,
and no sum on this page is an upper bound. No portable Rust changed for it.

### The build

| | |
| --- | --- |
| AstraFS | The core and probe of `4c6304b`, `main` after KCORE1c.1. The baseline used the script of that revision, the last runs the corrected one |
| Tree | `v7.4-rc7`, `0c2bc7e77f8a46125d6da37a048612fe7dd4be24`, unmodified, cloned and built again for this step. The same as for KCORE1a and KCORE1b |
| Configuration | x86-64 `defconfig` with four options. SHA-256 of `.config`: `fd4299ced076fca736ee20f10a02caf56dfc4abb2d431b2ea7be21456d5961e9`. The commands below gave the same file again |
| Compiler | rustc 1.101.0 (`4fe83d837`, 2026-12-22) with its LLVM 23.1.8 |
| Other tools | bindgen 0.73.2. clang, lld and the LLVM tools 18.1.3. GNU binutils 2.42 for the script, Python 3.13 |

```sh
git clone --depth 1 --branch v7.4-rc7 \
  https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git linux
git -C linux rev-parse HEAD      # 0c2bc7e77f8a46125d6da37a048612fe7dd4be24
rustup toolchain install 1.101.0 --profile minimal --component rust-src
cargo install --locked bindgen-cli --version 0.73.2
# From the distribution: clang, lld and llvm 18, binutils, make, flex, bison, bc, libelf-dev, libssl-dev

export RUSTUP_TOOLCHAIN=1.101.0
cd linux
make LLVM=1 defconfig
scripts/config -e RUST -e SAMPLES -e SAMPLES_RUST -m SAMPLE_RUST_MINIMAL
make LLVM=1 olddefconfig
make LLVM=1 -j4 samples/rust/rust_minimal.o     # First the tree's core, bindings and kernel crate

cd ../AstraFS
python3 -I tools/kcore1_probe/run.py ../linux ../out-1    # A new or empty directory each time
python3 -I tools/kcore1_probe/run.py ../linux ../out-2
sha256sum ../out-1/*.o ../out-2/*.o
```

The hash of `.config` holds only with the same versions of all tools, since they are written into it.

**What the script changes in the command of the sample.** The rest stays, and `commands.txt` in the output directory has the original and all commands made from it.

| Change | Why |
| --- | --- |
| `--edition=2021` becomes `--edition=2024` | The core and the probe are written in 2024. The kernel's own crates keep 2021 |
| `-Dwarnings` is taken out | The kernel asks for a comment on each public item, with `-Wmissing_docs`, and for no unreachable `pub`. These stay warnings, see below |
| `-Zcrate-attr=no_std` is taken out | Both crates say `#![no_std]` themselves |
| `--cfg MODULE` and the four `--extern` of the kernel are taken out | Neither crate uses the kernel |
| Name, source, `--emit` and `--out-dir` are of AstraFS. The run of `objtool` after rustc is left out | The files are others. `objtool` checks an object for the kernel to link, and this one is not linked |

So these stay: the target `./scripts/target.json`, `-Ccode-model=kernel`, `-Crelocation-model=static`, no SSE or AVX, no red zone, `-Coverflow-checks=y`, `-Cpanic=abort`, one codegen unit, `-Copt-level=2`, the thunks for
indirect branches and returns, and `-Zallow-features` with the kernel's four unstable features. Neither crate uses one of them. `--sysroot=/dev/null` and `-L ./rust/` stay too. By the `.d` files rustc read only
`./rust/libcore.rmeta` and `./rust/libcompiler_builtins.rmeta`, and for the probe `libastrafs_core.rlib` of the same output directory. The script names that file by its path. All 78 symbols of the core that the probe's object needs are in the core's object.

| Compile | Result |
| --- | --- |
| Core, edition 2024 | **Succeeds** with 819 warnings: 800 times no documentation on a public item, 19 times an unreachable `pub`. Both are open for KERNEL1, if `-Dwarnings` has to stay |
| Probe, edition 2024, all seven entries | **Succeeds** without a warning. It allows both lints itself |
| Core, edition 2021, only to compare | Fails with 28 errors: 27 times "let chains are only allowed in Rust 2024 or later" and E0597 once. It was 33 before the older formats left. Its output has a directory of its own, and its result decides nothing |

Two runs of the unmodified script and two of the last one succeeded, each in a new directory. In each pair the objects and the reports are equal byte for byte. The path of the source is in the
objects, in the places of panics. From the same path, the old and the new script give the same objects.

### What the objects show

A byte count at a call is what is in use there. It can be less than the largest frame of that function. **Every sum is an estimate from below**, as [before](#a-compile-only-probe-with-kernel-flags): calls that nobody can follow, recursion and undefined functions are not in it.

| Entry | Sum on known edges | In the entry's own frame, below it | Largest frame on this path, on any path | KCORE1b |
| --- | ---: | ---: | ---: | ---: |
| `p_lookup` | 8,120 | 1,776, 6,344 | 3,552, 3,552 | 8,120 |
| `p_start` | 1,808 | 448, 1,360 | 448, 448 | 1,808 |
| `p_resume` | 1,808 | 448, 1,360 | 448, 448 | 1,808 |
| `p_commit` | 1,984 | 224, 1,760 | 416, 464 | 1,984 |
| `p_checkpoint` | 1,384 | 304, 1,080 | 528, 528 | 1,384 |
| `p_recover` | 5,096 | 4,016, 1,080 | 4,016, 4,016 | 5,096 |
| `p_create` | 18,744 | 4,848, 13,896 | 5,280, **7,152** | 18,744 |

**No sum changed against KCORE1b.** The older formats were not on any of these paths. An entry's own frame holds what the compiler inlined into it. For recovery that is nearly all of `recover`, and for the create `Namespace::create`. So these are bytes of the core, and not of the seven short functions in the probe.

**The deepest paths.** In brackets is the largest frame, where it is more than what is in use at the call.

- **`p_lookup`:** entry 1,776, `lookup` 3,552, `exact` 400, `load` 496, `source` 544, `named` 736, `View::anchor` 208, `Anchor::decode` 208, `envelope::check` 112, `checksum` 64, `update` 24.
- **`p_start` and `p_resume`:** entry 448, `run` 432, `check` 272, `check_records` 288, `DataFork::check` 96 (112), `InlineItems::parse` 176, `read` 48, `read_payload` 48.
- **`p_commit`:** entry 224, `commit_finished` 416, `check_items` 224, `NewItems::check` 208, `check_metadata_image` 256, then as above from `check_records`.
- **`p_checkpoint`:** entry 304, `install` 528, `reseal` 128, `Summary::decode` 224, `envelope::check` 112, `checksum` 64, `update` 24.
- **`p_recover`:** entry 4,016, then as for the checkpoint from `install`.
- **`p_create`:** entry 4,848, `Editor::create` 5,280, `live_directory` 2,272, then as for `p_lookup` from `lookup`.

**What is not known.** A second build with line tables, and the same sums, gave the source line of each indirect call. The table counts the places in the machine code that the entry can reach on known edges.

| Entry | `dyn` inside the core: `Committed`, `Staged`, `Health` | Pages of the host | Device of the host, a stub here | Functions with such a call | Recursion, sum with each function twice |
| --- | ---: | ---: | ---: | ---: | --- |
| `p_lookup` | 19 | - | 3 | 9 | 4 functions, 10,296 |
| `p_start`, `p_resume` | 10, one is a jump | - | - | 4 | - |
| `p_commit` | 4 | 11 | 6 | 9 | - |
| `p_checkpoint` | - | 2 | 9 | 3 | - |
| `p_recover` | - | 5 | 21 | 7 | - |
| `p_create` | 47 | 5 | 6 | 23 | 6 functions, 20,920 |

The targets of the first column are in the core, but the script does not follow them. Those of the next two belong to an adapter, and nobody has their stacks yet. Each entry also reaches undefined functions: panics, `memcpy` or `memset`, and `bcmp` in the commit and the create.

**Cycles.** There are two in both objects: `exact`, `load`, `source` and `named` for inodes, and `load` and `source` for directories. It is the second look after a failed check under a plan. **The recursive sort of a commit is still gone**, and neither object has a symbol of a sort of the library.

**Panics.** Nine undefined symbols have `panick` or `_fail` in their names: `panic`, `panic_bounds_check`, five of `panic_const` for overflow and a remainder by zero, `slice_index_fail` and `len_mismatch_fail`. KCORE1a counted twelve, with the older formats. The number is that of a rule about names. Zero would not show that nothing panics.

### Against the limits

This is the state before [KCORE1d](#kcore1d-paths-and-names-in-little-stack), which it was written for.

| [Limit](#decisions-of-2026-12-30) | Now, with the kernel's flags |
| --- | --- |
| One chain, 4,096 bytes | **Above it already on known edges,** if an input can take these paths: synchronous lookup 8,120, or 6,344 without the entry, recovery 5,096, create 18,744. **Not decided:** waiting lookup 1,808, commit 1,984, checkpoint 1,384. Their sums are below it, and that is no proof |
| One frame, 2,048 bytes | Eight are larger. `Editor::next_number` 7,152, `prepare::<Directory>` 5,440, `Editor::create` 5,280, `p_create` 4,848, `mkfs::group_block` 4,256 (formatter only), `p_recover` 4,016, `tree::lookup` 3,552, `live_directory` 2,272. The waiting lookup, commit and checkpoint reach none |
| State of a waiting lookup, 640 bytes | **Met.** The core [asserts it](../core/src/format2/tree/resume.rs) at compile time, for extents, and this build passed. The size of 592 was measured in the workspace |

The tighter [ceilings of the release harness](#stack) stay as they are: 1,880 for a commit, 2,040 with extents in the leaf, 1,680 for the waiting lookup, 2,100 for the checkpoint and 3,550 for the synchronous lookup. They are measured high-water marks of another build, with SSE and other inlining, and were not
measured again, since the core did not change. The two kinds of numbers cannot take each other's place.

**For 1d, the frames of the namespace in the order of what they do to the create.** "Through it" is the deepest known sum of a path with this frame.

| Order | Frame | Bytes | Through it |
| ---: | --- | ---: | ---: |
| 1 | `Editor::create` | 5,280 | 18,744 |
| 2 | `Namespace::create`, inlined into `p_create` | 4,848 | 18,744. It is above every other path too |
| 3 | `tree::lookup::<Inodes>`, also in the plain lookup | 3,552 | 18,744 |
| 4 | `names::live_directory` | 2,272 | 18,744 |
| 5 | `Editor::next_number`, the largest of all | 7,152 | 15,688 |
| 6 | `Editor::prepare::<Directory>` | 5,440 | 14,904 |
| Below 2,048 | `Editor::reserve` 1,664, `Editor::probe` 1,600, `tree::descend::<Inodes>` 1,296 | | 7,320, 12,200, 15,688 |

The first four are on one path, with 15,952 of its 18,744 bytes. Without them the paths of the fifth and sixth decide. All six have to shrink. The probe has only the create, so rename, unlink and the rest may have others. Nothing of 1d was begun.

### What the report refuses

The review of `4c6304b` found that the script ended with 0 in two cases where it had no complete result.

| Case | At `4c6304b` | Now | [Test](../tools/kcore1_probe/test_run.py) |
| --- | --- | --- | --- |
| **F1.** No entry, only the lookup, or any one of the seven missing | Exit 0 | Each missing entry is named, exit 1 | `test_a_missing_entry_is_no_result` |
| Something like an entry: a longer name, a closure, a module, another crate, a local symbol, data, or an undefined use | Exit 0 | It is no entry. Only the whole symbol of a global function at the top of the crate counts, and only in the probe's object | `test_nothing_stands_for_an_entry` |
| Two symbols for one entry, or a symbol without code | Exit 0 | Named, exit 1 | `test_two_functions_for_an_entry` |
| An entry with a partial sum | Exit 0 | The same. It is a result | `test_a_partial_entry_is_a_result`, `test_what_a_report_says` |
| **F2.** `nm` fails, also after a plausible text | Exit 0 and "0 functions that panic" | Exit 1 before anything is counted | `test_a_failed_nm_counts_nothing` |
| `nm` succeeds with nothing | 0 functions | "0 undefined symbols have `panick` or `_fail` in their names", exit 0 | The same, `test_undefined_symbols` |
| `readelf`, `objdump` or `c++filt` fails | Exit 1 with a Python traceback | Exit 1 with the reason | `test_another_failed_tool` |
| The compiler succeeds without an object, and one of an earlier run or of edition 2021 is there | Exit 0 with the old object | Exit 1. A failed compile was refused before, and still is | `test_a_failed_compiler` |
| An output directory with files in it | Used, and files replaced | The output directory must be new or empty. Otherwise exit 1, and no file in it changes | `test_only_an_empty_directory` |
| No command of the sample, two, or one with another edition | None: a traceback. Two: the first was taken. Another edition: compiled as it was, exit 0 | Exit 1 before anything is made | `test_the_command_of_the_sample` |

The 19 tests of the analysis are unchanged and pass. Fourteen new ones run beside them in the same step of CI, with a stand-in for the compiler and real objects from `as`. They need no Linux tree, and they show what the script reports. **They are no evidence of a build with the kernel's flags.** That is the manual run above, on purpose: a kernel build is
too much for each push. All 14 fail with the script of `4c6304b`: those for a missing, false or double entry and for `nm` because it ends with 0, and some others only because the report has more in it now. In scratch copies 27 mistakes were put into the new script one at a time, among them each correction taken out. Each makes at least one test fail. Two were missed at first and got a case.

### Limits of this step

- One architecture, compiler, configuration and tree. It says nothing about AArch64 or RISC-V with a kernel's flags. The jobs of CI for those build and run the ordinary workspace, without them.
- Without `-Dwarnings`, `objtool`, a link, `modpost` or a module. Nobody knows if the objects would load.
- The probe chooses what is compiled. Rename, unlink, writes to files, truncation, orphans and scans are not in it.
- The report counts functions with an undefined call once now. Before it counted once for each different panic in them, so its older numbers of these are larger.

## KCORE1d: paths and names in little stack

An operation on names carried tree paths of 904 bytes, several inode records and its reserved blocks by value from frame to frame. Now each walk fills a path that lies in the
caller's working memory, and the operation keeps the rest beside it. **Every operation on names takes at most 4,032 bytes of stack** in the release build, down from 17,379, and with the kernel's flags the deepest known sum is
3,856, down from 27,064, or 4,048 in pages of the host, with no recursion left in them. The disk format, order, reads, writes, flushes, reserves, budgets and errors are the same.

These are measured paths and partial sums. **They are no proof and no claim that the core is ready for a kernel.** Recovery and reclamation are 1e.1, and file operations 1e.2.

### Who owns what

| Memory | Bytes | Owner | Filled | Can be reused when |
| --- | ---: | --- | --- | --- |
| Path 0 and 1: eight pages each | 2 × 32,768 | The caller's `Workspace`, or [pages of the host](#memory-from-the-host) | By a walk on that side, block by block in place | The operation is through with this path. The other one stays as it is |
| Stops of each path: address, limits, place | 2 × 440 | `Notes`, beside the pages | By the same walk, and valid only when it has reached its leaf | At the start of each walk, or when anything else takes the pages. Then the path is empty |
| Neighbor page | 4,096 | As above | By a point lookup, a merge, or the search for the source of an error | At once |
| Two output pages | 8,192 | As above | By a change, which stages them | They are staged. A record is changed in a copy of its leaf here |
| Reserved blocks, and the state of the plan before the operation | 400 | `Notes` | When the operation reserves | The operation has ended |
| What an operation has found: inodes, places, keys | 352 | `Notes`, lent once to each operation, which clears it | As it goes | The operation has ended |
| A failed check | 144 | `Notes` | At the check | It is explained, or the next operation begins |

**Two paths at a time.** A create has the way to its inode on side 0 and the way to its name on side 1. A replacing rename has the orphan record of the victim on side 0 and the destination on side 1. Making room for the new name can
move the root of the directory before the old name goes. So the walk to the old name starts from the new root, and takes side 1 only after the insertion there is staged. A walk that fails or ends early leaves an empty path, never the deeper one from before.

**The search for the source of an error starts from the outermost frame.** A failed check in a plan can be damage or the plan's own mistake, which takes walks in the committed tree. They used to stand on top of the walk that had failed,
with a cycle in the call graph. Now the check notes what is in doubt and returns, and the operation asks when all frames below it are gone. A read that fails during this search still decides nothing.

**Lookups.** An item alone needs no path. The `Lookup` for a caller that wants the claims keeps 32 bytes for each block instead of a claim of 176, and has 632 bytes. Both use the same steps as the waiting lookup.

### Memory from the host

A kernel cannot put 19 pages on its stack for a moment. There are two ways now:

- [`mutate::Work::new(pages, notes)`](../core/src/format2/mutate.rs) and [`files::FileSpace::new`](../core/src/format2/files.rs) take 19 or 20 pages that the host has allocated, in one piece, dirty or not. Fewer are refused with `ResourceError` before anything is read or
  changed. `Notes` has 1,784 bytes and `FileNotes` 1,944.
- `Workspace::default()` and `FileWork::default()` stay, for hosts that want one value. So do the buffers of the allocator and of the journal.

The second way depends on the compiler: a value has to be built where it goes. With the kernel's flags it was not. The frame that made all four was 27,120 bytes at the base, of which the journal's buffers were 24,576, and 108,096 in the middle of this work. The
release harness had shown nothing of it. The four types now come from one constant of zeros, which the compiler clears in place: 32 bytes for all four with the kernel's flags, in the new probe entry `p_memory`, and at most 243 in the release build. Whoever cannot rely on that takes the first way.

Two operations at a time need two memories. That is 1,784 bytes more for each worker, or 2.3% of its pages, which take the place of what was on the stack. An operation allocates nothing, as before.

### Interfaces that changed

| Interface | Before | Now | Why |
| --- | --- | --- | --- |
| `Lookup::path()` | Yields `&BlockClaim` | Yields `BlockClaim` by value | The lookup keeps 32 bytes for a block and makes the claim when asked. Callers drop a `.copied()` |
| `Cursor` | Holds its position | The same, with a third type parameter that has a default: `Cursor<'_, K>` still compiles. `Stops` is public and opaque | A cursor inside an operation keeps its position in the caller's memory |
| `Namespace`, `Files` | `work: &mut Workspace`, `&mut FileWork` | `work: &mut W` with a default for the type | It takes `Workspace`, `FileWork`, `Work` or `FileSpace`. `Memory` and `FileMemory` are sealed |
| `Workspace` | 77,824 bytes | 79,608 | The notes |
| `FileWork` | 81,712 | 83,480 | The same |

There is no compatible copy of the old `path()`: it would need the array that this work removes. The host, the simulator and the fuzz targets needed small changes of spelling and none in what they do.

### Results

**Release build,** x86-64, in bytes, with Rust 1.97.0 and 1.101.0. The harness, its ballast, its idle run and the compiler profile are the same on both sides. The base is `cfe1637` with the tests and probes of this work.

| Case | Before | After | Limit |
| --- | ---: | ---: | ---: |
| The cases of KCORE1a | 15,165, 14,976 | 3,744, 3,690 | **4,096**, was 15,840 |
| Every operation, also unnamed files and attributes | 15,408, 15,264 | 4,032, 3,978 | **4,096** |
| Trees of seven and eight levels: splits, refusal of a ninth, collapse, a rename with both paths over an open file | 15,408, 15,264 | 4,032, 3,978 | **4,096** |
| Failed reads, damage behind another edit, mistakes of the plan | 17,379, 17,226 | 3,888, 3,978 | **4,096** |
| The attempt whose read fails, any of 227 reads in tall trees and 36 in the search for a source | Not measured | 4,032, 3,978 | **4,096** |
| The next attempt in the same plan | Not measured | 4,032, 3,978 | **4,096** |
| Symlinks, short and long | 15,030, 14,976 | 3,654, 3,600 | **4,096** |
| In pages of the host: `Work` and `FileSpace`, the setup alone | No such interface | 189, 189 | 340, new |
| The same with a create that splits every block of both paths | No such interface | 3,510, 3,546 | **4,096** |
| With a replacing rename over an open file, eight levels | No such interface | 3,078, 3,114 | **4,096** |
| With symlinks, short and long, in a `FileSpace` | No such interface | 3,699, 3,690 | **4,096** |
| To open the plan for one of them, `Allocator::begin` | 2,448, 2,205 | 2,691, 2,394 | 2,780, new |
| The older harness, whole KiB | 14, 14 | 3, 3 | **4**, was 15 |
| Synchronous lookup | 3,456, 3,312 | 2,448, 2,394 | 3,550 |
| Waiting lookup | 1,584, 1,584 | 1,395, 1,440 | 1,680 |
| Commit | 1,728, 1,728 | 1,782, 1,728 | 1,880 |
| Commit with extents in the inode leaf | 1,971, 1,827 | 1,872, 1,827 | 2,040 |
| Checkpoint | 2,016, 2,016 | 2,016, 2,016 | 2,100 |
| New buffers | 243, 234 | 243, 234 | 340 |
| Files, 1e.2 | 13,446, 13,581 | 7,011, 7,443 | 14,224 |
| Orphans and reclamation, 1e.1 | 13,968, 13,770 | 7,245, 7,200 | 14,656 |
| Recovery, 1e.1 | 9,837, 8,586 | 9,891, 8,586 | [Its own](#stack) |

A measured case is one operation on a plan that is open. To open the plan and to commit it are calls of their own, with rows of their own. The plan costs 243 bytes more than before, because a view has room for a failed check. Setting up a group is the recovery and the new buffers. In the four rows with pages of the host, the measured part makes the working memory itself, so it is on the stack during the call. The spare 64 bytes of the operations are few. A new compiler can take them, and then the limit fails in CI as it should.

**With the kernel's flags,** the deepest known sum of each call. Linux `v7.4-rc7` at `0c2bc7e77f8a`, rustc 1.101.0, edition 2024, the configuration and flags [recorded for 1c.2](#the-build). No flag changed. The second probe, [`namespace.rs`](../tools/kcore1_probe/namespace.rs), is new, and the first is as it was. These entries take a `Workspace` or a `FileWork`.

| Entry | Before | After | | Entry | Before | After |
| --- | ---: | ---: | --- | --- | ---: | ---: |
| `p_lookup` | 8,120 | 3,616 | | `p_file`, `p_mkdir` | 20,680 | 3,856 |
| `p_start`, `p_resume` | 1,808 | 1,536 | | `p_link` | 19,784 | 3,456 |
| `p_commit` | 1,984 | 1,984 | | `p_unlink`, `p_rmdir` | 24,632 | 3,824 |
| `p_checkpoint` | 1,384 | 1,384 | | `p_rename` | 27,064 | 3,456 |
| `p_recover`, 1e.1 | 5,096 | 5,096 | | `p_unnamed` | 15,416 | 3,472 |
| `p_create` | 18,744 | 3,440 | | `p_attributes` | 13,864 | 3,760 |
| `p_inode`, an item alone | 8,440 | 3,072 | | `p_symlink` | 20,920 | 3,856 |
| `p_claims`, every claim | 8,168 | 3,760 | | `p_list`, a directory | 11,096 | 3,456 |
| `p_floor`, a mapping | 5,384 | 2,864 | | `p_memory` | 27,120 | 32 |
| `p_name` | 11,560 | 3,584 | | `p_plan`, to open one | 2,344 | 2,648 |

**In pages of the host.** The third probe, [`supplied.rs`](../tools/kcore1_probe/supplied.rs), has the entries that a kernel would need. Each makes the `Work` or `FileSpace` and the `Namespace` or `Files` in its own frame, where they stay during the
call. The base has no such interface: the probe does not compile there, with four unresolved imports. So there is no "before".

| Entry | Sum | Largest frame | | Entry | Sum | Largest frame |
| --- | ---: | ---: | --- | --- | ---: | ---: |
| `p_notes`, setup alone | 16 | 16 | | `p_unlink`, `p_rmdir` | 3,984 | 784 |
| `p_work`, setup alone | 160 | 96 | | `p_rename` | 3,536 | 880 |
| `p_space`, setup alone | 288 | 192 | | `p_unnamed` | 3,536 | 784 |
| `p_name` | 3,632 | 1,264 | | `p_attributes` | 3,824 | 992 |
| `p_create`, file or directory | 3,824 | 1,008 | | `p_symlink` | 4,048 | 1,248 |
| `p_link` | 3,584 | 784 | | | | |

"Largest frame" is that of any function that the known edges reach. All are partial sums. There is no cycle, and no function above 2,048 bytes but `mkfs::group_block`. **The symlink leaves 48 bytes,** before anything that the sum does not know. All three probes ran twice in new directories, with equal objects and reports.

| | Before | After |
| --- | ---: | ---: |
| Largest frame that these entries reach, without `p_memory` and recovery | 7,152 | 1,424, `p_plan` |
| Functions above 2,048 bytes in the objects of the second probe | 30 | 1: `mkfs::group_block`, 4,256, formatter only |
| Cycles | 4 | 0 |
| Undefined symbols with `panick` or `_fail` in their names | 9 | The same 9 |

The six frames [listed for this step](#against-the-limits), and where they are now: `Editor::create` 160, `Namespace::create` 688, `tree::lookup::<Inodes>` 400, `live_directory` 336, `next_number` 304 and `prepare::<Directory>` 96. Each deepest path ends in the search for the source of an error, with 2,300 to 2,800 bytes of it.
**What the sums leave out** is as before, and the report names each place: calls through the host's `Pages` and device, `memcpy`, `memmove`, `memset`, `bcmp`, and functions that never return. The symlink also calls `memchr_aligned` of `core`.

**Reads, writes and flushes are equal,** in the simulator, for each of the 5,055 [recorded runs](#tests-of-1d), with the same addresses in the same order. The expected values are files that the code before this work has written.

**Elapsed simulator time,** in microseconds for one operation on an open plan. The clock is `Instant`, so it is no CPU time. "After" is commit `a1655b3`, whose core is the final one, and "before" the core of `cfe1637` with the same test harness. Rust 1.101.0 for both, builds in turn, 20 runs each,
nothing beside them. A run gives the median of 4,000 calls. The table has the median of the 20 runs, and their minimum in brackets. The machine is virtual, and some runs took twice as long on both sides.

| Operation | Before | After | Difference | Before, older harness |
| --- | ---: | ---: | ---: | ---: |
| Look up one of 1,000 names | 23.2 (23.2) | 24.3 (24.3) | +5% | 24.9 (24.8) |
| Look up a missing name | 14.9 (14.9) | 15.9 (15.8) | +7% | 16.2 (16.2) |
| Create beside them | 61.3 (61.2) | 62.2 (62.0) | +1% | 64.8 (64.8) |
| Unlink | 69.1 (68.8) | 69.7 (69.5) | +1% | 72.3 (72.3) |
| Rename | 85.2 (85.0) | 86.8 (86.6) | +2% | 91.1 (90.9) |
| Replacing rename | 127.4 (126.8) | 130.3 (129.1) | +2% | 135.7 (135.1) |
| Set attributes | 22.4 (22.3) | 21.5 (21.5) | -4% | 22.9 (22.9) |
| Look up below full blocks, 7 levels | 39.1 (39.0) | 43.1 (43.0) | +10% | 44.8 (44.8) |
| Create there, with every block split | 539.1 (534.8) | 630.8 (626.7) | +17% | 645.9 (644.4) |
| Replacing rename in chains of 8 levels | 493.8 (491.6) | 535.6 (531.9) | +8% | 560.0 (558.5) |
| Unlink there, and both trees collapse | 309.7 (305.7) | 325.8 (319.2) | +5% | 349.0 (344.7) |

**Ten of eleven medians are higher now,** by 1% to 17%. An earlier version of this page had the opposite result and said that nothing got slower. That was measured on an uncommitted build, and it does not hold. The last column shows why neither result says much about the core: it is the same old core, and only a file of
tests beside it is another one, that of `06ea086`. That alone moves the old core by 2% to 20%. `06ea086` with its own tests and the final code give the same times, within 1%. That column is from six more runs of all four builds in turn. The reads and the visited blocks are equal in all of them. Why the compiler's result depends on the tests was
not looked into. So these times show no gain and rule out no loss. They are no result about a mount, and no new limit.

### Tests of 1d

| Question | Test |
| --- | --- |
| Does each operation do what it did? | [`before.rs`](../platform/simulator/tests/format2_names/before.rs) runs 15 scenes in three configurations, with each read failing once and the call repeated. Another part damages each tree block, and another uses trees of up to eight levels. The base wrote the expected results, counts, addresses, plan states, written bytes and flushes |
| Does a restart find the transaction that the run made? | The same file. Of the 5,055 runs, the 3,885 without damage are recovered, in [two references](../platform/simulator/tests/format2_names/before/recovery.txt) [of their own](../platform/simulator/tests/format2_names/before/deep_recovery.txt) from the old core. See [below](#corrections-to-1d) |
| Can a failed read be tried again in the same plan? | [`stacks.rs`](../platform/simulator/tests/format2_names/stacks.rs), `a_failed_read_can_be_tried_again`, with counters for each way |
| Does one memory serve volumes with and without digests? | [`modes.rs`](../platform/simulator/tests/format2_files/modes.rs), 192 runs |
| Is a reused path the path of its last walk? | [`mutate/tests.rs`](../core/src/format2/mutate/tests.rs): four trees, heights 1 to 8, gaps, keys below the first separator, failed and damaged blocks, a retry, two live paths, and walks in order after one that an overlap has ended |
| Can one memory serve all operations? | [`format2_names/memory.rs`](../platform/simulator/tests/format2_names/memory.rs) and [`format2_files/memory.rs`](../platform/simulator/tests/format2_files/memory.rs): dirty pages that nobody cleans, against a new memory for each call. Also two workers, lookups from pins, homes and after a restart, too few pages, and the stack of making one |
| Who is to blame when the search itself cannot read? | Names had [a test](../platform/simulator/tests/format2_names/review.rs), and [lookups](../platform/simulator/tests/format2_trees/source.rs) have one now |
| Which branch was measured? | Each case of [`stacks.rs`](../platform/simulator/tests/format2_names/stacks.rs) checks its result, its reads and whether the group has stopped, outside the measured part |

**Mistakes put in on purpose,** one at a time in scratch copies, beside a copy without one that passes:

| Mistake | What fails |
| --- | --- |
| A shorter walk keeps the deeper stops of the last one | Unit test of the paths, and 15 tests of names |
| A failed walk keeps the last path | Unit tests of the paths |
| The walk on side 1 writes into side 0 | Unit test, 47 tests of names |
| The leaf is always taken from side 0 | Unit tests, the recorded operations, two rename tests |
| The last child of a node loses the limit that it inherits | Unit tests, two tests of walks, three of collapses |
| A cursor remembers the end of the last item of another walk | 21 file tests, unit test |
| A cursor remembers what stopped another walk | Unit test, **written after nothing else had caught it** |
| A read that fails in the search for the source of a tree error counts as damage, or as a mistake of the plan | `a_failed_read_decides_nothing_about_a_lookup`, **written after nothing had caught either** |
| The same for a rule between names, inodes and counters | `failed_reads_leave_wrong_counters_open`, and the stack test of failures |
| The same in the allocator | Three tests of owners |
| A failed check is not forgotten once it is explained | `contradictions_of_a_plan_stay_in_the_plan`, **extended after nothing had caught it** |
| An operation begins with what the last one found | 7 tests of names |
| A copy of a path in the frame of each walk | Four stack tests |
| The empty notes have a byte that is not zero | `stack_use_of_new_memory` |
| Any new entry of the second probe is missing | [`test_run.py`](../tools/kcore1_probe/test_run.py), for each of the 16 |

There are two places that forget a failed check. Taking away one alone changes nothing.

### Corrections to 1d

The review looked at `06ea086`. The new checks ran on that core before anything changed in it.

| Point | At `06ea086` | Now |
| --- | --- | --- |
| **F1.** A `FileWork` or `FileSpace` that served a volume without digests | **Reproduced.** A written item may have more than 64 blocks there. Left in a slot, it made the next change of a mapping on a volume with digests panic: "range end index 552 out of range for slice of length 544", also with nothing to put in. 64 blocks passed. **`cfe1637` does the same,** so it is older than this step. The Linux host has one `FileWork` for each volume and could not get there | Only [parts in use](../core/src/format2/files.rs) are given to the tree. [192 runs](../platform/simulator/tests/format2_files/modes.rs): four slots, 64, 65 and 70 blocks, no, one and two parts and the cut of an item, both commit orders, both kinds of memory. Each gives the result, the bytes and the recovered contents of a new memory |
| **F2.** `Work::new` with too few pages | **Reproduced** with exactly 17: refused, but the notes had changed. Any other length and `FileSpace` were right | The notes change after the last page is taken. [Every length](../core/src/format2/mutate/tests.rs) from 0 to 18 with new and used notes, and 0 to 19 for `FileSpace` |
| **T1.** The recovery of the recorded runs | **A gap.** It recovered a second run that gave each call a plan of its own | The run itself leaves its durable bytes when its commit returns, and again after the checkpoint. Each is recovered from the bytes alone. The old core agrees with the new one |
| **T2.** A try after a failed read | **A gap.** The plan was dropped after the failure | Both attempts are measured, each alone. No core changed for it, and `06ea086` gives the same outcomes |
| **T3.** `Work` and `FileSpace` in the measurements | **A gap.** Only a `Workspace` or `FileWork` was measured | [Above](#results-1): four rows in bytes, and a probe with 12 entries |
| **D1.** The times | **Wrong.** They were elapsed times of a build that no commit has | Measured again and named. They do not say what this page said |

**What is recovered.** 3,885 of the 5,055 recorded runs, in three configurations. The other 1,170 start from a damaged block. They ask who is to blame, and have no recovery. 2,055 of the runs commit and are recovered twice, and 1,830 have nothing to commit or are refused and are recovered once: 5,940 recoveries. Each run that commits is one transaction, one after the state before it. The references
for the operations themselves are unchanged, byte for byte. They still have the old history with separate plans, as one of their fields.

**Another history is not enough.** `separate_plans_leave_another_history` runs two scenes both ways. Their names agree at the end. The transactions do not: one against five for the scene with many operations, and one against four for the files without names. With the recovery of separate plans put back, the check of the sequence
fails. Without that check, the hashes of the three scenes with several changes fail in all three configurations. In the scene with many operations even the whole state is equal. There, only the number of the transaction tells.

**What the second attempt gives.** 127 of 227 failed reads on tall trees leave a plan in which the same call then gives the result and the state of a run without a failure. After the other 100, the operation had begun to change the plan. Then the next call is refused as `Unfinished`, without a read, and so is the commit. Of 36 failed reads of the
committed state, 21 were in a damaged group: the second attempt asks again, finds the damage and stops the group. 11 were mistakes that only the plan has: the second attempt says the same, and the group goes on. After 4 the plan was `Unfinished`.

**Put in on purpose,** beside controls that pass:

| Mistake | What fails |
| --- | --- |
| The lengths of all four slots are asked for again | `a_long_item_of_another_volume_is_no_part` |
| The notes change before the last pages are taken | `too_few_pages_change_nothing` |
| Separate plans are recovered in the place of the run | `operations_do_what_they_did_before` |
| No second attempt, the failure at another read, no case that asks the committed state | `a_failed_read_can_be_tried_again`, for each |
| A failed read of the committed state counts as damage, or as a mistake of the plan | The same test |
| Any entry of the third probe is missing | [`test_run.py`](../tools/kcore1_probe/test_run.py), for each of the 12 |

The cut of an item asks for its second part through the same function now. Taking back that line alone changes nothing, because both parts are in use there.

### To repeat it

```sh
# The release stacks. Once for each toolchain.
cargo +1.101.0 test --locked --release -p astrafs-simulator --test format2_resume --test format2_names \
    --test format2_files --test format2_orphans --test format2_fsck stack_use -- --nocapture
# The kernel's flags, with a tree configured as in KCORE1c.2 and new output directories.
export RUSTUP_TOOLCHAIN=1.101.0
python3 -I tools/kcore1_probe/run.py LINUX_TREE NEW_DIRECTORY
python3 -I tools/kcore1_probe/run.py --namespace LINUX_TREE ANOTHER_NEW_DIRECTORY
python3 -I tools/kcore1_probe/run.py --supplied LINUX_TREE A_THIRD_NEW_DIRECTORY
# Elapsed times. Run nothing beside them.
cargo test --locked --release -p astrafs-simulator --test format2_names times:: -- --ignored --nocapture --test-threads=1
```

### Limits of 1d

- High-water marks of the tested paths and partial sums, on x86-64. Other architectures run the behavior tests and have no numbers of their own here.
- `Files` shares the paths and got smaller, but its own frames are above the limit, as are reclamation and recovery. A symlink is in both and meets the limit.
- The host's callbacks, its page allocator and its device come on top.
- FSCK is offline and not in these numbers.

## What comes next

Each step is a PR of its own. The order can change when a number says so.

| Step | Contents | It is done when |
| --- | --- | --- |
| **1b. Commit lists.** [Done](#kcore1b-a-commit-without-lists) | The two arrays of 4,000 bytes become one list of the caller, in home order without a recursive sort. No other change of the journal | The commit takes less than 2,048 bytes in this harness, with the same writes, flushes and crash results |
| **1c.1 Format 2 alone.** [Done](#kcore1c1-format-2-alone) | The older formats leave the source. This took the place of a feature that is on by default | Format 2 gives the same images, reports, traffic and exit codes, and the properties that only old suites tested are tested on format 2 |
| **1c.2 The kernel's build.** [Done](#kcore1c2-the-kernels-flags) | Edition 2024 with the flags [below](#decisions-of-2026-12-30). The probe as a documented manual run, and its tests in CI | The core of 1c.1 compiles with the kernel's flags, and the report is on this page |
| **1d. Paths and namespace.** [Done](#kcore1d-paths-and-names-in-little-stack) | No path by value. Large frames of the editor split. Buffers initialized in place | Each chain meets the [limits below](#decisions-of-2026-12-30), and no frame is above 2,048 bytes |
| **1e.1 Recovery and reclamation** | Their tables go to caller storage. Failure of each reservation is tested. The panics that are left are reviewed | The same, plus a failure at each reservation leaves a state that is known, and no input can reach a panic |
| **1e.2 File operations,** before 1f | Less stack for writes, preallocation, zeroing, punching and truncation, with their failures and second attempts. They take 7,443 bytes now, and 7,542 at the last measurement | Each meets the same limits, also in pages of the host |
| **1f. More reads** | Seeks, scans, summaries and bitmaps return for each read, with this contract | The tests of this page for each of them, and the same traces as before |
| **1g. Preparation** | An operation can wait in the middle of a plan | A plan that waits and is then stale changes nothing. **Decision before it:** one waiting operation for each group, or several |
| **1h. Ordered writes** | Requests for writes and phase-tagged flushes, first beside the synchronous writer | The simulator controls each one. The crash suites run on both and agree. **Only then** a writer switches |
| **1i. Checkpoint and recovery** | The same for these | The same crash suites, with a restart at each step |
| **1j. Digest design** | The answers to the open points above | A written design, checked against the kernel that KERNEL1 will use |

No kernel module and no bindings belong to KCORE1. They are KERNEL1, after RFC1.

## Decisions of 2026-12-30

The owner made these three for the next steps.

**1. The core numbers lookups and instances.** One static `AtomicU64` serves the whole program, in [`view.rs`](../core/src/format2/view.rs).

- The numbers only tell lookups and writers of one program apart. They have no order and no meaning, and never reach a device. Each kernel module or process has its own counter.
- `Relaxed` is enough for that: `fetch_add` gives every caller another number. It orders no other memory.
- An instance takes a number when it is made, and a lookup at its first home request. Later reads take none. A lookup from pins alone takes none.
- **Uniqueness has an assumption:** the counter does not wrap. `fetch_add` would go from 2^64 - 1 to 0 without an error. At a billion numbers a second that takes 584 years. Before anyone claims that numbers are always
  unique, the end needs a defined behavior.
- Many cores that start lookups share one cache line. AFS-CONC4 or AFS-PERF5 measures that.

**2. The core and the probe use Rust edition 2024.** With the kernel's flags and `--edition=2021`, rustc 1.101.0 reports 33 errors: 32 times "let chains are only allowed in Rust 2024 or later", and E0597, "`found` does not live long
enough", once. With `--edition=2024` in its place, it compiles. The rest of the line was the same for both. The script takes it from the kernel's `.rust_minimal.o.cmd`, removes `--cfg MODULE`,
`-Zcrate-attr=no_std` (the core says so itself), `-Dwarnings`, and the crates and outputs of the sample, and sets `RUSTC_BOOTSTRAP=1` as the kernel does. Step 1c.2 has to build this way. The edition of the kernel's own crates stays as it is.

**3. Provisional limits for the stack.** The caller supplies the page, and a lookup that waits has no frame. FSCK is offline and has its own ceilings.

| Limit | Value | Meets it now | Above it |
| --- | ---: | --- | --- |
| One complete call chain of the core, for each invocation | 4,096 | Waiting lookup 1,440. **Commit 1,872.** Checkpoint 2,016. Synchronous lookup 2,448. **Namespace 4,032** | Orphans 7,245. Files 7,443. Recovery 9,891 |
| One frame, with the kernel's flags | 2,048 | All of the lookups, the names, the checkpoint and the commit | The recovery inside the probe's 4,016. `mkfs::group_block` 4,256, formatter only. Files and reclamation are not in a probe |
| State of a waiting lookup | 640 | 592 | - |

The chains are the measured high-water marks of the [stack section](#stack), the larger of two compilers. They were updated by KCORE1d and do not prove that a chain fits. In the kernel's build the largest known sums are 3,616 for the synchronous lookup, 3,984 for a name and 4,048 for a symlink, both in pages of the host.
Tighter ceilings stay: 1,680 for the waiting lookup, 1,880 for a commit, or 2,040 if its inode leaf has extents, 2,100 for the checkpoint and 3,550 for the synchronous lookup. KCORE1d adds 4,096 for each operation on names. The basis of 4,096 is a simple division of the kernel's 16 KiB, which VFS, writeback, reclaim and the block layer share with an adapter. The limits have
to be looked at again with real callers in the selected kernel, above all chains that start in reclaim.

**Still open:**

- **The kernel** to build for. `v7.4-rc7` was the newest tag on 2026-12-30. KERNEL1 should name a release.
- **The boundary** between C and Rust stays provisional until RFC1.

## Corrections after the reviews

The first review of PR #61 looked at `9fda562`, and the second, T2a, at `f1e2e33`. Each point was reproduced there before the change.

| Point | At `9fda562` | Now |
| --- | --- | --- |
| **F1.** A `Now` that the host kept had an old answer of the device | A lookup from pins gave its result on a failed device. A completion with damaged bytes blamed the group (`Structure`). Even a new `Now` missed a failure inside a run | `Now` borrows the device and asks at each step. All of these are `Stopped` |
| **T1.** The random schedules never ran a checkpoint | 716 commits, 0 checkpoints. The guard asked for the first pin to be absent, and nothing could remove it. "At once" counted lookups without a read, not two that wait | 432 checkpoints with work. During 160 a lookup waited for a read that was not served yet, and during 196 for one that was. Separate counts and names |
| **T2.** The stack probe dropped relocations to a section and took addresses for calls | 8 instead of 1,040 bytes, and 3,088 instead of 8, in the two cases of the review | Both are right, and unknown edges are reported. The earlier 18,384 for a create, and the other sums, are withdrawn |
| **T2a**, second review, at `f1e2e33`. A recursive call could hide the next call | A function whose base case came first in the code lost every call after its call of itself: 16 instead of 1,048 bytes. The script used an answer about that function that was not final | The same result for both orders of the code. **No number of the core changed:** the report for the same kernel tree is identical, and so are the sums, edges and cycles of all 396 functions |
| **D1.** This page | Two rows of the trace had the wrong state. `View::settled` was listed as public. The commit fixture was described with the extents of the recovery fixture | Corrected above |
