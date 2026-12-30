# AFS-LINUX1 · Linux file images and FUSE

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.
> For the mount of today see [the Linux mount](format2-mount.md) and [the commands](management.md).

AstraFS can mount a disposable regular file through an unprivileged FUSE
daemon. The [Linux crate](../platform/linux) uses the existing [file
engine](files.md) with either older header version. [Format
2](format2-mount.md) has a mount of its own behind `--experimental-format2`,
and this page does not describe it. The default is write-through. Linux
writeback caching is an opt-in experiment. Use only private, disposable images
you control. Keep valuable data elsewhere.

## Try a complete round trip

Use Linux with stable Rust, procfs, access to `/dev/fuse` and `fusermount3`.
Run as an ordinary user from the repository root. This example creates a
private temporary directory, a 4 MiB image and a separate empty mountpoint.

```sh
set -eu
cargo build --locked -p astrafs-linux
afs="$PWD/target/debug/astrafs"
work=$(mktemp -d)
image="$work/demo.afs"
mnt="$work/mnt"
mkdir "$mnt"
"$afs" format "$image" 1024
"$afs" inspect "$image"

start_astrafs() {
    "$afs" mount "$image" "$mnt" &
    daemon=$!
    for attempt in $(seq 1 100); do
        if mountpoint -q "$mnt"; then return 0; fi
        kill -0 "$daemon" || return 1
        sleep 0.05
    done
    return 1
}
stop_astrafs() {
    fusermount3 -u "$mnt"
    wait "$daemon"
}

start_astrafs
printf 'Hello from AstraFS\n' > "$mnt/draft"
sync "$mnt/draft"
mv "$mnt/draft" "$mnt/note"
sync "$mnt"
stop_astrafs
"$afs" inspect "$image"
"$afs" check "$image"
start_astrafs
cat "$mnt/note"
stop_astrafs
printf 'Image saved at %s\n' "$image"
```

The last read should print `Hello from AstraFS`. Mount normally runs in the
foreground until another process unmounts it. To exercise the other cache
mode use `astrafs mount IMAGE DIRECTORY --writeback`. If the kernel
does not offer writeback caching, initialization refuses that request.
After a daemon crash, detach a disconnected test mount with
`fusermount3 -uz DIRECTORY` before starting another session.

## Image ownership and recovery

- `format IMAGE BLOCKS` accepts a count of 4096-byte blocks, at least 40.
  It creates a new private file with a random 16-byte volume ID, 34 log
  images, one catalog home and at least one data block. It syncs the
  containing directory after the root checkpoint. It never reformats an
  existing path. A failed format may leave a partial image.
- `format IMAGE BLOCKS --paged` selects [CORE8](core8.md) and requires at
  least 48 blocks. It reserves 38 log slots, one root and four record
  pages. Inspection displays the catalog format and metadata range.
- `format IMAGE BLOCKS --incremental` selects [CORE9](core9.md) with the
  same disk reservations and minimum size. Only changed catalog pages
  and new roots are written.
- `format IMAGE BLOCKS --groups COUNT` selects [GROUP1](group1.md). Choose
  2–64 groups and at least `2 + 46 * COUNT` blocks. Format options are
  mutually exclusive. Use `mount IMAGE DIRECTORY --group ID` with a
  one-based ID and optional trailing `--writeback`. Each group has its own
  root. Unmount before switching a single mount to another group.
  Both `inspect` and `check` examine all groups while offline.
- [`mount IMAGE --groups 1 DIR1 2 DIR2`](conc2.md#mount-two-roots) serves
  independent roots concurrently under one exclusive lock. The daemon
  accepts additional ID and directory pairs and an optional final
  `--writeback`. Unmount each root and wait for the daemon to exit.
  A failed shared barrier requires stopping every writer.
- [Offline repair](repair.md) previews one action on a private working copy.
  Unmount every group first. Only the final `--apply` flag authorizes writes.
  The diagnosis command stays read-only.
- [Image access](../platform/linux/src/image.rs) checks the file type through
  an `O_PATH` descriptor and reopens that object through procfs. It rejects
  final symlinks, devices and non-regular files. The backend uses checked
  signed-offset geometry, whole-block positional transfers, size checks and
  `sync_all`. A write or flush error may follow a partial effect.
- [Inspection](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs) takes only `ReadBlocks`. It checks the
  headers, controls, selected catalog and every pending redo payload. It
  reports redundancy, volume ID, journal sequence, metadata generation,
  inode and free-block counts.
  **Recovery required** describes the validated committed state. No home
  blocks are exposed or installed. The command exits successfully for a
  valid pending transaction. A validation or I/O failure returns an error.
  Inspection does not check all stored file data or authenticate an image.
- [Offline diagnosis](fsck.md) adds a root walk and a physical ownership
  sweep. Run `astrafs check IMAGE` while unmounted. It returns [distinct exit
  codes](fsck.md#results) for degradation, pending replay and failures.
  It issues no writes or flushes to the image.
- Before replay, [writable reopen](hardening.md#image-admission) verifies
  that at least two data slots remain and every logical file size
  fits a signed 64-bit offset. An incompatible snapshot remains inspectable.
- `mount` opens the image for writing and may replay a committed log before
  attaching FUSE. This can change the image even if a later mount step
  fails. It never repairs headers automatically. Stop on a device error
  and inspect a copy before deciding how to recover.
- Readers share an advisory file lock. A writer requires an exclusive lock.
  Other programs can ignore these locks. Keep the image and mountpoint in
  a trusted directory and avoid external edits, path replacement and
  unrelated mounts. A length change invalidates the session. Mtime and
  ctime comparisons use [stable intervals](conc2.md#durability-and-shared-errors)
  between local writes. These checks can miss concurrent edits and
  coarse timestamps. They cost extra metadata queries per block.

## Linux behavior

The [adapter](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount.rs) uses one FUSE event loop,
a [scoped dispatcher](harden4.md#ownership-and-cleanup) and
[four read workers](conc1.md) per mounted root in both cache modes. File reads may overlap
each other and read-only metadata queries. A mutation waits for all earlier
read guards. Lookup also needs exclusive access to update kernel pins.
Storage calls remain synchronous within each worker.
The mount is restricted to its owner with kernel permission checks,
`nodev`, `nosuid`, `noexec` and `noatime`. Files report mode 0600 and
directories 0700, owned by the daemon user and group. These fixed modes
ignore requested creation modes. Timestamps are synthetic and always
report the Unix epoch. Use this for single-user testing only.

| Operation | Behavior and limits |
| --- | --- |
| Lookup, attributes, readdir | Raw byte names, monotonic inode IDs, zero entry/attribute TTL, per-open directory listing and stable offsets. |
| Create, open, read, write, truncate | Regular files, access modes, positional I/O, zero-filled holes and safe tail reuse. Negative offsets fail with `EINVAL`. Oversized writes fail with `EFBIG`. |
| Sparse seek | [Both cache modes](harden2.md#sparse-copy-correctness) report all bytes below EOF as data. `SEEK_DATA` returns the starting offset and `SEEK_HOLE` returns EOF. Both fail with `ENXIO` at and beyond EOF. Sparse copies may consume more space. |
| Links and directory changes | Hard links, mkdir, rmdir, unlink and atomic in-group rename including replacement and `RENAME_NOREPLACE`. Directory cycles fail with `EINVAL`. Unsupported rename flags return `EOPNOTSUPP`. |
| Capacity | Data or catalog exhaustion returns `ENOSPC`. The fixed catalog reservation may fill first. Statfs reports data blocks and leaves inode limits unspecified. |
| Handles | 256 simultaneous user opens including directories. Exhaustion returns `EMFILE`. Unknown or mismatched handles return `EBADF`. A separate limit of 1024 distinct retained lookup IDs bounds directory tombstones. |
| Sync and errors | File sync, data-only sync and directory sync issue a whole-group barrier. The first backing error latches the session. Only an interrupted flush is restarted. Later mutations and syncs return `EIO`. [LINUX2](linux2.md#failure-matrix) maps each failing phase to its caller and restart state. |
| Space reservation and hole punching | `fallocate` returns `EOPNOTSUPP`. [HARDEN5](harden5.md) checks dirty and synced ranges across remount. |
| Interrupts | A delivered interrupt can claim an outstanding read reply. Backing I/O still drains. Mutations keep their normal commit and error handling. |
| Outside this pass | No persistent permission changes, ACLs, xattrs, quotas, symlinks, exchange rename, special files or raw-device backend. Unsupported callbacks use FUSE defaults. |

[FUSE lookup references](https://libfuse.github.io/doxygen/structfuse__lowlevel__ops.html)
are independent of file opens. One internal file handle pins a referenced
regular inode until the last forget. Create checks capacity for the user
handle and the pin before publishing. Link checks lookup capacity first. An unlinked file stays usable through its
other open handles. Removed directory attributes survive while referenced.
Final close has reserved reclamation space. Linux may flush a handle more
than once after descriptor duplication. Flush checks the session but does
not close it. Release drops the open, and unmount discards remaining
references. No open handle survives a restart.

## Durability and request limits

Each persistent core mutation includes a checkpoint. For a journal of C
slots the adapter negotiates at most `min(32, C − R − 1) × 4096` bytes per
request. Reserve R slots for metadata (one compact or five paged) and
another for misalignment. Writable mounts require at least R + 2 slots.
Linux can split a larger system call into several requests. Only an individual CORE7
transaction is atomic. Sync new file data and sync the changed directories
after rename, including both parents of a cross-directory move.

With [writeback caching](https://docs.kernel.org/filesystems/fuse/fuse-io.html),
a successful application write may only have dirtied a kernel page. The
kernel can request a partial-page fill on a write-only open. The adapter
uses a private inode pin for that read. In either mode, writable shared
mappings can dirty pages. Only kernel-marked delayed writes may use the
target inode pin in place of a guessed handle. Check `msync(MS_SYNC)`
and file sync for delayed errors including `ENOSPC`. Unsynced dirty data
can disappear on daemon loss. Linux reports a refused delayed write once
per open file description. The page cache can still show the refused
bytes, and a later successful sync elsewhere does not prove they were
stored. Allocator exhaustion fails only its request. The same errno from
the backing file stops the session. See [both kinds of
ENOSPC](linux2.md#two-kinds-of-enospc).

On backing I/O failure, stop using the session and check the daemon's
exit status after unmount. [A failed publication](harden2.md#backing-errors)
can leave either the old checkpoint or a committed transaction. A failed
caller sync and a failed final shutdown sync are reported even when
the new checkpoint already survived. Preserve
the image and inspect a copy before deciding how to recover. Blindly
resubmitting an operation can repeat a committed change. Neither mode
protects against a backing store that breaks flush ordering.

## Verification

```sh
cargo test --workspace --locked
cargo test --locked -p astrafs-linux --test mounted -- --ignored --test-threads=1
```

The ordinary suite runs [image and recovery tests](../platform/linux/tests/images.rs)
and [adapter tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/tests.rs) without FUSE access.
The second command runs 32 [kernel mount tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted.rs).
The backing fault tests require two simultaneous user FUSE mounts.
[Linux CI](../.github/workflows/linux.yml) runs these in a dedicated job.
They cover both cache modes, replacement of an open file, cross-directory
rename and flags, hard links, exclusive creation, competing appenders,
sparse seeks, partial writes, truncation, remount, space exhaustion and
daemon loss after sync. [Shared mapping and backing tests](harden2.md)
check copied bytes, delayed errors, failed shutdown and subsequent recovery
in both modes. The paged test grows a four-page catalog, moves a file,
shrinks the catalog and checks its bytes across both cache modes.
[Incremental tests](core9.md#verification) check overwrites and failed
syncs across the same modes. [LINUX2 tests](linux2.md) add one-shot
backing faults, each durability call, a failing second root and a
combined sparse mapping schedule with offline recovery checks.

The [overlap test](conc1.md#verification) requires two backing reads to
arrive before either is answered, with independent files and reversed replies.

[FSTESTS1](fstests1.md) runs fstests' generic `auto` group against this
mount as root, through a test-only mount helper that is not shipped. It
records a baseline per test with an offline check of both images. It is
not part of CI.

The mounted tests were also exercised as UID 1000 in a disposable Debian
Linux 6.12 x86-64 guest with ext4-backed image files. Process exit and
daemon termination leave the host kernel and its cache running. They do
not simulate power loss. The [simulator](v0.md) retains that separate role.
See the [checklist](TODO.md#linux-integration) for outstanding work.
