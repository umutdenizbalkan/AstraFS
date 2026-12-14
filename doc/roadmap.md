# AstraFS review roadmap

The [work checklist](TODO.md) tracks completion. The [release gates](production-readiness.md)
remain separate. The proposed changes below are review units, with no
promised dates or reserved GitHub numbers.

## Current review stack

| Change | Review focus |
| --- | --- |
| [#25 · PERF1](https://github.com/umutdenizbalkan/AstraFS/pull/25) | Merged buffered control and ext4, XFS and Btrfs comparison |
| [#26 · PERF2](https://github.com/umutdenizbalkan/AstraFS/pull/26) | Five barriers, publication before drain and crash evidence for preformed groups |
| [#27 · PERF3](https://github.com/umutdenizbalkan/AstraFS/pull/27) on PERF2 | Controlled Linux reads, independent arrivals, [queue failures and sync boundaries](perf3.md) |

Review PERF2 first. Compare PERF3 against PERF2 so the journal changes
are reviewed once. Neither experiment authorizes a mounted policy change.

## Proposed pull requests

| Order | Scope | Evidence required before moving on |
| --- | --- | --- |
| 1 · AFS-TOOLS1 | Unified image CLI | Share typed operations with `astrafs-linux`. Compare format, inspect, check, explicit repair and mount results and refusals on identical fixtures. |
| 2 · AFS-TOOLS2 | Linux compatibility helpers | Test `mkfs.astrafs` and `fsck.astrafs` discovery, read-only checks, flags, exit bits and refusal on unsupported targets in a disposable guest. Keep automatic repair off. |
| 3 · AFS-READ1 | Read handoff comparison | Reproduce PERF3 with counters disabled and enabled, larger fragmented files, several clients and multiple groups on dedicated Linux hardware. Compare a single handoff change only if transport cost warrants it. Preserve interruption, one reply, writer admission and shutdown. |
| 4 · AFS-PERF4 | Adaptive queue policy in isolation | Compare immediate dispatch, fixed and adaptive windows across low load, bursts and saturation. Report per-producer tails, deadline misses and fairness. Repeat the fault matrix for policy changes. Keep mount integration a separate decision. |
| 5 · AFS-LINUX2 | Sync and cache semantics | Reproduce delayed backing errors and uncertain syncs, dirty mappings, sparse copies, truncate and refused punch under pressure. Gate more precise seeks and any writeback changes on remount and content checks. |
| 6 · AFS-MEDIA1 | Disposable virtual device backend | Prove target identity, geometry, exclusive access, in-use refusal, explicit consent, sync failure, unplug and reopen. Keep image-only guards intact. |
| 7 · AFS-MEDIA2 | Disposable USB qualification | Format, copy a multi-gigabyte file, sync, unmount, reconnect, check, remount, verify every byte and play with seeks. Repeat with interrupted copies and defined persistence expectations. |

The tools can progress independently of the two performance experiments.
MEDIA1 depends on the tools and Linux failure checks. MEDIA2 needs a
separately approved disposable device. See [management and removable
media](management.md) for the acceptance details.

Before production, qualify post-checkpoint data integrity, metadata
capacity, sustained workloads larger than RAM and physical power loss.
Keep async I/O, kernel integration, snapshots and the YARM userspace
port separate from these Linux image experiments.
