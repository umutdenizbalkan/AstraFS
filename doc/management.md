# AstraFS management and removable media

## Interface decision

Make `astrafs` the primary command. Keep Linux compatibility through thin
`mkfs.astrafs` and `fsck.astrafs` entry points. All three should call the
same typed Linux operations, which delegate to the portable engine. A shim
translates arguments, output and exit status. It should never parse human
output or implement a second disk-format reader.

**This is a roadmap.** The current executable is `astrafs-linux`. It operates
on private regular images. No block-device formatting, installed filesystem
helpers, automatic boot check or online administration is available.

| Planned command | Available today | Access and consent |
| --- | --- | --- |
| `astrafs format` | `astrafs-linux format` | Offline. Exclusively create a fresh image. Preserve refusal to overwrite an existing path. |
| `astrafs inspect` | `astrafs-linux inspect` | Offline. Shared lock. Present the restart view without installing it. |
| `astrafs check` | `astrafs-linux fsck` | Offline. Shared lock. Check every group without writes, flushes or replay. |
| `astrafs repair` | `astrafs-linux repair` | Offline independent copy. Preview one operation. Require a named action, an exact group where relevant and final `--apply` for an exclusive write. |
| `astrafs mount` | `astrafs-linux mount` and `mount-groups` | Exclusive image lock. Writable reopen may install committed redo. Mounted clients use FUSE. |
| `astrafs resize`, `subvolume`, `tune` | Deferred | Specify operation-specific locking, compatibility and crash behavior first. |

Preserve the existing executable and spelling during migration. Test the
old and new interfaces against identical image fixtures and compare bytes,
diagnostics and refusal behavior. A shared lock cannot be used to inspect
the backing image of a currently mounted AstraFS session. Any future online
query must obtain a consistent view through the owning session.

## Compatibility gate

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
