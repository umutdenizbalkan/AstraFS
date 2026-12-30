# AstraFS review before AFS-LINUX1

Reviewed [CORE7 at 796c2ed0](https://github.com/umutdenizbalkan/AstraFS/commit/796c2ed0961c2dea72786fe1e5c77df2c0db40a5).
The [work checklist](TODO.md#linux-integration) tracks follow-up work.
This review covers the portable core and simulator. No Linux mount, hardware
latency or SSD endurance result is claimed.

**Recommendation.** Start with a disposable regular file on Linux.
First exercise the block contract and read-only inspection, then use an
unprivileged, owner-only FUSE mount to test the VFS contract. Keep a
synchronous, write-through reference path for comparison. Choose an async
backend or a kernel port after measuring where time goes.

## What one operation costs today

The table counts [simulator operations](../platform/simulator/src/lib.rs) using the
[CORE7 fixture](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files.rs). Repeat each row in a
fresh 32-block image with five journal slots and five image buffers. Create
a file, populate four blocks at offset zero in one call, then count just
the next operation in that same session. Offsets and lengths are bytes.

| Operation | Block reads | Block writes | Flushes |
| --- | ---: | ---: | ---: |
| Read 16 KiB at 0 | 4 | 0 | 0 |
| Create another empty file | 0 | 4 | 4 |
| Overwrite 1 byte at 7 | 1 | 6 | 4 |
| Overwrite 4 KiB at 0 | 0 | 6 | 4 |
| Overwrite 4 KiB at 1 | 2 | 8 | 4 |
| Overwrite 16 KiB at 0 | 0 | 12 | 4 |
| Write 16 KiB at 1, rejected as too large | 0 | 0 | 0 |
| Overwrite 4 KiB at 0 and call `fsync` | 0 | 6 | 5 |

For **N** changed data blocks, [commit](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal/transaction.rs)
writes N data images plus one catalog to the log, writes a descriptor,
installs N data images plus the catalog at home, then writes a checkpoint.
That costs **2N + 4 block writes**. Four flushes separate these phases.
The first mutation after reopen can add a [fence](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs).
An aligned 4 KiB overwrite therefore submits **24 KiB** to the device
interface. A host filesystem may combine or amplify that traffic. Physical
NAND writes require independent device telemetry.

[Reads](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs/io.rs) issue a synchronous call per mapped block and
copy the requested bytes out of scratch. Every edit also copies the
[metadata bank](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/catalog.rs), including the page and
inode arrays, and serializes a single 4 KiB catalog. A faster submission
mechanism alone cannot overlap these serial dependencies. Measure copying,
checksum CPU time and barrier latency separately. The catalog can fill
long before the device runs out of space.

## Three decisions before writable mounts

### Which operations may modify the image?

The [core](../core/src/lib.rs) forbids unsafe Rust. It checks geometry,
explicit little-endian fields, CRC32C, counts, graph structure and the
free/allocated partition. [Corruption tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/recovery.rs)
include malformed records with valid checksums. These checks bound many
failure modes, but CRCs cannot establish who supplied an image. Ordinary
file reads do not verify persistent per-data-block checksums.

[Header probe](v0.md) checks headers only. [Filesystem recovery](recovery.md)
can install a committed transaction during reopen. A read-only inspector
should validate the selected catalog and pending log without installing,
flushing or repairing anything. Report recovery required if the requested
view cannot safely be served. Never expose a mix of old and new homes.
Keep repair explicit and operate on a copy first.

The current [crash tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files/crash.rs) cover
612 fault cases across six operations. The control records assume ordered
successful flushes and a single persisted prefix on a torn write. Test
reordering *within* an unflushed interval separately from a device that
loses acknowledged durable writes. The latter breaks the [device contract](../core/src/device.rs).
Document what is detectable and refuse ambiguous state. No recovery algorithm
can reconstruct every lost copy. A device's [atomic write unit](https://docs.kernel.org/filesystems/ext4/atomic_writes.html)
alone cannot commit a multi-block namespace change.

An async adapter must wait for the required writes and check each result
before it acknowledges a barrier. Submission order is insufficient.
Linux [preflush and FUA](https://docs.kernel.org/block/writeback_cache_control.html)
have different scopes. Preflush stabilizes earlier completed writes. FUA
makes the flagged write durable before its successful completion. Any
optimization must preserve both obligations where required.

### Who keeps an inode alive?

[CORE7](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs.rs) keeps a zero-link regular file alive while open.
Linux [FUSE lookup references](https://libfuse.github.io/doxygen/structfuse__lowlevel__ops.html)
can outlive a name even without an open file. Track lookup counts, file and
directory opens, and in-flight operations separately. Provide inode-based
attributes after unlink or replacement. Handle forced unmount without
depending on a final forget for every inode.

CORE7 final close can fail when reclamation storage is undersized. FUSE
does not deliver a release error to the closing application. Reserve enough
space for reclamation and test fragmentation and teardown. Separate repeated
descriptor flushes from final release, file sync and directory sync.
[Linux fsync](https://man7.org/linux/man-pages/man2/fsync.2.html) on a file
alone does not generally guarantee persistence of its directory entry.

### What can a successful write promise?

For a nonempty request, let **K = min(image buffers, journal slots) − 1**.
The catalog occupies one slot. At offset **o**, the request must fit in
**4096 × K − (o mod 4096)** bytes. With K = 4, moving a 16 KiB write one
byte off alignment requires a fifth data block. CORE7 rejects it before I/O.
Negotiate a safe request size or specify splitting, errors and resulting
atomicity explicitly. A Linux system call may span several FUSE requests.
Do not extend one transaction's crash guarantee to the whole system call.

Start with [FUSE write-through](https://docs.kernel.org/filesystems/fuse/fuse-io.html).
Writeback caching can trigger reads for partial pages even through a
write-only open. CORE7 rejects such reads. Introduce an internal cache-fill
path with carefully scoped access and delayed-error reporting before
enabling that option. FUSE direct I/O and `O_DIRECT` on the backing file
control different caches.

## Where to measure Linux overhead

Treat 10 µs per read and 100k IOPS as workload examples. Compare the same
request mix, queue depth, cache state and durability contract at the backing
file, AstraFS API and mounted filesystem. Run cold and warm reads, small
random updates, sequential transfers and metadata-heavy workloads. Publish
the full environment and latency distributions alongside throughput.

| Hypothesis | Interpretation and experiment |
| --- | --- |
| Worker fallback dominates | Separate [FUSE request delivery](https://docs.kernel.org/filesystems/fuse/fuse-io-uring.html) from backing I/O. Trace [io-wq](https://codebrowser.dev/linux/linux/io_uring/io_uring.c.html), context switches and time queued in the daemon. A ring cannot remove blocking core work. |
| Direct I/O or fixed buffers remove copies | Query [alignment constraints](https://man7.org/linux/man-pages/man2/open.2.html) where supported. Misalignment may fail or fall back to buffered I/O. [Registration](https://man7.org/linux/man-pages/man2/io_uring_register.2.html) trades persistent pins for less setup. Track pinned bytes and remaining copies. |
| Polling always improves latency | [SQPOLL and IOPOLL](https://man7.org/linux/man-pages/man2/io_uring_setup.2.html) poll different stages. A sleeping submission thread may need waking. Completion polling requires a compatible path. Compare CPU time per operation and tail latency with interrupts. |
| Ring depth determines scalability | Measure actual outstanding I/O, queue occupancy and [completion overflow](https://man7.org/linux/man-pages/man3/io_uring_queue_init.3.html). Check feature support, drain completions and apply backpressure. Compare shared and local rings with CPU, NUMA and IRQ placement recorded. |
| Scheduler work is wasted | [blk-mq](https://docs.kernel.org/block/blk-mq.html) can merge adjacent requests. Compare schedulers on the same workload. [NVMe passthrough](https://codebrowser.dev/linux/linux/drivers/nvme/host/ioctl.c.html) still allocates and executes block requests. Keep it separate from the filesystem path. |
| Flash behavior explains long tails | Control drive fill, preconditioning, background traffic and discard size. Correlate spikes with queueing, flushes and device telemetry. Avoid assigning cause from latency alone. |

## Rust and concurrency

[Safe Rust](https://doc.rust-lang.org/nomicon/races.html) prevents memory
data races when its underlying abstractions
are sound. It cannot decide which logical update should win, or whether
a completion still owns a recycled block. CORE7 serializes mutations,
which limits useful queue depth. Define the consistency point for readers, lock
order for [cross-directory operations](https://docs.kernel.org/filesystems/directory-locking.html)
and ownership of buffers through cancellation before introducing parallelism.
Test interactions between rename, truncate, unlink, allocation and completion
for stale results and deadlocks.

An [unprivileged FUSE daemon](https://docs.kernel.org/filesystems/fuse/fuse.html)
keeps the AstraFS parser in userspace. Restrict the daemon's own file access
and keep its backing image outside the mounted tree. A future kernel port
has different obligations around [Rust bindings](https://docs.kernel.org/rust/general-information.html),
[sleepable contexts](https://docs.kernel.org/filesystems/locking.html), folios
and [cache ordering](https://docs.kernel.org/block/writeback_cache_control.html).
Keep these obligations in the adapter so Linux and YARM can share the core.
