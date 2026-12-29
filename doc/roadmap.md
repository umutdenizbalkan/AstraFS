# AstraFS review roadmap

The [work checklist](TODO.md) tracks completion. The [release gates](production-readiness.md)
remain separate. The proposed changes below are review units, with no
promised dates or reserved GitHub numbers.

## Performance baselines and current work

| Change | Review focus |
| --- | --- |
| [#25 · PERF1](https://github.com/umutdenizbalkan/AstraFS/pull/25) | Merged buffered control and ext4, XFS and Btrfs comparison |
| [#26 · PERF2](https://github.com/umutdenizbalkan/AstraFS/pull/26) | Five barriers, publication before drain and crash evidence for preformed groups |
| [#27 · PERF3](https://github.com/umutdenizbalkan/AstraFS/pull/27) | Controlled Linux reads, independent arrivals, [queue failures and sync boundaries](perf3.md) |
| [#30 · PERF4](https://github.com/umutdenizbalkan/AstraFS/pull/30) | [Ready-only grouping](perf4.md) with matched single and fixed controls, producer delays and all four prefix sizes |
| [#31 · CONC3](https://github.com/umutdenizbalkan/AstraFS/pull/31) | [Ordered capacity waiters and active burst grouping](conc3.md) in the isolated example |
| [#32 · READ1](https://github.com/umutdenizbalkan/AstraFS/pull/32) | [Read handoff](read1.md) with counters absent and enabled, larger and fragmented files, several clients and two active roots on a hosted VM. An opt-in deferred-admission candidate was compared and [rejected](read1.md#decision) |
| [#34 · LINUX2](https://github.com/umutdenizbalkan/AstraFS/pull/34) | [One-shot backing failures](linux2.md#failure-matrix), each durability call, a failing second root and a combined sparse schedule in both cache modes |

The changes above have merged. The [XFS review](xfs-review.md)
explains which comparisons have matching workloads, and why a fixed wait
cannot help the single-client control. Mounted durability remains unchanged.

[AFS-LINUX2](linux2.md) has merged. It checks one-shot backing failures,
each durability call, a failing second root, predicted recovery and a
combined sparse mapping schedule in both cache modes. It found no
production defect. Real hardware, sustained reclaim, forced teardown and
physical power loss remain open.

[AFS-FORMAT1](format1.md) specifies one versioned on-disk layout for dynamic
metadata, file data outside the journal, per-block data digests and POSIX
attributes. The owner recorded its [decisions](format1.md#decisions) on
2026-12-18 and accepted the coverage correction and amendment A1 on 2026-12-21
([A1 decisions](format1.md#a1-decisions)). The owner decided the damage policy
Q6 and the tail fallback Q7 on 2026-12-25 ([record](q6-q7-outcome.md)). The
format stays provisional until its [freeze
conditions](format1.md#implementation-plan) hold. META2a's [provisional
codecs](format2-codecs.md) now encode and decode its blocks without a mount
path, and META2b runs its [formatter and journal](format2-journal.md) in the
simulator. META2c.1 adds [tree traversal and allocation](format2-trees.md)
there, META2c.2 [inode and directory trees](format2-namespace.md), META2c.3
[file contents and mappings](format2-mappings.md), and META2c.4 [orphans and
reclamation](format2-orphans.md). META2c.5 adds an [offline checker and golden
images](format2-fsck.md). See the [mainline track](#mainline-track) for its
place in the order.

[AFS-TOOLS1 · #28](https://github.com/umutdenizbalkan/AstraFS/pull/28) adds the [unified image CLI](management.md). It shares the
Linux operations with `astrafs-linux` and preserves the legacy command grammar.

[AFS-TOOLS2 · #29](https://github.com/umutdenizbalkan/AstraFS/pull/29) adds [Linux helpers](management.md#compatibility-gate)
for private images. It tests real dispatcher behavior, generator discovery
and refusal of a regular file by systemd-fsck. Device and live boot checks
depend on MEDIA1. Reuse the [restart contract](crash-contract.md) before
changing publication, drain or sync boundaries.

## Production roadmap

**AFS-LINUX2, the [FORMAT1](format1.md) specification and the [FSTESTS1
baseline](fstests1.md) are complete. The FORMAT1 implementation stages have
begun: META2a's [provisional codecs](format2-codecs.md) are merged, and so are
META2b's [formatter and journal 5](format2-journal.md). META2c.1 adds [tree
traversal and group allocation](format2-trees.md), META2c.2 [inode and
directory trees](format2-namespace.md), META2c.3 [file contents and
mappings](format2-mappings.md), META2c.4 [orphans and
reclamation](format2-orphans.md) and META2c.5 an [offline checker with golden
images](format2-fsck.md). META2c.6 [crashed the real
operations](format2-crash.md) in every mode. META2c.7 added the [creation
of symlinks](format2-namespace.md#symlinks) and an [opt-in Linux
mount](format2-mount.md) with end-to-end tests. The mount runs one checkpoint
after 5 idle seconds and returns `EIO` for `Chunk`. AFS-POSIX1 adds [owners,
modes, times and all file types](posix1.md) to it. The freeze waits for
the owner ([decisions of
2026-12-25](format1.md#decisions-of-2026-12-25)). The owner accepted the
[checksum coverage correction](format1.md#checksum-coverage) and [amendment
A1](format1.md#a1-review-follow-up) on 2026-12-21 and chose R2 and F1 ([A1
decisions](format1.md#a1-decisions)). Q6 and Q7 were decided on 2026-12-25 and
are implemented in the simulator: mirrored tails, a tail repair and gap
evidence ([record](q6-q7-outcome.md)). The newest acknowledged transaction
keeps an accepted window. Q8, retaining or rereading images in recovery, was
decided on 2026-12-21: retention, which changes no layout.** The [mainline
track](#mainline-track) sets the current order. The tables below show
dependencies between the qualification milestones. META1, META2, INTEGRITY1
and POSIX1 now implement the FORMAT1 design. A device or performance milestone
can wait for hardware while independent design work continues. Check off only
the evidence actually obtained in the [work checklist](TODO.md).

### Linux and removable media

| Order | Milestone | Evidence to collect |
| ---: | --- | --- |
| 1 | AFS-READ1 | [Hosted comparison complete](read1.md#decision). Keep the default dispatcher. The dedicated hardware recheck is [deferred](#deferred-work). Register [new criteria and a mixed workload](read1.md#before-another-comparison) before another comparison. |
| 2 | AFS-LINUX2 | [Complete](linux2.md). Controlled backing errors and mapping tests in both cache modes, with recovered bytes checked after remount. |
| 3 | AFS-MEDIA1 | Deferred until FORMAT1 lands. Admit a disposable virtual block device only after proving identity, geometry, exclusive access, in-use refusal and explicit consent. Test sync failure, removal and reopen. Keep regular-image protections intact. |
| 4 | AFS-MEDIA2 | Deferred until FORMAT1 lands. On a separately approved disposable USB drive, format, copy a multi-gigabyte media file, sync, unmount, reconnect, check offline, remount, verify every byte and play with seeks. Repeat with interrupted copies and defined persistence expectations. |
| 5 | AFS-PERF5 | After device admission, compare matched POSIX operations and durability on dedicated NVMe against XFS. Report [API and backing controls](xfs-review.md#experiments-and-gates) separately. Repeat affected workloads after format or durability changes. |

MEDIA1 depends on LINUX2 failure handling and the existing [management
tools](management.md). Resolve or explicitly exclude ambiguous restart
states under the [crash contract](crash-contract.md) before claiming
device support. MEDIA2 depends on MEDIA1. A successful
[USB round trip](management.md#removable-media-acceptance) qualifies
that workflow on the tested device. Physical power loss has a separate
gate in POWER1.

### Integrity and metadata

| Order | Milestone | Evidence to collect |
| ---: | --- | --- |
| 6 | AFS-INTEGRITY1 | Implement the [FORMAT1 integrity design](format1.md#file-data-integrity). Test persistent checksums bound to file, range and version, atomic data and checksum updates, corruption detection, read errors and offline scrubbing. Implement the XXH64 data digests that [A1](format1.md#a1-review-follow-up) specifies in safe Rust, usable without `std`, after a dependency review, and measure them. The faster CRC32C for metadata came with [METAPERF1](metaperf1.md#crc32c). Add `mkfs --no-integrity`. Measure CPU and write amplification, and time both commit orders to [choose the default](format1.md#choosing-the-commit-order). Specify the separate threat model for authentication. [Partly done](integrity1.md): the tests and the scrub exist, one byte limit is missed, and the timed trials on the registered machines are open. The defaults did not change. |
| 7 | AFS-META1 | Accept the [FORMAT1 layout](format1.md) with its recorded [decisions](format1.md#decisions), and freeze it under the [freeze conditions](format1.md#implementation-plan): codecs, golden vectors and golden images confirm it. The Q6 mechanism and the tail-fallback policy are [decided and tested](q6-q7-outcome.md). It specifies versioned dynamic metadata, durable roots, block ownership, space reservations, bounded traversal, integrity records, compatibility, refusal, crash states and migration from existing layouts. |
| 8 | AFS-META2 | Implement [FORMAT1 stages 1–3](format1.md#implementation-plan): growth beyond the fixed catalog within a group. Test exhaustion, interrupted root publication, recovery, delayed reclamation, stale page reuse and independent offline ownership checks. Verify old formats against the META1 contract. |

FORMAT1 places the integrity records and dynamic metadata in one
layout. A checksum mismatch can establish damage. Repair still requires
a trustworthy source. Dynamic metadata within a group
leaves group geometry, a shared namespace and atomic cross-group changes
as [separate decisions](TODO.md#later-design-and-performance-work).
Preserve independent roots and cross-root `EXDEV` until those decisions
have recovery evidence.

### Linux behavior and qualification

| Order | Milestone | Evidence to collect |
| ---: | --- | --- |
| 9 | AFS-POSIX1 | [Done](posix1.md) on the format 2 mount. Implement the [FORMAT1 inode attributes](format1.md#inodes). Persist ownership, modes and timestamps. Test authorization, failed updates and restart before widening the current single-user access model. |
| 10 | AFS-CONC4 | Qualify mounted readers and writers under saturation, cancellation, stalled I/O and shutdown. Verify ordering, one reply, safe reuse, error reporting and progress under stated service assumptions. Repeat crash checks for any change to publication or acknowledgement. |
| 11 | AFS-POSIX2 | Add extended attributes, ACLs and quotas with bounded storage. Verify permission checks, accounting, rollback, space exhaustion and recovery. |
| 12 | AFS-SOAK1 | Run reproducible long mixed workloads larger than RAM. Exercise near-full volumes, fragmentation, reclaim, repeated remounts and interrupted recovery. Compare bytes and accounting with an independent model and retain failing seeds. |
| 13 | AFS-POWER1 | On explicitly approved sacrificial hardware, interrupt power around publication, checkpoint and caller sync. Preserve an independent record of acknowledgements. Verify allowed restart states, repeat recovery, check offline and publish results per device and storage stack. |

The [CONC3 queue](conc3.md) remains isolated. Writeback and deferred
read admission remain experimental. Keep each change to mounted behavior
behind its own correctness and performance evidence. Repeat affected
qualification after changes to the filesystem, storage stack or device.

The [production checklist](production-readiness.md) also requires
bounded recovery of untrusted images and a current platform boundary
audit. No milestone grants a general production recommendation. Kernel
integration follows the [mainline track](#mainline-track). Async I/O,
snapshots and the YARM userspace port remain separate work.

## Mainline track

The long-term goal is an in-kernel Linux filesystem. It should be fast,
safe on corrupted or hostile images and strong enough for mainline
review. RFC1 tests this positioning: "a Rust filesystem built to mount
untrusted media safely."

### Where the code stands

These points were checked against the code on `main` after LINUX2. The CRC32C has
changed since.

- The [portable core](../core/src/lib.rs) is `no_std` and forbids unsafe
  code. It uses 4 KiB blocks and a CRC32C from tables, with [16 bytes for each
  step](metaperf1.md#crc32c).
- Images use header version 0, or version 1 for up to 64 groups. Catalogs
  are compact 1, paged 2, incremental 3 or grouped 4, each with its own
  journal record version. A transaction carries at most 251 block images.
- Each group's metadata is a fixed catalog of at most four pages, which
  holds at most 335 inodes. Mounting loads the whole namespace into
  memory. The [Linux tables](../platform/linux/src/workspace.rs) admit
  512 inodes and 256 open files.
- File data passes through the redo journal. Each transaction takes four
  flushes before the caller's sync. One Linux write transaction carries
  at most 32 data blocks.
- Linux mounts regular-file images through FUSE with `fuser` 0.20.0.
  Write-through is the default and writeback is experimental.
- With the older formats, only regular files and directories exist. Modes are fixed at 0o700 and
  0o600, owners are the daemon's and every timestamp is the epoch. The
  mount refuses `chmod`, `chown` and `fallocate`, and has no symlinks,
  device nodes, FIFOs, sockets or extended attributes. The opt-in mount of
  format 2 [stores owners, modes and times](posix1.md) and has all file types.
- CRC32C covers metadata and redo payloads only. File data has no
  checksum after checkpoint.
- `astrafs`, `mkfs.astrafs` and `fsck.astrafs` format, check and repair
  private images offline. Six fuzz targets cover the legacy structures.
- No kernel code or device admission exists yet. The
  [FSTESTS1 baseline](fstests1.md) of 2026-12-18 passed 80 of 801 generic
  `auto` tests on the FUSE mount, with no crash or image damage.
- On the emulated guest, synced operations are 8–10× slower than XFS,
  mostly in flushes ([XFS review](xfs-review.md)).

### Context

These observations date from 2026-12-17.

- The kernel guide for [adding new filesystems](https://docs.kernel.org/filesystems/adding-new-filesystems.html)
  was added in Linux 7.2. A new filesystem must:
  - explain why FUSE is not enough;
  - use folios and iomap, not buffer heads;
  - ship mkfs, and fsck is strongly recommended;
  - report fstests pass, fail and not-applicable results;
  - have a `MAINTAINERS` entry, preferably with two or more maintainers;
  - handle corrupted images without memory corruption, hangs or crashes;
  - develop in public on linux-fsdevel.

  Volunteer-only projects get more scrutiny. Maintaining the filesystem
  out of tree first shows commitment.
- Mainline has no Rust bindings for a read-write block filesystem.
  Wedson Almeida Filho's 2023–24 VFS RFCs covered only read-only
  filesystems and stalled in VFS review. Reviewers asked for a read-write
  ext2 clone first. They also objected to bindings buried in one
  filesystem. A 2024 Rust EROFS RFC mixed Rust and C behind an
  experimental option. The leading option for AstraFS is C VFS glue over
  the Rust core. Decide at RFC1 or KERNEL1, after asking linux-fsdevel.
- bcachefs 1.40 (2026-12-12) is fully Rust and out of tree. It converted
  incrementally: first userspace, then tests in the module, then the core.
  It ships prebuilt signed modules because DKMS needs the exact `rustc`.
  This shows that Rust can reach the VFS out of tree. It says nothing about
  mainline acceptance.
- Darrick Wong's fuse-iomap lets the server supply mappings. The kernel
  caches them and moves file data itself. Metadata operations still go
  to the server.
  - Buffered streaming in fuse2fs went from 60–90 MB/s to 2–2.5 GB/s,
    against about 1.6 GB/s for in-kernel ext4.
  - Direct streaming reached 2.5–8 GB/s, against 2.6–8.5 GB/s for the
    kernel.
  - Random I/O reached about 85% of kernel speed buffered and 80% direct.
  - It is not in mainline as of 7.4-rc7 and needs `CAP_SYS_RAWIO` today.

  Linux 7.3 added io_uring buffer pools and zero-copy to classic FUSE.
- The [largest gaps against XFS](xfs-review.md) are 8.00× for 4 KiB
  overwrite and `fsync`, 8.25× for 128 KiB overwrite and sync, 9.94× for
  rename and directory sync, and 4.22× for the first random 4 KiB read.
  The first three are sync-bound. FUSE transport is not their main cost.

### Order

1. **AFS-FSTESTS1** — Run fstests on the current FUSE mount. Record the
   kernel, fstests revision, configuration and every test as pass, fail or
   not applicable.
   - Verifies a reproducible baseline and the reason for each exclusion.
   - Excludes fixes and new features.
   - FORMAT1 implementation does not land before this baseline exists.
   - Done on 2026-12-18: the [baseline](fstests1.md) and its
     [per-test results](fstests1.csv).
2. **AFS-FORMAT1** — Specify [format 2](format1.md) and record its
   [decisions](format1.md#decisions), done on 2026-12-18. Then implement it
   as META2, INTEGRITY1 and POSIX1 in the [staged plan](format1.md#implementation-plan).
   The [checksum coverage](format1.md#checksum-coverage) correction of
   2026-12-21, with [reference vectors](format1-crc.md), and
   [amendment A1](format1.md#a1-review-follow-up) of the same date were
   accepted on 2026-12-21 with clarifications
   ([A1 decisions](format1.md#a1-decisions)). A1 brings XXH64 data digests,
   refusal of current-epoch chain conflicts, an epoch that retires
   discarded history (R2) and an install floor that covers installation
   (F1), with [tail vectors](format1-crc.md#epoch-and-install-floor-vectors)
   and a [restart model](format1-model.md). META2a's
   [codecs](format2-codecs.md) are written and stay provisional; the
   owner confirmed their three [rules](format2-codecs.md#confirmed-rules) on
   2026-12-22. The
   [Q6 policy](format1.md#journal-damage-after-acknowledgement) and the
   [tail fallback](format1.md#tail-fallback) were decided on 2026-12-25
   ([record](q6-q7-outcome.md)). The
   [freeze conditions](format1.md#implementation-plan) name what remains.
   [META2c.6](format2-crash.md), [META2c.7](format2-mount.md) and a tested
   [POSIX1](posix1.md) are there, and the owner decides. Until
   then no public command formats a version 2 volume without an explicit
   experimental option. Xattrs, quotas and hybrid images may change behind their
   feature bits until first use
   ([decided 2026-12-25](format1.md#decisions-of-2026-12-25)).
   - Verifies the recorded decisions now and the frozen layout after those
     conditions hold. Each implementation stage verifies its own
     crash matrix, fuzz targets, golden images and guardrails.
   - Excludes kernel code, shared namespaces and authentication.
3. **AFS-KCORE1** — Make the core usable inside a kernel module. Support
   format 2 only. Use fallible allocation everywhere and bound stack use.
   Keep input paths free of panics. Build with the kernel's Rust toolchain.
   Settle the [kernel needs for data digests](format1.md#data-checksums-in-the-kernel):
   stable pages during writeback, so that an `mmap` store cannot change a
   block between digest computation and the device write, and verification
   before a folio is marked up to date.
   - Verifies a kernel-compatible build, the fuzz corpus and no panics on
     hostile images. It records how the driver uses iomap's read, direct
     I/O and writeback hooks for digests.
   - Excludes the module itself and VFS glue.
4. **AFS-FUSEIOMAP1** — Serve format-2 mappings through fuse-iomap where
   the kernel offers it. Compare it with classic FUSE, including the
   Linux 7.3 io_uring buffer pools.
   - Verifies the data path, mapping invalidation and the integrity
     handling described in the [FORMAT1 risks](format1.md#risks). It also
     produces the measured answer to "why is FUSE not enough".
   - Excludes making it the default while fuse-iomap is outside mainline.
5. **AFS-RFC1** — Post an RFC to linux-fsdevel. Include the positioning,
   the format, fstests results, the fuzzing and corruption evidence, the
   FUSE comparison and a maintainer plan. Ask about C VFS glue over the
   Rust core versus Rust VFS bindings.
   - Verifies public review and recorded feedback.
   - Excludes a merge request.
6. **AFS-KERNEL1** — Build an out-of-tree module with folios and iomap,
   using the language boundary chosen after RFC1. Ship mkfs and fsck.
   Run fstests and a corrupted-image campaign with kernel debugging
   enabled. Develop in public and maintain out of tree first. Its Kconfig
   entry says `depends on 64BIT` ([decision of
   2026-12-26](format1.md#64-bit-targets-only)).
   - Verifies the kernel guide's technical bar with published results.
   - Excludes mainline submission.
7. **AFS-UPSTREAM1** — Submit for mainline once the kernel guide's entry
   conditions hold. These include a `MAINTAINERS` entry, preferably with
   two or more maintainers, and sustained public development.
   - Verifies the submission and the review record.
   - Excludes any promise of acceptance.

### Deferred work

- READ1 on dedicated hardware.
- The [CONC3 queue](conc3.md) and other FUSE dispatcher tuning. The
  measured gaps are sync-bound, and FUSEIOMAP1 and KERNEL1 replace the
  dispatcher path.
- MEDIA1 and MEDIA2, until FORMAT1 lands. MEDIA1 also still needs an
  approved disposable virtual block device.

The production gates in [readiness](production-readiness.md#mainline-entry)
list the evidence each step must produce.
