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

The changes above have merged. The [XFS review](xfs-review.md)
explains which comparisons have matching workloads, and why a fixed wait
cannot help the single-client control. Mounted durability remains unchanged.

[AFS-LINUX2](linux2.md) is ready for review. It checks one-shot backing
failures, each durability call, a failing second root, predicted recovery
and a combined sparse mapping schedule in both cache modes. It found no
production defect. Real hardware, sustained reclaim, forced teardown and
physical power loss remain open. MEDIA1 still needs an approved disposable
virtual block device.

[AFS-TOOLS1 · #28](https://github.com/umutdenizbalkan/AstraFS/pull/28) adds the [unified image CLI](management.md). It shares the
Linux operations with `astrafs-linux` and preserves the legacy command grammar.

[AFS-TOOLS2 · #29](https://github.com/umutdenizbalkan/AstraFS/pull/29) adds [Linux helpers](management.md#compatibility-gate)
for private images. It tests real dispatcher behavior, generator discovery
and refusal of a regular file by systemd-fsck. Device and live boot checks
depend on MEDIA1. Reuse the [restart contract](crash-contract.md) before
changing publication, drain or sync boundaries.

## Production roadmap

**AFS-LINUX2 is next.** READ1 has a hosted result. Its dedicated hardware
follow-up can run separately. The order below guides review. A device or
performance milestone can wait for hardware while independent design work
continues. Check off only the evidence actually obtained in the
[work checklist](TODO.md).

### Linux and removable media

| Order | Milestone | Evidence to collect |
| ---: | --- | --- |
| 1 | AFS-READ1 | [Hosted comparison complete](read1.md#decision). Keep the default dispatcher. Register [new criteria and a mixed workload](read1.md#before-another-comparison) before another comparison. Recheck the baseline on dedicated Linux hardware and compare all four builds only if the entry conditions hold. |
| 2 | AFS-LINUX2 | Extend [controlled backing errors](harden2.md#backing-errors) and [mapping tests](harden5.md#mapped-bytes-and-invalidation) in both cache modes. Verify delayed errors, uncertain syncs, dirty sparse copies, truncate, regrowth and refused hole punches under pressure. Check recovered bytes and allocation after remount. |
| 3 | AFS-MEDIA1 | Admit a disposable virtual block device only after proving identity, geometry, exclusive access, in-use refusal and explicit consent. Test sync failure, removal and reopen. Keep regular-image protections intact. |
| 4 | AFS-MEDIA2 | On a separately approved disposable USB drive, format, copy a multi-gigabyte media file, sync, unmount, reconnect, check offline, remount, verify every byte and play with seeks. Repeat with interrupted copies and defined persistence expectations. |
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
| 6 | AFS-INTEGRITY1 | Define post-checkpoint file-data protection. Test persistent checksums bound to file, range and version, atomic data and checksum updates, corruption detection, read errors and offline scrubbing. Measure CPU and write amplification. Specify the separate threat model for authentication. |
| 7 | AFS-META1 | Specify versioned dynamic metadata, durable roots, page ownership, space reservations, bounded traversal and migration from existing layouts. Account for integrity records. Define compatibility, refusal and crash states before changing allocation. |
| 8 | AFS-META2 | Implement growth beyond the fixed catalog within a group. Test exhaustion, interrupted root publication, recovery, delayed reclamation, stale page reuse and independent offline ownership checks. Verify old formats against the META1 contract. |

Coordinate the integrity record design with META1 before committing to
a permanent layout. A checksum mismatch can establish damage. Repair
still requires a trustworthy source. Dynamic metadata within a group
leaves group geometry, a shared namespace and atomic cross-group changes
as [separate decisions](TODO.md#later-design-and-performance-work).
Preserve independent roots and cross-root `EXDEV` until those decisions
have recovery evidence.

### Linux behavior and qualification

| Order | Milestone | Evidence to collect |
| ---: | --- | --- |
| 9 | AFS-POSIX1 | Persist ownership, modes and timestamps. Test authorization, failed updates and restart before widening the current single-user access model. |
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
audit. No milestone grants a general production recommendation. Async
I/O, kernel integration, snapshots and the YARM userspace port remain
separate work.
