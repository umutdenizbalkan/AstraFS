# AFS-GROUP1 · Persistent storage groups

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

A grouped image has one volume ID, two shared headers and 2–64 fixed
storage groups. Each group has its own root directory, inode numbers,
free space, journal and checkpoint. The pair **(volume ID, group ID)**
identifies a group across restarts. Include the group ID when comparing
inodes or sequence numbers. Two groups can each have an inode 2 named
`note` with different contents.

Each mount exposes one root. [CONC2](conc2.md) serves several roots
concurrently under one exclusive image lock. A full group cannot borrow
from a neighbor. There is no
combined namespace, cross-group link, rename, transaction or online resize.

## Try it

On Linux, run this from the repository root on a private test filesystem.

```sh
set -eu
cargo build --locked -p astrafs-linux
afs="$PWD/target/debug/astrafs"
work=$(mktemp -d)
image="$work/groups.afs"
"$afs" format "$image" 201 --groups 3
cp "$image" "$work/before.afs"
"$afs" inspect "$image"
"$afs" check "$image"
cmp "$image" "$work/before.afs"
```

FSCK reports `groups=3 total_reserved=137 total_allocated=0 total_free=64`.
All block ranges below include the start and exclude the end.

| Group | Whole range | Catalog root | Data range | Free blocks |
| --- | --- | --- | --- | --- |
| 1 | 2..69 | 42 | 47..69 | 22 |
| 2 | 69..135 | 109 | 114..135 | 21 |
| 3 | 135..201 | 175 | 180..201 | 21 |

With [FUSE available](linux.md#try-a-complete-round-trip), run
`mkdir "$work/mnt"` and `"$afs" mount "$image" "$work/mnt" --group 2`
in the foreground. Unmount with `fusermount3 -u` and the mountpoint path
from another terminal. Wait for the daemon to exit before switching IDs.
Omitting the ID on a grouped image, supplying one for a legacy image
or selecting an unknown ID fails before replay.

## Volume directory

Header version **1** selects journal version **4**. The [v0 header](v0.md)
and its v1 compact, v2 paged and v3 incremental journals remain unchanged.
Formatting still defaults to compact. Grouped format needs a fresh image.
No in-place upgrade or downgrade is defined.

Blocks 0 and 1 each contain the complete directory. Integers are little
endian. All locations are absolute 4096-byte block numbers on one device.

| Byte offset | Size | Value |
| --- | --- | --- |
| 0 | 8 | ASCII `ASTRAFS` followed by a zero byte |
| 8 | 4 | Header version 1 |
| 12 | 4 | Block size 4096 |
| 16 | 8 | Total volume blocks B, including both headers |
| 24 | 16 | Opaque volume ID |
| 40 | 8 | Immutable directory generation 1 |
| 48 | 8 | Feature flags, zero |
| 56 | 4 | Group count N, 2 through 64 |
| 60 | 4 | Journal payload capacity C per group, 6 through 246 |
| 64 | 48 × N | One row per group in ascending ID order |
| 64 + 48 × N | To byte 4092 exclusive | Zero padding |
| 4092 | 4 | CRC32C over bytes 0..4092 |

Each row holds six u64 values in order. They are the ID, start, exclusive
end, root block and two reserved zeros. The [decoder](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/group.rs)
recomputes every word. For `i` from 0 through N, the boundary is
`2 + i * floor((B - 2) / N) + min(i, (B - 2) % N)`. Group g spans
boundary(g − 1) through boundary(g) exclusive. Lowest IDs receive the
extra blocks. The ranges must cover every block after the headers exactly
once. The decoder checks volume geometry and minimum size before deriving
addresses. It retains only the validated parameters.

[Discovery](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/volume.rs) reads both copies. Only a blank or
checksum-damaged copy permits degraded fallback. Conflicting IDs,
geometries, tables and mixed formats fail. A checksum-valid unsupported
format or invalid row also fails. An I/O error takes precedence over
fallback. Legacy probe, repair and single-group open paths reject header
version 1. No group is selected implicitly.

## Group journal and catalog

For a group starting at s and ending at e, let R = s + 2 + C.

| Blocks | Purpose |
| --- | --- |
| s, s + 1 | Checkpoint and commit controls |
| s + 2 .. R | C redo payload slots |
| R | Incremental catalog root |
| R + 1 .. R + 5 | Four record page homes |
| R + 5 .. e | Allocatable data, at least one block |

Each group needs at least C + 8 blocks. The portable formatter takes C
from the caller's image bank length minus five cache slots. Linux uses
C = 38, so a grouped image needs at least `2 + 46 * N` blocks. It reserves
45 blocks per group plus two shared headers. Each group's fixed catalog
and single-transaction write limits still apply.

Version 4 uses [CORE9 publication](core9.md) with these changes.

- The [control](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal/record.rs) version at byte 8 is a
  u16 with value 4. Byte 10 identifies the logical checkpoint or commit
  role (2 or 3) at the group's physical control address. Controls still
  carry the whole volume size. The capacity must match the directory.
- The [root and page](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/pages.rs) magic values are
  `AFSROOT4` and `AFSPAGE4`. Root offsets 80, 88 and 96 carry the data
  start, group end and root home. References and extent starts are absolute.
- Controls at byte 40, roots at 120 and pages at 56 replace the v3 header
  generation field with the u64 value `(1 << 32) | (N << 16) | g`.
  Together with the volume ID this binds each record to its directory
  generation, partition count and group. CRC coverage, control tear tags,
  local sequence and metadata generation rules follow v3. An overwrite
  that only changes existing data can keep its previous catalog root.

A transaction can address only its own data and designated catalog homes.
The same bounds apply when decoding a commit for replay. A valid checksum
alone cannot authorize a foreign target. The free map and allocated runs
must cover exactly the group's data range. No per-volume bitmap is needed.

## Publication and restart

1. [Format](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs.rs) validates geometry and buffers before the
   fresh claim. It initializes and flushes each group's controls, commits
   the empty namespace and finishes its checkpoint before moving on.
2. Only after all roots are durable does format write header 0, flush,
   write header 1 and flush again. Success requires the final flush. A cut
   before publication leaves no discoverable header. During publication
   a restart may find zero, one or both copies. A readable header never
   points at an unfinished initial group under the simulator model.
3. `FileSystem::reopen_group` validates the shared directory and the
   selected group's restart view. Recovery limits and platform admission
   apply before installation. Committed redo can be replayed repeatedly
   after interrupted installation. A sibling can still require recovery.
   Opening one root gives no assurance about sibling catalogs.
4. `journal::inspect_volume` and `journal::fsck_volume` visit groups in
   ID order using the same caller buffers with per-group admission limits.
   Discard earlier visitor output if a later group fails. Linux collects
   the bounded reports before printing. [FSCK](fsck.md) checks all groups
   without replay. A pending commit anywhere sets the replay bit and a
   damaged shared header sets the degraded bit.

**A flush covers the entire device.** The core exclusively borrows
its group view and Linux locks the whole backing file. Disjoint addresses prevent a
group from writing a sibling's blocks. They do not isolate persistence.
If a commit write reaches a volatile cache and its flush fails, an
immediate power cut may lose it. A later successful barrier for a
different group can make that same commit durable. Sequence numbers do
not define a global order.

Stop using a failed session. Preserve the image and check all groups on
stable storage before deciding what to retry. Reopen with fresh state.
The journal fences reuse and installation against earlier writes.
Never infer rollback from a failed sync or blindly repeat an append.
Independent pending groups can restart in either order. No operation
here requires atomic publication across two groups. [CONC2](conc2.md#durability-and-shared-errors)
coordinates failures and barriers across the open groups.

## File data integrity remains open

CRC32C covers metadata and active redo payloads. After checkpoint, FSCK
cannot verify arbitrary file bytes or distinguish all stale allocations.
The reserved row words must stay zero. Before freezing a future integrity
format, define an incompatible opt-in version or feature with space for
a checksummed integrity root per group. Bind each digest to the volume,
group, inode, logical and physical address and allocation generation.
Publish digest updates and ownership changes atomically with the data,
including overwrites that currently skip catalog publication. Specify
sparse holes, partial tails, reuse, verification on read, replay and
offline checks, algorithm choice, space accounting and repair policy.
A digest alone gives no trusted replacement for damaged data.

## Verification

- [Simulator cases](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/groups.rs) check
  golden directory bytes, ownership fields, the largest sparse geometry,
  interrupted format, commit and replay, sibling bytes and operation
  traces, both recovery orders and the ambiguous flush above. Resealed
  corruptions exercise foreign controls, destinations, pages and extents.
- [Linux image tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/images/groups.rs) exercise
  CLI compatibility, local exhaustion and reuse, admission, aggregate
  diagnosis and failure attribution. The [mounted test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted.rs)
  checks explicit selection, exclusive locking and distinct contents under
  the same name across remounts in both cache modes.

These checks cover bounded examples on simulated media and private
regular files. See [FSCK2](repair.md) for offline group repair. Broad
hostile-image qualification, physical power loss and performance
measurements remain on the [work checklist](TODO.md#milestone-order-after-harden5).
