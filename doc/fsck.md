# AFS-FSCK1 · Offline consistency diagnosis

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.
> For the checker of today see [FSCK](format2-fsck.md).

Run `astrafs check IMAGE` on a private, unmounted regular file. It
checks the filesystem that would be visible after recovery. **The image
stays unchanged, even when the journal needs replay.** No FUSE mount,
device node or elevated privileges are required.

This page describes the formats that `mkfs` writes. The provisional format 2
has a [checker of its own](format2-fsck.md), with the same commands and exit
codes. The header of the image selects it. It alone accepts `--data`, which
compares file digests.

## Try it

From the repository root on Linux with procfs and stable Rust, create
a disposable incremental image and compare it with an untouched copy.

```sh
set -eu
cargo build --locked -p astrafs-linux
afs="$PWD/target/debug/astrafs"
work=$(mktemp -d)
"$afs" format "$work/demo.afs" 96 --incremental
cp "$work/demo.afs" "$work/before.afs"
"$afs" check "$work/demo.afs"
cmp "$work/before.afs" "$work/demo.afs"
```

The fresh image reports `status=clean`, one root directory and no files.
Of 96 blocks, 47 are reserved and 49 are free. A later check can report a
nonzero status even when it validated the whole snapshot. Capture the
exit code before using a result in a script, especially under `set -e`.

## Results

These exit codes belong to the AstraFS subcommand. The dedicated
[Linux helper](management.md#the-linux-helpers) translates unresolved
states to 4 and operational failures to 8. Do not install it as
a system boot-time checker. Scripts can use the code and `status` token.
Other fields and detailed Rust error names may evolve.

| Exit | Status | Meaning and action |
| --- | --- | --- |
| 0 | `clean` | Both headers are usable. The selected checkpoint passes structural checks. |
| 1 | `degraded` | One header is blank or checksum-damaged. Preserve the image before any further work. |
| 2 | `replay_required` | A validated commit supersedes the checkpoint. Home blocks may be mixed. |
| 3 | `replay_required_degraded` | Both conditions apply. Preserve the log and the surviving header. |
| 4 | `corrupt` | Invalid geometry, conflicting records, missing or broken metadata, or a failed integrity check. Stop and retain the original. |
| 8 | `unsupported` | The decoder rejected a version, feature, block size or catalog format. Use a compatible reader. |
| 16 | `resource_limit` | An admission budget or caller buffer prevented validation. Retry with adequate resources. |
| 32 | `io_error` | Check the path, lock, backing file and I/O. The check could not complete. |
| 64 | Usage | Supply exactly one path. Prefix a leading dash with `./`. Repair flags are refused. |

Codes 0–3 print a summary on stdout. A recognized strict prefix tear
also prints `torn_control=2` for a checkpoint or `torn_control=3` for a
commit on a legacy image. Grouped images report the physical control
block and group ID. A torn checkpoint leaves the new commit authoritative. A torn
commit leaves the old checkpoint authoritative. These outcomes follow
the [journal crash model](journal.md). The checker leaves the tear intact.

On a [grouped image](group1.md) codes 0–3 summarize all groups. Any
pending group sets bit 1 and a degraded shared header sets bit 0. The
totals include the two global headers once. Each group reports its own
reserved blocks, sequence and pending images. Failures include `group`
when the directory selected a group.

Failures go to stderr. Validation stops at the first failure and suppresses
the success summary. A failed read, invalid individual header, individual
control decode or bad redo payload can include a physical `block` number.
A conflict between records or a namespace error may have no unique location.
An unsupported or incomplete check gives no assurance about the rest of the image.

## What gets checked

The [portable checker](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal/check.rs) accepts only
`ReadBlocks`. It shares [selection and validation](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs)
with inspection. Both read the two headers, compare the selected identity,
geometry and generation with both journal controls, then select the
checkpoint or a complete pending transaction. A pending commit requires
valid target ranges, unique destinations, matching descriptors and all
active payload checksums. Unpublished slots, inactive pages and superseded
homes cannot override the selected view.

| Catalog | Required publication relationship |
| --- | --- |
| [v1 compact](recovery.md) | The catalog matches the selected sequence, volume ID and data geometry. Controls bind the header generation. |
| [v2 paged](core8.md) | The selected root checksum, sequence and header generation bind the ordered active pages. Pending metadata supplies the full set. |
| [v3 incremental](core9.md) | Validate the root binding, predecessor when available, changed page set and per-page generations. An unchanged page can be older than its root. A data-only commit can be newer than the entire catalog. |
| [v4 grouped](group1.md) | Require the canonical partition and group binding on both complete controls, the selected root and active pages. Apply v3 rules separately inside each group's bounds. |

When both controls are complete at the same sequence, diagnosis also
compares the descriptor's metadata claims with the installed catalog.
It requires the compact catalog entry in v1, every active page in v2 and
the changed pages in v3 and v4. A descriptor with a valid control checksum can
still disagree with the installed page checksums. This yields
`InvalidRecord(Conflict)` even if ordinary inspection can open the checkpoint.
The check skips this comparison for a torn commit. A v1 CRC over the
complete checksummed catalog has a constant residue, so its descriptor
cannot independently identify the catalog contents.

Recovery validation checks record framing, inode identities, next ID,
parent chains, link counts, logical mappings, EOF, physical ownership,
block counts and the encoded free map. Diagnosis then consumes the private
decoded tables for two [independent checks](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/check.rs).

1. Walk forward from the root. Count each reachable name, verify directory
   parents, visit each directory once and compare incoming links with every
   inode. The root has one implicit reference. Hard links add names without
   adding files or physical allocations.
2. Sort file mappings by physical start in place. Merge them with ordered
   free runs. Require each run to start at the running cursor, beginning
   after all reservations and ending at the group boundary. This
   detects an overlap even if a gap elsewhere balances the block totals.
   A sparse hole consumes no blocks. An allocated partial tail still owns
   its complete block.

The data partition describes persistent owners. A pinned, unlinked file
can still issue logged data writes during its live session. Its name and
allocation disappear on restart. The checker verifies such payloads and
their destinations without inventing a persistent owner.

## Limits and interface

- `journal::fsck` and `journal::fsck_with_limits` use caller storage, the
  existing [recovery budgets](harden3.md) and two fixed arrays of 335
  16-bit entries for the directory queue and link counts. The physical
  sort uses the disposable mapping table. No heap, device-sized bitmap,
  recursive directory walk or extra block reads are required.
- [Workspace::fsck](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/workspace.rs) honors
  `set_recovery_limits`. [astrafs_linux::fsck](../platform/linux/src/lib.rs)
  uses the default workspace and a [read-only image](../platform/linux/src/image.rs)
  with a shared advisory lock. A cooperating writer prevents opening.
  Use a stable copy. Other programs can bypass locks and timestamp checks.
  Reads can update host access time. A successful check cannot establish
  that pending host cache writes will survive power loss.
- Use `journal::fsck_volume` or `astrafs_linux::fsck_volume` for either
  header version. The core reuses the same scratch storage across groups.
  The single-group entry points reject grouped images.
- None of these formats records an
  allocation reuse generation. The check cannot prove historical ownership,
  authenticate an image, detect arbitrary checkpointed file-data corruption
  or guarantee Linux mount eligibility. See [Linux admission](hardening.md#image-admission).
  Replay, repair and any writable reopen are separate operations.
  See [FSCK2](repair.md) for explicitly requested repairs on a copy.

## Verification

- [Compact simulator tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/recovery.rs) check
  independently encoded catalogs, resealed structural errors, the largest
  sparse geometry, a full volume and resource shortages. Injected failures
  before and after each capacity query and read retain their original cause.
- [Paged](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged.rs) and [incremental](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/incremental.rs)
  crash tests compare diagnosis with inspection before writable recovery.
  They check the exact operation trace and durable bytes across commit and
  replay interruptions, reused pages and invalid generation bindings.
- [Linux command tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/images/fsck.rs) compare
  bytes before and after checks, including repeated pending and degraded
  results, mixed homes, stale log bytes, truncation, locks and invalid options.
  [Image tests](../platform/linux/tests/images.rs) compare results, read counts
  and zero writes or flushes across 512 deterministic mutations.
- [Grouped image tests](group1.md#verification) cover resealed foreign
  records, interrupted recovery, status aggregation and physical locations.
- The [catalog](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/fuzz/fuzz_targets/catalog.rs) and [incremental publication](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/fuzz/fuzz_targets/publication.rs)
  properties also exercise diagnosis in Linux CI. These bounded runs do
  not qualify arbitrary untrusted images or physical storage.
