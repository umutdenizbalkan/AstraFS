# AFS-HARDEN4 Linux boundary audit

This review covers the AstraFS code that owns regular images, serves FUSE
requests and tests shared mappings. It includes the Linux receive and reply
paths in the locked dependencies. It makes no change to on-disk bytes,
commit order or the [sparse seek policy](harden2.md#sparse-copy-correctness).
Keep using private disposable images.

## Findings and changes

### Receiving a request

In [fuser 0.16.0](https://docs.rs/crate/fuser/0.16.0/source/src/channel.rs),
the receive path passed a pointer derived from a slice's `as_ptr()` to
a system call that fills the buffer. Casting the result to a mutable pointer
does not grant permission to write through it under the
[Rust slice contract](https://doc.rust-lang.org/std/primitive.slice.html#method.as_ptr).
This was a source review finding. No runtime corruption was observed.

The [Linux manifest](../platform/linux/Cargo.toml) pins fuser 0.20.0 and
nix 0.32.0. In these sources the session owns a zero-initialized, aligned
receive buffer. [Channel::receive](https://docs.rs/crate/fuser/0.20.0/source/src/channel.rs)
passes a mutable slice to [nix::unistd::read](https://docs.rs/crate/nix/0.32.0/source/src/unistd.rs),
which uses `as_mut_ptr()` and the supplied length. The descriptor is
borrowed for the call. The request parser sees only bytes actually received.

The new FUSE trait requires a thread-safe, `'static` server. The
[server](../platform/linux/src/mount/callbacks.rs) holds configuration and
a channel sender plus a bounded read reply registry. A scoped dispatcher borrows the adapter. No lifetime
extension, leaked session or raw session pointer is needed.

### Dependency scope

The [locked](../Cargo.lock) Linux build uses the userspace FUSE path
without libfuse. The adapter does not enable passthrough. The event loop accepts requests from the local
kernel. fuser and its decoding dependencies handle protocol framing.
The adapter checks the values it consumes, including signed offset range,
open access, names, sizes and handle identity. The kernel and mount helper
remain trusted. The adapter uses nix for effective user and group IDs
and libc constants. The tests additionally borrow descriptors for sparse
seeks and use directory-relative rename and FIFO creation.

The [FSTESTS1 harness](fstests1.md#harness-design) preloads a test-only C
library, [mount-source.c](../platform/linux/fstests/mount-source.c), into
the daemon it starts. The library wraps libc `mount()` and replaces the
source string `astrafs`, or the [one of a session](format2-mount.md#which-mount-is-ours) of
format 2, with the image path for FUSE mounts, so fstests can
find its mounts. It also wraps `open64()`: when the daemon opens
`/proc/self/mountinfo`, it gets a copy in memory with the original source, which
a format 2 mount needs to find itself. It keeps that one string, reads no request or reply buffers and
passes every other call through unchanged. Cargo never builds it. The
harness installs it only in disposable test environments, never with the
image CLI. [Linux CI](../.github/workflows/linux.yml) checks its syntax and
header. Any product fix belongs in the mount's own source option.

The [PERF1 example](../platform/linux/examples/perf/main.rs) uses safe nix
wrappers for filesystem type and cache advice on a borrowed file. Its
dev-only rustix 1.1.6 dependency adds the time feature for a process CPU
clock. The call returns a value and retains no application memory.
The optional counters hold integers, timestamps and up to 1,024 phase
samples by default. Under `commit-experiments`, [PERF4](perf4.md)
bounds the trace at 5,120 entries to check all barriers in a 1,024-write
trial. One process measures one image at a time. The queue stores
admission counts on owned tickets and collects timing values after
replies. Its decision runs under the existing mutex with no new I/O,
FFI, unsafe operations, borrowed buffers or changes to reply ownership. [PERF2](perf2.md) takes the sample lock after the device flush
returns. The mapping timer owns no buffer and ends before backing I/O.
The worker timer travels in the existing owned job. The experimental
publisher retains immutable input and exclusive journal access until drain
or abandonment. The mount never calls it. No new FFI is involved.
[PERF6](perf6.md) adds `fdatasync` through the standard library's safe
`File::sync_data`. It adds no dependency, FFI or unsafe operation.

[PERF3](perf3.md) moves a counter guard through the existing read closure.
Only the winner of the original ticket can time a reply. The counter
guard carries no reply, reference or data buffer. It drops after reply
timing or when work is discarded. The sampler waits outside service code.
The writer admission handshake and worker guard lifetime are unchanged.
The example runs util-linux fincore on its private image with explicit
arguments outside timing. Queue requests own their blocks. One scoped
server borrows the session through drain. Cancellation can remove only a
queued block and disconnected receivers cannot revoke active work.
No new unsafe code, pinning, FFI or dependencies were introduced.

[CONC3](conc3.md) keeps a blocked write with its producer. Only a shared
registration with order, deadline and one terminal error enters the waiter
list. The cancellation key borrows the queue and cannot outlive it.
Withdrawal, admission and sealing use the same mutex. No raw pointer,
FFI, dependency or unsafe exception was added. The worker keeps both
completion senders until the sealed work completes, even across shutdown.
A [held install test](../platform/linux/examples/perf/targets/queue/tests/fair.rs)
checks that the queue remains accessible during device I/O.

[READ1](read1.md) adds a separate example and one opt-in library feature.
Default builds keep worker admission, guard lifetime, reply ownership and
buffer lifetimes exactly as audited above. With `deferred-admission`, the
[dispatcher](../platform/linux/src/mount/readers.rs) keeps each read's
admission receiver instead of waiting on it. It holds at most one per
worker in capacity reserved at start. It collects them all, with no session
guard held, before it asks for the exclusive guard. Workers still take
their guard before confirming, confirm even when refused, and keep guard
and buffers through the single reply attempt. Dropping the dispatcher drops
uncollected receivers. The scoped joins still drain every admitted read
before the final sync. The feature adds no FFI, dependency, unsafe code or
lint exception. [Dispatcher](../platform/linux/src/mount/readers/tests.rs)
and [reply](../platform/linux/src/mount/callbacks/tests.rs) tests cover
writers behind pending admissions, interruption, client and dispatcher
loss, refused admission, group isolation and teardown. The candidate was
[rejected](read1.md#decision) and stays off by default.

The READ1 example forbids unsafe code and adds no FFI or dependency.
It shares the PERF cache conditioning and access plans by module path,
so `reads3` keeps its contract. It uses the existing nix advice
wrapper, the rustix process CPU clock and util-linux fincore with explicit
arguments outside timing. Mounts go through the public `mount` and
`mount_groups` entry points. Each mounted case disables recursive cleanup,
requests unmount and joins the daemon on every path. [Tests](../platform/linux/examples/read1/run.rs)
inject a failing workload and a refused mount and then verify the image.
Counters remain process-wide. The example samples them only after
`await_replies` and never resets them per group.

The timed callback owns the original command and still passes its owned
bytes through the same channel. The example creates its own temporary directory, disables
recursive cleanup while a mount might be live, requests unmount and joins
the server before offline checking. No portable dependency, descriptor
ownership transfer or unsafe exception was added.

The portable core has no external dependencies. The Linux build also trusts
libc bindings, platform synchronization, generated decoding code, build
scripts and proc macros. The separate fuzz workspace links the native
libFuzzer runtime. This pass reviewed the interface contracts in use.
Full audits of these implementations and their supply chains remain outside
its scope.

### Linux checker cancellation

[TOOLS2](../platform/linux/src/cli/helpers.rs) enables the reviewed
`signal` feature of nix 0.32.0. Only the single-threaded helper blocks
SIGINT and SIGTERM during diagnosis. It saves the thread mask, uses an
owned nonblocking close-on-exec [SignalFd](https://docs.rs/nix/0.32.0/nix/sys/signalfd/struct.SignalFd.html)
and restores the mask on success or returned error. No asynchronous
handler accesses Rust memory. The read-only scanner borrows the descriptor
and owns the locked image. Both drop before reporting. A blocked read
must finish before cancellation is observed. The helper never hands a
writable device to the checker.

The unit test raises signals on its own masked thread. The [mounted
test](../platform/linux/tests/mounted/backing.rs) uses the safe nix
`kill` wrapper only on its own unreaped child during a held read.
The dependency version, five test-only mapping exceptions, portable
core and mount signal policy are unchanged. Linux CI checks the updated
feature list and both new executable unsafe bans.

### Reserving lookup pins

A successful create needs a user open and an independent lookup pin. With
one free core slot in a deliberately saturated test, the old adapter returned
`EMFILE` after advancing the journal sequence from 2 to 3. The normal
[workspace](../platform/linux/src/workspace.rs) has headroom for 256 opens,
512 pins and one temporary handle. This test consumed that headroom directly.

The [capacity check](../core/src/fs.rs) now covers both available slots and
remaining serial numbers before create. The adapter keeps exclusive access
through publication and both opens. For a hard link it first checks either
the existing lookup count for overflow or room for a new lookup and pin.
[Tests](../platform/linux/src/mount/tests.rs) require unchanged journal state
and namespace on refusal, then successful reuse when capacity returns.

## Ownership and cleanup

| Boundary | Ownership and initialization | Completion and failure |
| --- | --- | --- |
| [Image descriptors](../platform/linux/src/image.rs) | An owned `O_PATH` descriptor pins the checked regular inode while procfs reopens it. The raw descriptor number is used only while that file lives. New images use exclusive creation. | The opened file holds the shared inspection or exclusive writer lock. Drop attempts unlock, then closes the descriptor. Earlier failures drop local files. Locks are advisory. |
| Image transfers | Positional reads borrow a whole initialized block exclusively. Writes borrow immutable bytes. The last local writer refreshes the stamp if the write counter still matches. | Exact transfers finish before returning. Discard output on error. A failed shared read latches failure. A later success cannot clear it. A failed sync may have persisted bytes. |
| Names and writes | The event loop copies raw names and payloads before returning to fuser. It checks lengths before reserving storage. Checked offset conversion precedes dispatch. | One event loop hands owned commands to one dispatcher through a zero-capacity channel. A waiting sender may own the next command. The negotiated write cap is at most 128 KiB. Allocation failure in these copies returns `ENOMEM`. |
| [Reads](../platform/linux/src/mount/readers.rs) | Four workers each own 4096 scratch bytes and at most 1 MiB of logical output. No request slice crosses the handoff. Each read takes a shared guard before admission. With the opt-in `deferred-admission` feature, the dispatcher collects those admissions before its next exclusive guard instead of after each handoff. | Only the successful byte count is exposed. The guard pins the handle, mapping and physical blocks through the reply attempt. EOF, short reads and errors cannot return leftover bytes. |
| [Pins and handles](../platform/linux/src/mount.rs) | Open handles are checked against inode and kind. Forget drops the last lookup pin independently of release. Directory snapshots own names and cookies. | Temporary truncate opens are closed even on a failed truncate attempt. A poisoned session rejects further filesystem use. Remaining session storage is discarded on teardown. |
| Delayed writes | Kernel-marked cache writes use the target inode pin. Ordinary writes require the matching handle. Writeback may use the pin for a partial-page read through a write-only open. | A missing pin fails with `ESTALE`. Guessed handles cannot redirect the operation. |
| [Replies](https://docs.rs/crate/fuser/0.20.0/source/src/reply.rs) | The original request ID and one consuming reply travel together. The channel retains the device through a shared owner. Linux sends borrowed buffers synchronously through `writev`. | Dropping an unsent reply attempts `EIO`. A send error is logged inside fuser. The adapter cannot infer delivery or roll back a commit. Forget requires no reply. |
| Shutdown | The server owns the sole command sender. The dispatcher owns the read sender. No session guard is held while waiting for channel input. | On normal exit or transport error the dispatcher finishes accepted work, then scoped workers drain before the backing image is dropped. Only normal exit attempts the final sync. |

[CONC2](conc2.md) shares an owned descriptor across group writers.
A permit borrows the volume and each live session borrows its permit
exclusively. The backing object holds the advisory lock until its last
owner drops. Each group has separate storage, handles, reply channels
and scoped workers. No request or reply is redirected between roots.
The [multi-root launcher](../platform/linux/src/mount/groups.rs) splits
the existing fuser mount call into session creation and event processing
so all handshakes precede dispatch. Dropping a staged session releases
its mount. In-flight operations complete before their permits are freed.
[Shared errors](conc2.md#durability-and-shared-errors) stop peer access,
including cached directory reads. No new dependency, raw descriptor
operation or unsafe exception was introduced.

The opt-in [format 2 mount](format2-mount.md) has a server of its own and
shares only the image descriptor with the older mount. The
[callbacks](../platform/linux/src/format2/server.rs) copy names, targets and
write payloads, with their lengths checked first, before they hand an owned
job to a zero-capacity channel. A fixed number of scoped threads take the
jobs. Each job owns its reply and sends it once. If a job drops, its reply
sends `EIO`. A read copies into the buffer of its thread under the shared
lock of the group. The reply borrows that buffer and goes out on the same
thread before the next job. A request that the buffer cannot hold is refused, and
a request with a failed block sends the error and no bytes. So no block of the cache or the image leaves the
lock, and the older rule that a guard covers the reply attempt is not needed.
Joining the threads drains accepted jobs before the last checkpoint and
before the image closes. All threads exist, all groups are mounted and every session has
shown that it works before
the first thread [takes a job](format2-mount.md#start-of-the-groups). A request that comes
earlier waits in the thread of its session and still owns its reply. If the start fails, the reply
drops, and that is `EIO`. The one exception is one `statfs` of the mount's own child process before the admission, which
the session answers with zeros at once. No thread of the server waits for an answer of the server,
because the kernel could then never end the process. The child gets the path of the mountpoint, runs
the same program and reads nothing else. fuser 0.20.0 allocates its receive buffer in its own
thread and cannot report a failure there. There is no new dependency, FFI, unsafe code, lint
exception or pin. The mount [unmounts by itself](format2-mount.md#which-mount-is-ours) and keeps the
library from doing so. For this it holds an owned copy of the `/dev/fuse` descriptor of each session, made with
`try_clone_to_owned`. It only polls that copy, never reads or writes it, and drops it in `destroy` or with the
group, so no request can go to it. It knows its mount by a source of its own with
64 random bits from `/dev/urandom`, given to the library as `fsname`, and ends a connection through its control file only
if that still belongs to this source or to the living descriptor. The `poll`, `mount`, `process`, `signal` and `user` features of nix 0.32.0, which fuser enables
already, are now also named in the manifest for the safe wrappers of `poll`, `umount2` and
`waitid`. An unmount without privileges runs `fusermount3` as the library does, with the path as one argument
behind `--`. Its [tests](../platform/linux/tests/format2_mount/recorder.rs)
serve the file below an image with fuser's safe interface.

There is no registered DMA buffer or asynchronous storage operation in this
path. [PERF1](perf1.md) measures command handoff and the allocation and
copy of the write buffer together. [HARDEN5](harden5.md#read-cancellation) lets an interrupt take
one pending read reply by request ID under a per-mount mutex. The worker
keeps a slot ticket until it drains. The mutex is released before sending
or dropping the reply. No borrowed buffer enters this registry. There is
no interrupt rollback for a mutation. A lost reply can
leave a reference until teardown if no release or forget follows. An
indefinitely blocked syscall can still stall shutdown.

## Five test-only operations

Since AFS-POSIX1 the [attribute tests](../platform/linux/tests/format2_mount/attributes.rs) of the format 2 mount include the same
file for one mapping and an `msync`. No operation was added, and the CI check has not changed.

Only the [private mapping guard](../platform/linux/tests/format2_mount/mapping.rs)
uses explicit unsafe Rust. The sparse tests own the file exclusively for
modification. In HARDEN5 they can shrink a mapped file while retaining
both disjoint marker pages. Workers hold separate guards. No Rust reference
into those pages is created. No access to a truncated tail is allowed
until regrowth and join. The guard is neither copyable nor shared between threads.
[LINUX2](linux2.md#combined-sparse-schedule) reuses it through the sparse
module for a combined schedule and an `msync` failure test, without new
unsafe code. Its second guard is created and dropped inside a scoped
thread. Every store, sync and tail read finishes before a resize starts.

| Operation | Checked contract |
| --- | --- |
| `mmap` | Require a regular file of the fixture length. Offset zero is aligned. The kernel selects the address. Reject `MAP_FAILED` before taking ownership. The guard handles a null address without dereferencing it. |
| `write_volatile` | A compile-time check keeps the marker inside the nonempty region. Each writer touches its own marker on a retained page. Volatility grants no synchronization or durability. |
| `read_volatile` | HARDEN5 reads a fixed in-range tail byte before shrink and after regrowth and thread join. No store or resize races the load. The original mapping remains live. |
| `msync` | A shared borrow keeps the original aligned region alive until the synchronous request returns. Propagate the OS error, including `ENOSPC`. The mapping can outlive the file descriptor. |
| `munmap` | The sole owner releases the original address and length once on drop, including early return and unwind. A cleanup error fails the test unless it is already unwinding. |

See [mmap and munmap](https://man7.org/linux/man-pages/man2/mmap.2.html)
and [msync](https://man7.org/linux/man-pages/man2/msync.2.html). Do not reuse
this fixture for a concurrent truncate that can remove the page being touched.
The mounted cancellation fixture also uses the existing safe nix wrapper
for random-access advice and a child process that reads a private file.
The punch test uses nix's borrowed-descriptor fallocate wrapper. The locked
dependencies and features are unchanged.

## Enforcement and evidence

Cargo forbids unsafe code in all core, simulator and fuzz package targets.
The Linux library and executables retain crate-level bans. Linux integration
tests deny unsafe code by default. Each reviewed operation has a local lint
expectation, a reason and a safety comment. Stale expectations fail the build.

[Linux CI](../.github/workflows/linux.yml) checks crate roots, package policy,
the test exception inventory, core dependencies and resolved Linux fuser,
nix and rustix versions and features. The source inventory is a review aid. The
compiler enforces the lints on compiled code. The dependency check covers
the listed Linux configuration. It does not certify external macros,
transitive crates, the compiler, the kernel or the mount helper.

- [Group writer tests](conc2.md#verification) cover reservation, independent
  unmount, shared failure and late completion. CI also runs the concurrent
  [library example](conc2.md#library-example).
- [Callback tests](../platform/linux/src/mount/callbacks/tests.rs) reuse the
  input buffer before a blocked command proceeds, verify raw names and size
  limits, then check ordered read, truncate and cleanup after a serving error.
- [Mapping tests](../platform/linux/tests/mounted/sparse.rs) reject incorrect
  lengths and read-only descriptors, check the mapping across writer close
  and verify its removal through procfs after an early error. The [LINUX2
  lower fixture](../platform/linux/tests/mounted/lower.rs) stops its session
  before removing its directory. Each test unmounts AstraFS and waits for
  the daemon before checking its exit status.
- [Mounted tests](../platform/linux/tests/mounted.rs) exercise both cache
  modes, sparse copies, delayed and ambiguous sync errors, daemon loss and
  reversed backing replies. The [backing fixture](../platform/linux/tests/mounted/backing.rs)
  explicitly unmounts and joins the test session, checking the result.
- In a separate working copy, removing the core ban, weakening the package
  lint, adding a test override, removing an expectation and enabling libfuse
  each failed the policy check. The compiler rejected an unsafe declaration
  in the core, a simulator test and the mounted test outside the guard.

On Linux with Rust 1.100.1, 183 workspace tests passed in each of debug
and release, plus ten guide tests. All 16 mounted tests passed separately
as UID 1000 on Linux 6.12.117 with a disposable ext4 backing filesystem in
a four-vCPU guest. The core built for bare-metal x86-64, AArch64 and
RISC-V. These runs establish no hardware durability or throughput claim.

Run the [workspace checks](README.md#verification), then on Linux with FUSE 3
and procfs run the mounted suite and inspect the locked feature graph.

```sh
cargo test --locked -p astrafs-linux --test mounted -- --ignored --test-threads=1
cargo tree --locked -p astrafs-linux -e normal,build -f '{p} {f}'
```

Before accepting untrusted images or starting a kernel port, review changes
to these boundaries and complete the applicable [release checks](production-readiness.md).
Kernel folio lifetimes, reclaim, sleep context and future asynchronous buffer
registration require their own evidence.
