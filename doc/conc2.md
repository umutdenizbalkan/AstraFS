# AFS-CONC2 · Concurrent storage group writers

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

Two processes can now change separate [GROUP1](group1.md) roots in parallel
through one Linux daemon. The daemon holds one exclusive image lock.
Each group has one writer, its own journal, allocator, metadata banks and
[read workers](conc1.md). The on-disk format is unchanged.

## Mount two roots

Use private disposable images and the [Linux prerequisites](linux.md#try-a-complete-round-trip).
From the repository root, run this in the foreground.

```sh
cargo build --locked -p astrafs-linux
afs="$PWD/target/debug/astrafs"
work=$(mktemp -d)
mkdir "$work/one" "$work/two"
"$afs" format "$work/volume" 256 --groups 2
printf 'Working directory is %s\n' "$work"
"$afs" mount "$work/volume" --groups 2 "$work/two" 1 "$work/one"
```

In another terminal, set `work` to the printed directory and run the two
writes. Each mount has its own file named `note`.

```sh
(printf 'first\n' > "$work/one/note" && sync "$work/one/note") &
first=$!
(printf 'second\n' > "$work/two/note" && sync "$work/two/note") &
second=$!
wait "$first"
wait "$second"
cat "$work/one/note" "$work/two/note"
fusermount3 -u "$work/two"
fusermount3 -u "$work/one"
```

Wait for the daemon to exit. Then run `"$afs" check "$work/volume"` in
the first terminal. There should be two clean groups with a file each.

Supply 2–64 distinct ID and empty directory pairs. Order is arbitrary.
Append `--writeback` to opt into experimental writeback on all roots.
The [launcher](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/groups.rs) checks mountpoint
identity, reserves the set and opens each group in ID order. Recovery
can change an image even if a later open or mount fails. Each FUSE
session completes its handshake before the daemon enables dispatch.
A startup error releases waiting sessions. Do not use a partially
attached set. Unmounting one root leaves its siblings running. The
daemon waits for all roots to exit and reports per-group shutdown errors.

Each mount is a separate filesystem from the kernel's point of view.
Direct cross-root `rename` and `link` fail with `EXDEV`. Some utilities
fall back to copying and deleting, which is not atomic. There is no
shared namespace or atomic transaction spanning multiple groups.

## Library example

The Linux library also supports scoped threads without FUSE. The
example uses an exclusive new file, a fixed test ID and one workspace
per active group. Linux CI runs this example.

```rust
use astrafs_core::{InodeId, fs::Access};
use astrafs_linux::{GroupVolume, Workspace, format_grouped, fsck_volume};

let path = std::env::temp_dir().join(format!("astrafs-demo-{}", std::process::id()));
format_grouped(&path, 256, [7; 16], 2).unwrap();
let volume = GroupVolume::open(&path).unwrap();
std::thread::scope(|scope| {
    for mut writer in volume.try_claim(&[2, 1]).unwrap() {
        scope.spawn(move || {
            let tag = writer.group().id() as u8;
            let mut work = Workspace::default();
            let mut fs = writer.reopen(&mut work).unwrap();
            let file = fs.create(InodeId::ROOT, b"note", Access::Write).unwrap();
            assert_eq!(fs.write(file, &[tag; 4096]).unwrap(), 4096);
            fs.fsync(file).unwrap();
            fs.close(file).unwrap();
        });
    }
});
drop(volume);
let reports = fsck_volume(&path).unwrap();
assert_eq!(reports.len(), 2);
assert!(reports.iter().all(|r| r.accounting.allocated_blocks == 1));
std::fs::remove_file(path).unwrap();
```

## Admission and lock order

1. Open the backing file once under its advisory lock. Validate the shared
   directory. [GroupVolume::try_claim](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/image/groups.rs)
   checks every ID and reserves the whole set under a short mutex using a
   64-bit mask. Duplicate IDs fail. Contention returns `WouldBlock` with
   no partial grant. Permits are handed out by increasing stable ID.
   Acquire all required groups together. Drop and retry the set after
   contention. Do not spin or wait for another group under a session lock.
2. A permit is movable and cannot be cloned. A session borrows its permit
   exclusively. Its device view reads the immutable headers and its own
   range, and writes only within that range. Reopen checks the original
   header, group geometry and Linux limits before replay. Releasing a
   permit makes just that ID available again. The admission mutex is
   released before any storage call, callback or session lock.
3. Within a mounted group, take the [CONC1 session guard](conc1.md#admission-and-lock-order).
   Its exclusive side covers journal reservation, allocator, trees and
   extents, then directory and inode state. No finer locks or guard
   upgrades are needed. No group ever takes a sibling's session guard.
4. The [backing file](../platform/linux/src/image.rs) serializes
   `sync_all` calls on the shared descriptor. The barrier can briefly
   take the timestamp mutex. The reverse order is forbidden. Neither
   file transfers nor metadata queries hold the timestamp mutex.
   No storage path calls back into group admission or FUSE.

Every active group has its own buffer and thread costs. A blocked
positional transfer permits other groups to reach their checkpoints
if the backing system allows it. A blocked device-wide sync can stall
all writers at their next barrier. There is no fairness guarantee for
repeated permit attempts or a permanently stalled backing system.

## Durability and shared errors

Each transaction still flushes its log, publishes and flushes its commit,
installs and flushes homes, then writes and flushes the checkpoint.
Every group issues its own required barriers. No group infers durability
from a peer's sequence or skips a barrier because another group synced.
A barrier may persist bytes belonging to several groups, including a
partially transferred log or a commit whose own flush has yet to run.

A read, write, timestamp or sync failure stops the shared backing.
A failed barrier sets the sticky flag before releasing its mutex. A
queued barrier checks it before touching the descriptor. In-flight
syscalls may have effects. Late completions cannot clear the flag.
Operations already past their final check can succeed. Kernel-cached
reads and dirty pages may outlive daemon admission.

[Journal state](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs) preserves the failing group's
local phase. A peer with no local error reports `SharedDevice`, including
on cached core lookups. A failed publication is ambiguous. A transaction
that reached installation was already committed. **Never retry a mutation
on the assumption that an error rolled it back.** Stop all writers,
unmount all roots, preserve the image and diagnose every group on stable
storage. Reopen the volume with fresh state. Pending journals recover
independently. Claiming a new group cannot clear a previous failure.

Length checks apply during overlapping writes. The adapter compares mtime
and ctime only across intervals with a stable local write counter and a
known baseline. The last finishing writer refreshes the baseline only
if no newer write started. This avoids treating a sibling as an external
editor. Concurrent same-size external edits and timestamp collisions can
escape detection. Only cooperating processes honor advisory locks.

## Verification

- [Descriptor schedules](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/image/groups/tests.rs)
  withhold a short transfer after 128 bytes while a peer checkpoints.
  They also delay an unsuccessful publish acknowledgement, queue a
  sibling barrier, force a late transfer and recover two commits covered
  by a failed sync. Other checks reject foreign handles and block access.
- [Contention tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/group_writers.rs) race
  opposite ID orders for 64 rounds, exercise ID 64 and drive four writers
  through 16 rounds on two data blocks per group. Reopen checks bytes,
  sequences, space accounting and an unchanged fifth group.
- [Mounted tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted.rs) check both cache
  modes, exclusive locking, alias rejection, separate unmounts, independent
  contents and cross-root refusal. A [controlled backing filesystem](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/backing.rs)
  returns the same failed sync after either retaining or losing a commit.
  Both mounts must stop, including cached directory enumeration. Restart
  uses only the chosen surviving bytes.

This evidence covers selected schedules on Linux regular files.
[FSCK2](repair.md) handles offline repair after all mounts stop.
[Remaining work](TODO.md#milestone-order-after-harden5) includes broader cancellation,
broader pressure tests and performance measurement.
It does not qualify physical power loss, hostile images or cross-group
atomicity.
