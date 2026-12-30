# AFS-HARDEN2

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

This milestone closes AFS-F01 for both Linux mount modes and tests how
backing errors reach applications. It keeps the portable core, v0 format,
journal order and dependencies unchanged. Use private disposable images.

## Sparse copy correctness

A writable shared mapping can change a hole while its data still lives
only in Linux's page cache. The daemon cannot see that change by looking
at its extent table or syncing the backing image. This also affects the
default write-through mount.

The [regression](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/sparse.rs) creates a
32 KiB file with a byte at 24,576, syncs it and stores `Z` at 8,209 through
`MAP_SHARED`. A separate open descriptor reads the whole file and copies
only intervals reported by `SEEK_DATA` and `SEEK_HOLE` into a zero-filled
buffer. It compares all bytes before sync, after `msync(MS_SYNC)`, after
`fsync` and after remount.

On the HARDEN1 daemon, all seven existing mount tests passed. The new
test failed before sync in write-through mode. A direct read saw `Z`
and the sparse copy contained zero at 8,209. The original investigation
observed the following results on Linux 6.12 with 4 KiB pages.

| Query on the dirty file | HARDEN1 write-through | HARDEN2 both modes |
| --- | ---: | ---: |
| Next data from 0 | 24,576 | 0 |
| Next hole from 8,209 | 8,209 | 32,768 |
| Byte at 8,209 in the copy | 0 | 90 (Z) |

The [FUSE callback](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/callbacks.rs) returns
`ENOSYS` in both modes. [Linux FUSE](https://codebrowser.dev/linux/linux/fs/fuse/file.c.html#fuse_lseek)
uses its generic seek implementation for the connection. The application
sees data at every offset below EOF and an implicit hole at EOF. A query
starting at or beyond EOF returns `ENXIO`. This [permitted approximation](https://man7.org/linux/man-pages/man2/lseek.2.html)
can increase copy traffic and destination allocation. It adds no forced
sync to a seek. Exact [core queries](files.md#byte-io) remain available
for callers that control the full data view.

[Linux page-cache writes](https://codebrowser.dev/linux/linux/fs/fuse/file.c.html#fuse_writepage_args_setup)
can arrive with a guessed handle. The [adapter](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount.rs)
uses the retained target inode for kernel-marked delayed writes in either
mode. A missing pin gives `ESTALE`. Ordinary requests must match the open
handle and access mode. Only writeback permits a partial-page read through
a write-only handle. [Adapter tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/tests.rs)
include a guessed handle that belongs to a different file.

Additional mounted checks cover closing the writer with the mapping still
live, shrinking after unmap and regrowing over cached bytes. On a full
volume, `msync` reports `ENOSPC` and remount preserves the previous contents
and allocation. These are sequential checks. Concurrent truncate during
mapped access remains unqualified.

## Backing errors

The [backing fixture](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/backing.rs) mounts a
separate, one-file FUSE filesystem with Linux writeback enabled. The
unmodified AstraFS daemon opens that file as its image. This fixture
controls which bytes survive a failed sync. The errors cross the Linux
filesystem boundary. The test uses no raw devices.

A direct image test first verifies that a successful buffered block write
can be followed by `EIO` at sync. The fixture rejects the kernel-marked
writeback request. The descriptor then refuses another write.

For each upper cache mode, the mounted test overwrites an existing
six-byte file and checks all five cases below.

| Injected backing failure | Phase reported at shutdown | Surviving state | File after recovery |
| --- | --- | --- | --- |
| Reject delayed log write | Log | Old checkpoint | `before` |
| Fail commit sync and lose descriptor | Publish | Old checkpoint | `before` |
| Fail commit sync and keep descriptor | Publish | Committed redo | `after!` |
| Lose the home writes at sync | Install | Committed redo | `after!` |
| Lose the checkpoint at sync | Checkpoint | Committed redo and updated homes | `after!` |

The write-through client receives `EIO` on write. The writeback client
initially succeeds. Both receive `EIO` from data-only, file and directory
sync, followed by daemon exit code 1. Failed publication reports an
unknown outcome whether the descriptor survived or was lost. Installation
and checkpoint errors report that publication already succeeded. The test
checks that no more writes reach the backing fixture. It discards both
mounts, reopens only the modeled surviving bytes and verifies the recovered
contents, journal sequence and free space.

A real I/O error can have other outcomes. Stop using the session. Preserve
the image, diagnose the backing failure and [inspect](linux.md#image-ownership-and-recovery)
a copy before deciding on recovery. Reopening a live backing file can
still expose cached bytes. Never infer a rollback from a failed sync.

## Verification

Run the [workspace and mounted tests](linux.md#verification). The mounted
suite requires two simultaneous unprivileged FUSE mounts. The shared
mapping test uses a small test-only Linux mapping guard for the system
calls and a single volatile byte store. Its file stays fixed in size while
mapped. Production crates retain their unsafe-code bans.

See [production readiness](production-readiness.md) for open gates,
including hardware faults, hostile images and concurrency.
