# AstraFS management and removable media

## AFS-TOOLS1 · Unified image CLI

Use `astrafs` on private, disposable regular files on Linux. Both binaries
call the same [command implementation](../platform/linux/src/cli.rs) and
[typed Linux operations](../platform/linux/src/lib.rs). Neither command
accepts a block device for formatting. There is no online administration,
installed Linux helper or boot-time check in this milestone.

Build from the repository root with stable Rust and procfs. This example
creates a new 4 MiB file inside a private directory. It needs no mount.

```sh
set -eu
cargo build --locked -p astrafs-linux --bins
afs="$PWD/target/debug/astrafs"
work=$(mktemp -d)
"$afs" --help
"$afs" format "$work/demo.afs" 1024 --incremental
"$afs" inspect "$work/demo.afs"
"$afs" check "$work/demo.afs"
cp "$work/demo.afs" "$work/working-copy.afs"
"$afs" repair "$work/working-copy.afs" --header
cmp "$work/demo.afs" "$work/working-copy.afs"
```

A healthy copy reports `status=unchanged mode=preview`. Use
`astrafs COMMAND --help` for a command's syntax. Paths can contain
non-UTF-8 bytes. Prefix a relative path beginning with a dash with `./`.
For existing scripts, `astrafs-linux` keeps its old spelling and remains
the default for `cargo run -p astrafs-linux`. Select the new tool with
`cargo run --locked -p astrafs-linux --bin astrafs -- --help`.

| Primary command | Existing command | Access and consent |
| --- | --- | --- |
| `astrafs format IMAGE BLOCKS` | `astrafs-linux format IMAGE BLOCKS` | Create a new file exclusively. Refuse an existing path. BLOCKS counts 4096-byte blocks. |
| `astrafs inspect IMAGE` | `astrafs-linux inspect IMAGE` | Shared lock. Show all groups and the selected restart view without installing redo. |
| `astrafs check IMAGE` | `astrafs-linux fsck IMAGE` | Shared lock. Diagnose every group without writes, flushes or replay. |
| `astrafs repair COPY ACTION` | `astrafs-linux repair COPY ACTION` | Preview one action. A final `--apply` acquires exclusive access, revalidates and changes the supplied copy in place. |
| `astrafs mount IMAGE DIR` | `astrafs-linux mount IMAGE DIR` | Exclusive lock. Writable reopen may install redo. Use an empty directory owned by the caller. |
| `astrafs mount IMAGE --groups 1 A 2 B` | `astrafs-linux mount-groups IMAGE 1 A 2 B` | One daemon with separate FUSE mounts. Keep IDs paired with directories. Unmount each before checking. |

- Format defaults to compact v1. Select exactly one of `--paged` (v2),
  `--incremental` (v3) or `--groups COUNT` (v4) for another layout.
  Grouped images have 2–64 independent roots.
- For [repair](repair.md), first unmount and make an independent copy.
  No backup is made for you. Select `--header`, `--replay` or `--catalog`.
  On grouped copies the latter two require `--group ID` before any
  `--apply`. Recheck after every attempt. A failed apply can have
  persistent effects. A preview never authorizes a later write.
- [Mount one root](linux.md) with `--group ID` for grouped images or
  [multiple roots](conc2.md#mount-two-roots) with `--groups` and at
  least two ID and directory pairs. Write-through is the default. An
  optional final `--writeback` is experimental. Unmount with
  `fusermount3 -u DIR` and wait for the daemon to exit. An offline
  command cannot inspect an active session through the backing file.

### Status and verification

`check` preserves the [native diagnosis status codes](fsck.md#results).
0 is clean, 1 degraded, 2 replay required, 3 both, 4 corrupt, 8 unsupported,
16 resource limit and 32 I/O failure. [Repair](repair.md#choose-one-action)
has separate meanings for refusal and verification failure. A successful
preview alone says nothing about the health of other groups. Invalid
`astrafs` syntax exits 64. Format, inspect and mount use 1 for operational
errors. Read the command name before interpreting a numeric status.

[Image tests](../platform/linux/tests/images/cli.rs) reconstruct each
format with its generated volume ID and compare all bytes. They compare
diagnostics, refusal behavior, preview, application and repeated replay.
[Mounted tests](../platform/linux/tests/mounted/cli.rs) compare both
executables on identical copies, including exclusive ownership, a selected
root, reversed root order, synced data and remount. The mounted tests need
FUSE 3 and access to `/dev/fuse`.

```sh
cargo test --locked -p astrafs-linux --test images
cargo test --locked -p astrafs-linux --test mounted cli:: -- --ignored --test-threads=1
```

## Compatibility gate

AFS-TOOLS2 will add thin `mkfs.astrafs` and `fsck.astrafs` helpers.
Call the same typed operations and translate flags and status values
directly. Never parse console output or duplicate the on-disk reader.

Linux [fsck(8)](https://man7.org/linux/man-pages/man8/fsck.8.html) combines
filesystem checker statuses as bits. [systemd-fsck](https://man7.org/linux/man-pages/man8/systemd-fsck.service.8.html)
can act on reboot and uncorrected-error results. The [native status
codes](fsck.md#results) have different meanings. Never install a symlink
that forwards those codes unchanged.

| Outcome | Native diagnosis today | Proposed Linux checker behavior |
| --- | --- | --- |
| Clean | 0 | 0 |
| Degraded, replay required, or both | 1, 2, 3 | 4 while unresolved. Never report a correction or request a reboot on that evidence. |
| Structural corruption | 4 | 4 |
| Unsupported format, exhausted budget or I/O failure | 8, 16, 32 | 8 when the checker cannot complete |
| Invalid invocation | 64 | 16 |

Reserve Linux bit 1 for a verified correction and bit 2 for a genuine
reboot requirement. Test cancellation separately. Let the generic front end
handle orchestration such as `-A` and fstab traversal. The helper handles
one target. Keep `-n` strictly read-only. Specify and test the policies for
`-a`, `-p` and `-y` before supporting them. No flag permits guessing, silent
formatting or bypassing exclusive ownership. Reject conflicting options.
Verify the installed helper search path, discovery, flag forwarding and
exit handling with real util-linux and systemd in disposable guests before
enabling boot integration.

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

The [HARDEN5 stream and offset tests](harden5.md#large-files) supply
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
