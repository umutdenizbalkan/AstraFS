# AFS-CONC1 shared reads in one storage group

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

A single mounted session can service **four file reads at once**. Writes
and namespace or handle mutations remain exclusive. All three disk formats
use the same coordination. There is no format change or new mount flag.

## What a reader sees

[FileSystem::read_at_shared](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs/io.rs) takes a shared session
borrow, a handle, a byte offset, an output slice and a private 4096-byte
scratch block. It checks the session and handle serial, denies write-only
handles and leaves the cursor alone. The shared and exclusive entry points
use the same range walker for holes, clipped tails, partial blocks and EOF.
On failure, discard the entire output.

An adapter can hold the same shared borrow across lookup, inode inspection,
directory enumeration and several positional reads. This gives it one
coherent view. In Linux the view starts when the session guard is acquired.
It covers the handle check, mapping lookup, backing transfer, copy and reply
attempt. An operation that takes a new guard can observe a later commit.
Linux can split a system call into several requests and cache or dirty pages
outside the daemon. There is no snapshot across those requests.

A shared borrow prevents the exclusive operations that could modify an
extent, overwrite its home, truncate, unlink, drop the last pin, reclaim a
block or reuse a handle slot. The guard protects the physical bytes even for
a [data-only commit](core9.md) that leaves the metadata generation unchanged.
Neither a generation check alone nor a copy of an extent list pins storage.
Open-unlinked files retain their [existing reservation](files.md#commit-and-restart)
until the last close. A reader never keeps a device address after release.

## Portable boundary and failures

The optional [SharedReadBlocks capability](../core/src/device.rs) requires
a thread-safe device with synchronous, positional full-block transfers.
The caller owns the buffers until the call returns. The portable core
uses no OS primitives, allocator or unsafe code. The shared entry point
requires byte atomics. Other targets retain the exclusive API.

The [journal](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs) permits shared file reads only on
a clean session and only inside the data range. A device error latches
`ReopenRequired` in the read phase. The failing caller gets the source error.
Readers check the latch before each transfer and again before returning a
successful result. A reader that already passed its final check may succeed.
A later completion cannot clear the failure. The next writer, sync or close
fails until reopen. Invalid handles and access errors do not poison the group.

The [Linux backend](../platform/linux/src/image.rs) uses the same locked
descriptor for simultaneous positional reads. Readers check length and the
recorded mtime and ctime before and after a transfer. A separate sticky
failure flag protects direct image users as well. These checks retain the
[existing limits](linux.md#image-ownership-and-recovery) on external changes.

## Admission and lock order

Since [HARDEN4](harden4.md#receiving-a-request), one FUSE event loop
transfers owned commands in order to the scoped dispatcher. The
[dispatcher](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/readers.rs) hands each read
to a worker through a second channel with zero queue capacity. At saturation
the dispatcher waits for a free worker. A worker releases the receive
mutex **before** taking the shared session guard.
It acknowledges admission after acquiring the guard. The dispatcher waits
for that acknowledgement before accepting another command. The event
loop can prepare the next command while waiting for the dispatcher. This closes
the gap where a later truncate could otherwise pass an accepted read.

| Operation | Admission and ownership |
| --- | --- |
| File read | One worker, shared guard, private scratch and a reusable output buffer capped at 1 MiB |
| Getattr, readdir, statfs, handle validation for flush | Dispatcher, shared guard |
| Lookup and forget, open and release | Dispatcher, exclusive guard because these change pins, handles or directory snapshots |
| Create, link, unlink, rename, resize, write, fsync and fsyncdir | Dispatcher, exclusive guard across the entire operation |

The queue mutex and the session guard are never nested. Never wait for
worker admission under a session guard. Never upgrade or recursively take a
session guard. Workers do not call back into the dispatcher. Once a writer
reaches the dispatcher, later reads cannot enter until it finishes. At
most four earlier workers need to finish. This bound assumes the device,
reply path and scheduler make progress. A blocked device can stall the group.

The exclusive guard reserves the group's only transaction, both metadata
banks, journal slots and staging buffers before editing. The
[write bound](files.md#byte-io) accounts for worst-case catalog space.
Stage all images before publication. Keep the guard through installation,
checkpoint and the live bank swap, or until failure has stopped the session.
Before publication a rejected draft can be discarded. An ambiguous failure
requires [recovery](recovery.md). A lost reply never authorizes a retry.

Today one guard covers all of the following ranks. For a future split,
acquire in increasing order and release in reverse.

1. Group admission, journal and transaction reservation.
2. Allocator and free-space state.
3. B+ tree pages and extents.
4. Directory and inode state, including pins and handles.

Within a rank order by stable object ID, deduplicate identical objects
and acquire both rename parents in that order. Drop and revalidate before
requesting an earlier rank. See [CONC2](conc2.md#admission-and-lock-order) for group admission.

## Cancellation and shutdown

Each Linux read job owns its request fields and a ticket for the original
FUSE reply. [HARDEN5](harden5.md#read-cancellation) adds a bounded reply
registry per mount. Each job has a private admission channel.
Worker completion order is independent of admission order. A disconnected
client cannot redirect a reply to a new handle. Finish the synchronous
transfer and reply only if the interrupt did not claim it, then release the guard and reuse
buffers. A lost reply does not cancel an in-progress commit. On shutdown
or dispatch error the command sender drops. The dispatcher finishes
accepted work and drops the read sender. Scoped joins drain admitted work
before releasing the backing file or attempting the normal final sync.

Backing calls remain synchronous. Forced unmount and preemption of
in-flight I/O remain outside this scope. [CONC2](conc2.md)
adds independent group writers. The tests below exercise bounded workloads and selected schedules.
They do not establish starvation freedom under arbitrary scheduling.

## Verification

- [Simulator tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files/concurrent.rs) pause
  two transfers on an unlinked file, verify distinct buffers, finish in
  reverse order and force block reuse. They compare both read APIs across
  versions 1–3 and inject an error while another completion is pending.
- [Linux image stress](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/concurrent.rs) runs four
  readers and two competing writers for 32 rounds. Every participant must
  finish each round. The 1,024 shared views check atomic cross-parent rename,
  file data and free-space accounting. The 192 mutations include truncation,
  allocation by a second inode, reclamation, extension and overwrite on
  a two-data-block volume. Reopen verifies the sequence and final bytes.
- [Worker tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/readers/tests.rs) check
  saturation, separate buffers, a waiting writer, abandoned replies, stale
  handles and draining on both normal and error exits. [Backing tests](../platform/linux/src/image/tests.rs)
  hold a short read across another reader's failure.
- [Mounted test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/backing.rs) holds two
  actual backing reads before releasing either. The lower test filesystem
  bypasses its cache for this case. It checks both physical offsets and
  replies in reverse order under both AstraFS cache modes.

Run the focused tests on Linux. The final command needs working FUSE 3.

```sh
cargo test --locked -p astrafs-simulator --test files concurrent
cargo test --locked -p astrafs-linux --lib
cargo test --locked -p astrafs-linux --test concurrent
cargo test --locked -p astrafs-linux --test mounted -- --ignored --test-threads=1
```
