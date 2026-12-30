# AstraFS management and removable media

The commands work on private, disposable regular files on Linux. They accept no block device. Online administration and
boot-time checks are not supported.

This page describes the commands since [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone), which know format 2 only. AFS-TOOLS1 and
AFS-TOOLS2 made the first ones. Their page, with the retired `astrafs-linux`, `inspect`, `--paged`, `--incremental`, `--writeback`, and the
repairs `--header`, `--replay` and `--catalog`, is in the [last revision that has them](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/doc/management.md).

## The astrafs command

```sh
set -eu
cargo build --locked -p astrafs-linux --bins
afs="$PWD/target/debug/astrafs"
work=$(mktemp -d)
"$afs" --help
"$afs" format "$work/demo.afs" 2048 --experimental-format2
"$afs" check "$work/demo.afs"
cp "$work/demo.afs" "$work/copy.afs"
"$afs" repair "$work/copy.afs" --summaries
cmp "$work/demo.afs" "$work/copy.afs"
```

| Command | Access and consent |
| --- | --- |
| `astrafs format IMAGE BLOCKS --experimental-format2 [OPTIONS]` | Creates a new file exclusively and refuses an existing path. BLOCKS counts 4096-byte blocks |
| `astrafs check IMAGE [--data]` | Shared lock. Checks every group without writes, flushes or replay |
| `astrafs repair COPY --summaries [--apply]` | A preview. Only a final `--apply` takes the image exclusively and [writes the summaries](format2-fsck.md#summary-repair) |
| `astrafs mount IMAGE DIR [--group ID] --experimental-format2 [OPTIONS]` | Exclusive lock. May replay. Needs an empty directory of the caller |
| `astrafs mount IMAGE --groups ID DIR [ID DIR ...] --experimental-format2 [OPTIONS]` | One process, one mount for each group |

- The [options of format and mount](format2-mount.md#use) are with the mount. `cargo run -p astrafs-linux` starts `astrafs`.
- **The opt-in is required.** `format`, `mkfs.astrafs` and `mount` without `--experimental-format2` are usage errors, and so is every option of the
  retired formats. The arguments are judged before any path is opened, so nothing is created or changed.
- Paths can have bytes that are not UTF-8. Put `./` before a relative path that begins with a dash.
- For a repair, first unmount and make an independent copy. No backup is made for you.
- Unmount with `fusermount3 -u DIR` and wait for the process to exit. An offline command cannot look at a mounted image.

### Exit codes

`astrafs check` has the [status codes of the checker](format2-fsck.md#results). Wrong usage of `astrafs` is 64. `format` and `mount` use 1 for
errors while they work. Read the name of the command before you interpret a number.

### Images that are not format 2

The actual [header selector](format1.md#volume-header) decides, and never a version number alone.

| Header copies | `astrafs check`, `repair` and `fsck.astrafs -n` print | `check`, `repair` | `fsck.astrafs` | `mount` |
| --- | --- | ---: | ---: | --- |
| Another version with a good checksum, in both copies, or in one beside a blank or damaged one | `status=unsupported version=N supported=2` | 8 | 8 | Refused with the version |
| One good copy of version 2 and one good copy of another version, in either order | `status=corrupt format=2 header=Invalid` with the version. Nobody can say which one is right | 4 | 4 | Refused |
| Both blank | `status=corrupt cause=blank_image` | 4 | 4 | Refused as blank |
| No copy is valid, and one is not blank | `status=corrupt format=2` with the cause | 4 | 4 | Refused with the cause |
| Unknown features | `status=unsupported format=2` with the mask | 8 | 8 | Refused |
| Two valid copies of version 2 that contradict each other | `status=corrupt format=2` | 4 | 4 | Refused |
| One valid copy of version 2, the other blank or with a bad checksum | The report of the volume, `degraded` at best | 1 | 4 | Works, as before |
| A read fails | `status=io_error` | 32 | 8 | Refused |

No refusal writes, flushes, replays or mounts. [Tests](../platform/linux/tests/images/refusals.rs) compare the bytes and look for new paths, with
[small headers](../platform/simulator/tests/format2/other_versions.rs) of both old versions, all four old layouts, a grouped image and a pending old journal.

## The Linux helpers

`mkfs.astrafs` and `fsck.astrafs` have their own arguments and exit codes, which util-linux expects. Never link `astrafs` to one of
these names, and never parse its output for them. This example uses a private directory and changes no search path of the system.

```sh
set -eu
cargo build --locked -p astrafs-linux --bins
stage=$(mktemp -d)
install -Dm755 target/debug/astrafs-mkfs "$stage/sbin/mkfs.astrafs"
install -Dm755 target/debug/astrafs-fsck "$stage/sbin/fsck.astrafs"
PATH="$stage/sbin:$PATH" mkfs -t astrafs --experimental-format2 "$stage/demo.afs" 2048
PATH="$stage/sbin:$PATH" fsck -T -t astrafs -n "$stage/demo.afs"
```

- `mkfs.astrafs --experimental-format2 [OPTIONS] [--] IMAGE BLOCKS` creates a new image. The options come before the path. Success is 0, and
  wrong usage or an error is 1. There is no force flag, reuse, device or automatic size.
- `fsck.astrafs [-fv] [-n | -a | -p | -y] [--] IMAGE` checks one offline image under a shared lock. **All modes are read-only.** Preen (`-a`, `-p`)
  and yes (`-y`) print a notice and leave issues unresolved. Every run is a full check (`-f`). Short flags can be combined. Other options and extra
  targets are usage errors. Only the dispatcher handles `-A` and fstab. Use neither for image tests.
- Both have `--help` and `--version`, each alone.

### Exit status and interruption

Linux combines the results of checkers as bits. A native 1 would claim a correction and a 2 would ask for a reboot, so the helper never gives either.

| Outcome | `astrafs check` | `fsck.astrafs` |
| --- | ---: | ---: |
| Clean | 0 | 0 |
| Degraded, replay required, or both | 1, 2, 3 | 4, unresolved |
| Corrupt | 4 | 4, unresolved |
| Unsupported, out of memory, or an I/O error | 8, 16, 32 | 8, operational error |
| Wrong usage | 64 | 16 |
| Cancelled during the check | - | 32 |

The checker has one thread and looks for SIGINT and SIGTERM between block reads and before it returns. A read that hangs has to
return first. A cancelled check drops its partial report, releases the lock and prints `status=cancelled`.

### Tests and what is open

```sh
cargo test --locked -p astrafs-linux --test images
cargo test --locked -p astrafs-linux --test images helpers:: -- --ignored --test-threads=1
```

The [helper tests](../platform/linux/tests/images/helpers.rs) use private search paths and a temporary fstab with the real util-linux dispatcher.
The systemd test gives a synthetic device name to the fstab generator. A pass number and a checker that can be found add ordering and requirements
to a mount unit. No unit is started. [systemd-fsck](https://man7.org/linux/man-pages/man8/systemd-fsck.service.8.html)
refuses the regular file. **Do not enable boot checks or add an AstraFS entry to fstab.** Installation as a package, devices, live services and
failures at boot need a disposable guest first. Automatic repair stays off.

## Removable-media acceptance

1. Qualify a separate Linux device backend on disposable virtual media.
   Verify device identity, capacity, logical and physical alignment, exclusive
   access, mounted and in-use refusal, explicit destructive consent, sync
   failures, removal and safe reopen. Preserve the regular-image guardrails.
2. On a disposable USB drive, format and check, mount, copy a **multi-gigabyte
   media file**, sync and unmount. Detach and reconnect, check offline, remount,
   compare the complete content with the original and play directly from
   the drive, including seeks near the beginning, middle and end.
3. Vary file lengths, partial final blocks, free space, cache modes and
   device types. Repeat interrupted copies and removal at defined durability
   boundaries. Record recovered state and errors independently of playback.

The mount's test with a [file above 4 GiB](format2-mount.md#tests) supplies
image-level evidence. A successful media player run alone cannot prove
byte equality or durable recovery.

## Deferred management features

Keep resize, subvolumes and tuning behind the correctness and concurrency
gates. Treat growth and shrink as different operations. Require an explicit
shrink plan, relocation and reachability checks, rollback or restart evidence
and separate confirmation. Never infer shrink from an ambiguous size.
Specify subvolume ownership and recovery across roots before exposing it.
Distinguish session-only mount options, live runtime controls and persistent
properties. Persistent changes require range checks, feature negotiation
and atomic publication. Validate reserved-space bounds against usable space
and outstanding allocations.
