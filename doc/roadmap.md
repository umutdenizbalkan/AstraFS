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

PERF1, PERF2 and PERF3 are merged. The [XFS review](xfs-review.md)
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

## Proposed pull requests

| Order | Scope | Evidence required before moving on |
| --- | --- | --- |
| 1 · AFS-READ1 | Read handoff comparison | Register a [revised guardrail and a mixed workload](read1.md#before-another-comparison). Rerun the [READ1 harness](read1.md#reproduction) on dedicated Linux hardware with all four builds. Compare the [candidate](read1.md#candidate-comparison) only if the entry conditions hold. Preserve interruption, one reply, writer admission and shutdown. |
| 2 · AFS-LINUX2 | Sync and cache semantics | Reproduce delayed backing errors and uncertain syncs, dirty mappings, sparse copies, truncate and refused punch under pressure. Gate more precise seeks and any writeback changes on remount and content checks. |
| 3 · AFS-MEDIA1 | Disposable virtual device backend | Prove target identity, geometry, exclusive access, in-use refusal, explicit consent, sync failure, unplug and reopen. Keep image-only guards intact. |
| 4 · AFS-MEDIA2 | Disposable USB qualification | Format, copy a multi-gigabyte file, sync, unmount, reconnect, check, remount, verify every byte and play with seeks. Repeat with interrupted copies and defined persistence expectations. |
| 5 · AFS-PERF5 | Dedicated NVMe comparison | After device admission, compare the same POSIX operations and durability boundaries on AstraFS and XFS. Report [library and backing controls](xfs-review.md#experiments-and-gates) separately. |

READ1 found a [per-mount admission limit](read1.md#findings-on-a-hosted-vm)
on hosted VMs. Deferring admission raised that limit there but failed its
registered guardrail. Changing the mounted default waits for dedicated hardware. [CONC3](conc3.md) tackles the
[PERF4 admission problem](perf4.md#fairness-before-admission) on images.
Before changing the mounted protocol,
require independent writer progress, cancellation and reply ordering,
dirty-range and delayed-error checks, and renewed crash evidence.
MEDIA1 depends on the tools and Linux failure checks. MEDIA2 needs a
separately approved disposable device. See [management and removable
media](management.md) for the acceptance details.

Before production, qualify post-checkpoint data integrity, metadata
capacity, sustained workloads larger than RAM and physical power loss.
Keep async I/O, kernel integration, snapshots and the YARM userspace
port separate from these Linux image experiments.
