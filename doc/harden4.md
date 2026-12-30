# AFS-HARDEN4 Linux boundary audit

This review covers the AstraFS code that owns regular images, serves FUSE
requests and tests shared mappings. It includes the Linux receive and reply
paths in the locked dependencies. It makes no change to on-disk bytes,
commit order or the [sparse seek policy](harden2.md#sparse-copy-correctness).
Keep using private disposable images.

> **Updated on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the mount of the older formats, its readers, its registry of
> interrupts and its writeback mode, and the examples PERF1 to PERF4, CONC3 and READ1. Their part of this audit is [in the last revision that
> has them](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/doc/harden4.md). The dependencies, their versions and their features have not changed, and no unsafe code, FFI or lint exception was added.
> The five mapping operations moved to the tests of the format 2 mount without a change.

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
[server](../platform/linux/src/format2/server.rs) holds configuration and
a channel sender. Scoped threads borrow the group that they serve. No lifetime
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

The [`matched` example](../platform/linux/examples/matched/main.rs) forbids unsafe code. It uses the safe wrappers of nix for cache advice and
of rustix for the processor clock, whose `time` feature is a dependency of the examples and tests only. It gives the same calls to each mounted file system and shares no memory with a server.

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

The unit test raises signals on its own masked thread. The dependency version, five test-only mapping exceptions, portable
core and mount signal policy are unchanged. Linux CI checks the feature list and the unsafe bans of both executables.

## Ownership and cleanup

| Boundary | Ownership and initialization | Completion and failure |
| --- | --- | --- |
| [Image descriptors](../platform/linux/src/image.rs) | An owned `O_PATH` descriptor pins the checked regular inode while procfs reopens it. The raw descriptor number is used only while that file lives. New images use exclusive creation. | The opened file holds the shared inspection or exclusive writer lock. Drop attempts unlock, then closes the descriptor. Earlier failures drop local files. Locks are advisory. |
| Image transfers | Positional reads borrow a whole initialized block exclusively. Writes borrow immutable bytes. The last local writer refreshes the stamp if the write counter still matches. | Exact transfers finish before returning. Discard output on error. A failed shared read latches failure. A later success cannot clear it. A failed sync may have persisted bytes. |
| Names and writes | The session thread copies raw names, targets and payloads before it returns to fuser. It checks lengths before it reserves storage. | An owned job goes to a fixed number of threads through a channel without capacity. If the copy gets no memory, the answer is `ENOMEM`. |
| [Reads](../platform/linux/src/format2/server.rs) | Each thread owns one buffer. A read fills it under the shared lock of the group. No slice of a request or of the cache leaves the lock. | The reply borrows the buffer of its thread and goes out before the next job. A short read or an error gives no left-over bytes. |
| Lookups and open files | The [tables](../platform/linux/src/format2/engine.rs) count the kernel's references and open files, each up to [its limit](format2-mount.md#use). | A create reserves its place before it changes the volume. A handle that is unknown gives `EBADF`. |
| [Replies](https://docs.rs/crate/fuser/0.20.0/source/src/reply.rs) | The original request ID and one consuming reply travel together. The channel retains the device through a shared owner. Linux sends borrowed buffers synchronously through `writev`. | Dropping an unsent reply attempts `EIO`. A send error is logged inside fuser. The adapter cannot infer delivery or roll back a commit. Forget requires no reply. |
| Shutdown | Joining the threads drains accepted jobs before the last checkpoint, and the image closes after that. | [Start and end](format2-mount.md#what-a-start-can-end-with) have their own rules for a part that fails. |

The [format 2 mount](format2-mount.md) shares an owned image descriptor across its groups. The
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
path. The mount does not act on FUSE interrupts: a request that began runs to its end, also if [its caller is killed](format2-mount.md#open). A lost reply can leave a reference until the unmount. A blocked system call can still stall the end.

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

- [Mapping tests](../platform/linux/tests/format2_mount/mapped.rs) compare stores through shared mappings, truncation, regrowth and `msync` with a byte
  oracle, across a remount. The guard rejects wrong lengths and descriptors without write access.
- [Mounted tests](../platform/linux/tests/format2_mount.rs) exercise late errors, a failed device, kills, limits and the end of a mount. Each one unmounts AstraFS
  and waits for the process before it looks at the exit status.
- In a separate working copy, removing the core ban, weakening the package
  lint, adding a test override, removing an expectation and enabling libfuse
  each failed the policy check. The compiler rejected an unsafe declaration
  in the core, a simulator test and the mounted test outside the guard.

The first version of this audit: on Linux with Rust 1.100.1, 183 workspace tests passed in each of debug
and release, plus ten guide tests. All 16 mounted tests passed separately
as UID 1000 on Linux 6.12.117 with a disposable ext4 backing filesystem in
a four-vCPU guest. The core built for bare-metal x86-64, AArch64 and
RISC-V. These runs establish no hardware durability or throughput claim.

Run the [workspace checks](README.md#verification), then on Linux with FUSE 3
and procfs run the mounted suite and inspect the locked feature graph.

```sh
cargo test --locked -p astrafs-linux --test format2_mount -- --ignored --test-threads=2
cargo tree --locked -p astrafs-linux -e normal,build -f '{p} {f}'
```

Before accepting untrusted images or starting a kernel port, review changes
to these boundaries and complete the applicable [release checks](production-readiness.md).
Kernel folio lifetimes, reclaim, sleep context and future asynchronous buffer
registration require their own evidence.
