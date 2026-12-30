# AFS-HARDEN1

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

This page records the original milestone. [HARDEN2](harden2.md) supersedes
the mounted sparse-seek policy below and adds Linux writeback error tests.

Use disposable, privately controlled images. The v0 on-disk format and
successful commit order are unchanged. This pass covers Linux image
admission, backing I/O errors, interrupted flushes and sparse seeks.

## Image admission

The [Linux workspace](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/workspace.rs) checks the same
validated metadata that [recovery](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs) will install.
A pending transaction supplies the catalog, even when home blocks still
describe an older namespace. Rejection happens before the replay fence.
Acceptance reuses the verified buffers. There is no second parse.

- Require at least three log slots for one misaligned 4 KiB request and
  the catalog. A [two-slot fixture](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files.rs)
  shows that a rejecting caller issues only reads and capacity queries.
- Reject any file larger than `i64::MAX` bytes. A [regular-file test](../platform/linux/tests/images.rs)
  accepts that exact limit, interrupts installation of a one-byte extension
  and verifies the entire image is unchanged after Linux refuses reopen.

Read-only inspection and unrestricted portable reopen still support these
layouts. A successful admission does not guarantee that FUSE attachment will
succeed. Replay can precede an unrelated mount failure.

## Backing file errors

The [image backend](../platform/linux/src/image.rs) checks length, mtime and
ctime on the locked descriptor before I/O and after reads and flushes.
A complete write refreshes the expected timestamps and rechecks length.
A detected mismatch or failed transfer or sync invalidates that descriptor.
Close it and inspect a copy. These checks can miss writes within a timestamp
tick or during our own write. A metadata change alone can stop the session.
The extra metadata calls have no measured performance bound.

[Descriptor tests](../platform/linux/src/image/tests.rs) limit the byte
count passed to real positional reads and writes and inject syscall results
in the test build. Exact transfers advance through short counts and retry
`EINTR`. Zero progress returns an error. A failed partial log write leaves
the old name set intact. Sync retries interruption and propagates other
errors, even when the actual `sync_all` already succeeded.

For cross-directory replacement with the old destination open, the tests
return `EIO` just after each real barrier. Each failed session rejects
further access. Reopening a separate copy for each cut gives these results.

| Last completed barrier | Durable state on inspection | Result after reopen |
| --- | --- | --- |
| Reopen fence or payload flush | Old checkpoint | Both names and allocations survive |
| Commit or home flush | Committed redo | Source replaces destination, old destination space reclaimed |
| Checkpoint flush | New checkpoint | Same replacement without redo |

A real failed sync may leave an unknown durable state. The injected errors
exercise lost acknowledgements only. In a separate [mounted test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted.rs)
another descriptor changes a free block and forces a distinct timestamp.
File and directory sync both report `EIO`. The daemon exits unsuccessfully
on unmount and no subsequent write changes the image. The test reopens only
because it controls exactly what changed.

## Interrupted flushes

[`inject_flush_cut_at`](../platform/simulator/src/lib.rs) takes a trace
index and pairs of block numbers and eight-bit sector masks. Bit zero
selects the first 512 bytes. Each selected sector comes from the latest
pending value. All other bytes retain their previous durable contents.
The simulator cuts power and discards volatile state without acknowledging
the barrier. [Device tests](../platform/simulator/tests/device.rs) check
all 256 masks and reject invalid schedules before changing stable bytes.

The [extension tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files/crash.rs) compare
the recovered bytes, names, inode IDs, sequence and free space. They try
all eight whole-block subsets and 256 correlated sector patterns for each
three-block log and home flush. The two control flushes each use all 256
masks. The [128 KiB misaligned write](../platform/linux/tests/images.rs)
fills all 34 slots and tests every subset of the three descriptor sectors
that change, including a stale interior sector between two new tags.

| Interrupted flush | Schedules | Old | New | Refused before writes |
| --- | ---: | ---: | ---: | ---: |
| Extension log | 264 | 264 | 0 | 0 |
| Extension commit | 256 | 128 | 64 | 64 |
| Extension homes | 264 | 0 | 264 | 0 |
| Extension checkpoint | 256 | 0 | 192 | 64 |
| Full descriptor commit | 8 | 3 | 1 | 4 |
| Total | 1,048 | 395 | 521 | 132 |

Refusals are conflicting control tags or invalid checksums. Leave those
images untouched. A separate chain interrupts the same redo five times,
checking recovery from a clone at each step. Every clone yields the
committed extension. The schedules include redundant outcomes and do
not exhaust combinations across blocks. Successful flushes remain honest.
Stale reads, broken barriers, hardware power loss and authenticated data
are outside this model.

## Linux seek and namespace checks

At HARDEN1, write-through reported logical data and holes for ordinary
writes. A pre-sync seek initially missed dirty writeback data in the kernel
cache. HARDEN1 returned `ENOSYS` for the FUSE seek request in writeback
mode. [Linux FUSE](https://codebrowser.dev/linux/linux/fs/fuse/file.c.html#fuse_lseek)
then uses its size-based fallback for the connection. The application sees
all bytes below EOF as data and the implicit hole at EOF, even after sync.
This conservative [seek behavior](https://man7.org/linux/man-pages/man2/lseek.2.html)
can increase the size of a sparse copy. HARDEN1 left shared writable
mappings and concurrent truncation unverified. [AFS-F01](harden2.md#sparse-copy-correctness)
showed that a dirty shared mapping also affects write-through.

The [mounted suite](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted.rs) exercises both
cache modes before sync, after sync and after remount. It also checks
exclusive creation and two independent appenders writing 16 four-byte
records each. Each writer's records must appear once and in order. On
GNU/Linux it checks no-replace rename success and collision, plus rejection
of exchange. These samples give no atomicity guarantee across multiple
FUSE requests.

Run the [Linux verification commands](linux.md#verification). See the
[checklist](TODO.md#linux-integration) for remaining work.
