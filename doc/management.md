# AstraFS management and removable media

## AFS-TOOLS1 · Unified image CLI

Use `astrafs` on private, disposable regular files on Linux. The primary and legacy binaries
call the same [command implementation](../platform/linux/src/cli.rs) and
[typed Linux operations](../platform/linux/src/lib.rs). Neither command
accepts a block device for formatting. For Linux dispatch, see the
[private helper setup](#compatibility-gate). Online administration and
boot-time checks remain unsupported.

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

**AFS-TOOLS2** adds two [Linux helpers](../platform/linux/src/cli/helpers.rs)
for private regular images. The primary interface remains `astrafs`.
The helpers share the typed formatter and offline checker. Each has its
own argument grammar and return codes. Never symlink the primary CLI
to a helper name or translate results by parsing its console output.

### Try the helpers without installing system files

Build both Cargo binaries and stage them under the names expected by
[mkfs(8)](https://man7.org/linux/man-pages/man8/mkfs.8.html) and
[fsck(8)](https://man7.org/linux/man-pages/man8/fsck.8.html). Use a
private directory and an explicit absolute image path. These commands
leave the example in `$stage` and change no system search paths.

```sh
set -eu
cargo build --locked -p astrafs-linux --bins
stage=$(mktemp -d)
install -Dm755 target/debug/astrafs-mkfs "$stage/sbin/mkfs.astrafs"
install -Dm755 target/debug/astrafs-fsck "$stage/sbin/fsck.astrafs"
PATH="$stage/sbin:$PATH" mkfs -t astrafs --incremental "$stage/demo.afs" 192
PATH="$stage/sbin:$PATH" fsck -T -t astrafs -n "$stage/demo.afs"
target/debug/astrafs check "$stage/demo.afs"
```

- `mkfs.astrafs [--paged | --incremental | --groups COUNT] [--] IMAGE BLOCKS`
  requires an explicit number of 4096-byte blocks. Options precede the
  path. The default is v1. Successful creation returns 0. Invalid arguments
  and operational errors return 1. No force flag, reuse, device or automatic
  sizing is supported. Retain a failed creation for inspection.
- `mkfs.astrafs --experimental-format2 [OPTIONS] [--] IMAGE BLOCKS` creates an
  unfrozen [format 2](format2-mount.md#use) image and prints a warning. `astrafs
  format` and `astrafs mount` take the same option after their other arguments.
- `fsck.astrafs [-fv] [-n | -a | -p | -y] [--] IMAGE` checks one offline
  image under a shared lock. All modes are read-only. Preen (`-a`, `-p`)
  and yes (`-y`) print a notice and leave issues unresolved. Use `-n`
  for an explicit check. Every scan already performs full diagnosis (`-f`).
  Verbose mode (`-v`) prints the read-only notice. Short flags can be
  combined. Conflicting modes, unknown options, repair flags and extra
  targets fail usage checks. Only the generic dispatcher handles `-A`
  and fstab traversal. Do not use either for image tests.
- Both helpers support `--help` and `--version` alone. When invoking a
  helper directly, use `--` before a name starting with a dash. Keep
  [explicit repair](repair.md) separate and work on a copy.

### Exit status and interruption

Linux combines checker results as bits. Native status 1 would incorrectly
claim a correction and 2 would request a reboot. The helper never emits
either bit. It keeps the [native diagnosis](fsck.md#results) in the report.

| Outcome | Native check | Linux checker |
| --- | --- | --- |
| Clean | 0 | 0 |
| Degraded, replay required, or both | 1, 2, 3 | 4, unresolved |
| Structural corruption | 4 | 4, unresolved |
| Unsupported format, exhausted budget or I/O failure | 8, 16, 32 | 8, operational error |
| Invalid invocation | 64 | 16 |
| Cancellation observed during scan | — | 32 |

The single-threaded checker observes SIGINT and SIGTERM between block
reads and before returning its result. A blocked read must return first.
Detected cancellation discards the partial report, releases the lock
and prints `status=cancelled`. Signal termination outside the scan and
the generic dispatcher's own cancellation handling can differ.

### Verification and remaining gates

The [integration tests](../platform/linux/tests/images/helpers.rs) use
private search paths and a temporary fstab. They exercise real util-linux
dispatch, argument forwarding, byte preservation, lock refusal and exit
bits. [Crash tests](crash-contract.md) compare offline diagnoses with
independently predicted restart states. The [mounted fixture](../platform/linux/tests/mounted/backing.rs)
holds a backing read to test cancellation and lock release.

```sh
cargo test --locked -p astrafs-linux --test images helpers:: -- --ignored --test-threads=1
cargo test --locked -p astrafs-linux --test mounted cancelled_checker -- --ignored --test-threads=1
```

The systemd test supplies a synthetic device name only to the fstab
generator. With the dispatcher available, a nonzero pass number and
a discoverable checker add ordering and requirement edges to a generated
mount unit. Removing the checker or setting pass zero removes those edges.
No unit is started. [systemd-fsck](https://man7.org/linux/man-pages/man8/systemd-fsck.service.8.html)
refuses the regular file at runtime. **Do not enable boot checks or add
an AstraFS fstab entry.** Qualify packaged installation, device admission,
live service flag and status handling and boot failure behavior in a
disposable guest first. Automatic repair remains disabled.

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
