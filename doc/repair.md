# AFS-FSCK2 · Offline repair on an image copy

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.
> The one repair of today is [that of summaries](format2-fsck.md#summary-repair).

**Keep the original offline and untouched.** Use a private, independent
copy of a disposable test image. Stop all mounts and other writers first.
[FSCK1](fsck.md) remains read-only. The separate `repair` command previews
one action by default. Adding a final `--apply` changes the supplied file
**in place**. The command does not create a backup or choose a new path.

The actions below are for the formats that `mkfs` writes. For the provisional
format 2 there is one other action, `repair COPY --summaries`, which rewrites
[summary blocks](format2-fsck.md#summary-repair) and nothing else.

## Try a header repair

Run from the repository root on Linux with procfs and stable Rust. This
example creates a new image and blanks one header on its working copy.

```sh
set -eu
cargo build --locked -p astrafs-linux
afs="$PWD/target/debug/astrafs"
work=$(mktemp -d)
original="$work/original.afs"
copy="$work/copy.afs"
"$afs" format "$original" 192 --groups 2
cp "$original" "$copy"
dd if=/dev/zero of="$copy" bs=4096 count=1 conv=notrunc status=none
rc=0
"$afs" check "$copy" || rc=$?
test "$rc" = 1
"$afs" repair "$copy" --header
"$afs" repair "$copy" --header --apply
"$afs" repair "$copy" --header --apply
"$afs" check "$copy"
cmp "$original" "$copy"
```

The preview should report `source=1 target=0`. Application should report
`applied`, then `unchanged`. The last check should report `clean`.
For a damaged original, keep each attempted recovery separate and use
`astrafs check` to assess the result. Never copy a repaired image over the original
as part of the procedure.

## Choose one action

| Preview on the working copy | Evidence required | Permitted changes |
| --- | --- | --- |
| `repair COPY --header` | One valid header and one blank or checksum-damaged peer | Restore the peer, including the v4 group directory when present. Keep valid older generations. |
| `repair COPY --replay [--group ID]` | A complete pending commit, valid after-images and a consistent restart view | Install that transaction's home blocks and publish its checkpoint. |
| `repair COPY --catalog [--group ID]` | Matching complete controls and exactly one blank or checksum-damaged catalog home with a verified replacement | Restore one root or page from the current descriptor's retained payload. |

Use the one-based `--group ID` for replay and catalog on grouped v4 images
only. For example, `astrafs repair copy.afs --replay --group 2 --apply`
can leave group 1 pending. Header repair always addresses the volume. No
action implies another. Replay a pending group before attempting catalog
repair in that group.

Versions 2–4 bind each logged metadata home to the CRC32C of its contents
before the embedded checksum. After checkpoint, log slots can be reused.
The selected slot must still match that binding and its own checksum.
The [portable implementation](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal/repair.rs) substitutes
just that block during a read-only check of the proposed result. The
checker must actually use it, validate the catalog and namespace, and
account for the whole data partition in every group. A stale slot,
inherited page absent from the latest commit, unrelated broken group or
second damaged active home prevents the write. A data-only commit cannot
authorize catalog restoration. Version 1 binds the whole checksummed
metadata block, which has a constant CRC residue. It supports header
repair and validated journal replay only.

The command refuses ambiguous identities, unsupported formats, conflicting
records and structurally inconsistent checksummed metadata. It never
constructs a missing journal, guesses a directory entry, rebuilds allocation
maps from damaged evidence or infers file bytes from a checksum. A recognized
torn checkpoint can be replayed from a complete commit. A recognized torn
commit with a valid preceding checkpoint is left alone. A torn descriptor
cannot authorize catalog repair.

## Results and failure handling

Exit 0 means the requested action was `planned`, `applied` or `unchanged`.
Check `degraded`, `pending_groups` and `torn_controls` independently. They
describe the observed state before a preview or after a successful apply.
A successful catalog preview can still refer to an image that fails ordinary
diagnosis until restoration. Run `astrafs check` again after application.

The command uses the [diagnosis exit codes](fsck.md#results) for corruption
(4), unsupported formats (8), resource limits (16), I/O (32) and usage (64).
Policy refusals also use 4 with `status=refused`. A failed comparison uses
32 with `status=verification_failed`. No automatic fallback is attempted.

**An error or interruption can leave durable changes.** Preserve the
original, stop using the failed session and diagnose a stable copy again.
A lost acknowledgement may mean the repair already persisted. Repeating an
already satisfied action performs no write or flush. An unchanged result
cannot resolve uncertain host cache persistence after a failed sync.

## Ordering and limits

- [Linux](../platform/linux/src/lib.rs) uses a shared lock for preview and
  an exclusive lock from preflight through verification for apply. It pins
  a regular file, rejects final symlinks and refuses multiple hard links
  on apply. It cannot tell an original from an independent copy. Advisory
  locks and timestamp checks cannot exclude non-cooperating writers.
- A preview grants no authority to write. Apply recomputes the plan under
  the lock, checks the whole volume with the existing [admission limits](harden3.md)
  and rechecks the selected evidence. The portable API needs stable exclusive
  ownership and one additional caller-supplied block beyond FSCK storage.
- For a header or catalog block, flush the source, write only the destination,
  flush and compare the entire block. For replay, validate again, fence the
  log, install the homes, flush and compare all homes including file data
  **before** writing the checkpoint. Flush and compare the checkpoint. For
  every change, rerun volume-wide diagnosis on actual storage and check
  the expected state before reporting success.
- CRC32C detects accidental damage within the format's limits. It cannot
  authenticate an image. Checkpointed file contents have no general integrity
  guarantee. Readback cannot establish physical media persistence. These
  experiments assume honest flushes and exclude malicious images, arbitrary
  correlated failures and real-device power-loss qualification.

## Verification

[Linux tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/images/repair.rs) exercise all four
journal versions, preview, option errors, conflicting headers, stale
previews, locking, exact restoration, group selection and interrupted replay
on a copy. [Simulator tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/repair.rs)
inject I/O errors and power cuts before and after every operation in three
representative repairs and tear every write at six prefix lengths. They
reopen only durable bytes, compare against the expected complete image and
repeat the action. Additional cases cover reordered sectors, repeated cuts,
lost writes, resource limits, ambiguous controls and unrelated damage.

```sh
cargo test --locked -p astrafs-linux --test images repair::
cargo test --locked -p astrafs-simulator --test paged repair::
```
