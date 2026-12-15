# AstraFS and XFS · What the measurements establish

**Keep the tree and mounted durability protocol unchanged.** Optimize for
a specific workload first. Start with independent 4 KiB overwrites of
already allocated ranges by concurrent clients. Measure time to durable
completion, time through checkpoint, and the cost to a lone writer.
Retain the single-client sync test even if the concurrent case improves.

## What was measured

The [PERF1 trials](perf1.csv) compared a FUSE mount backed by an ext4
regular file with XFS in the guest kernel. Both ran in the same software
emulated guest. Each row below compares the median of six trials on each
path. The ratios use unrounded rates.

| Single-client workload | AstraFS FUSE | XFS | XFS / AstraFS |
| --- | ---: | ---: | ---: |
| First random 4 KiB read, IOPS | 1,396.2 | 5,893.5 | 4.22× |
| 4 KiB overwrite and file sync, ops/s | 89.8 | 718.0 | 8.00× |
| 128 KiB overwrite and file sync, MiB/s | 6.52 | 53.77 | 8.25× |
| Rename and directory sync, ops/s | 75.7 | 752.5 | 9.94× |

These are end-to-end stack comparisons. [XFS allocation groups](https://www.kernel.org/pub/linux/utils/fs/xfs/docs/xfs_filesystem_structure.pdf)
and [delayed metadata logging](https://docs.kernel.org/filesystems/xfs/xfs-delayed-logging-design.html)
suggest design questions. These trials did not instrument XFS internals
or establish how much of the gap comes from any particular mechanism.
There was only one issuing client in each of these tests. They cannot
measure writer contention and batching has no peers to collect.

### Durability

In [PERF2](perf2.csv) the median of each trial's total flush time divided
by elapsed time was 82.9% for 4 KiB overwrites, 63.3% for 128 KiB overwrites
and 69.2% for renames on the mount. Each tested transaction plus explicit
sync issued five **backing barrier calls**. The application crosses FUSE
to submit operations. The daemon then calls the backing filesystem. Five
barriers do not imply five FUSE round trips or five physical media flushes.

Four journal barriers protect the current single-slot protocol. The
fifth, caller sync, occupied 3.1% of the 4 KiB workload and can report
delayed errors. Even removing its entire measured cost would leave most
of the gap. A lone writer needs a separately proven publication and
checkpoint design or a cheaper backing path. Early acknowledgement alone
does not recover throughput while the next commit waits for log reuse.
See [the interruption witnesses](perf2.md#five-barriers).

### Reads

[PERF3](perf3-reads.csv) used a different hosted Linux VM. After eviction,
the median first-pass FUSE mean was 158.42 µs per application read.
Backing positional reads took 109.42 µs, dispatch 8.10 µs, worker
handoff 11.35 µs and reply 5.35 µs. The API control averaged 92.72 µs
with 90.16 µs in positional reads. The backing component itself changed.
Avoid assigning the difference between API and mount entirely to IPC.
The roughly 24 µs left by subtracting the FUSE columns is not a measured
kernel delay. Timers can overlap, the medians were computed independently,
and other work includes checks and copies.

Mounted repeats produced zero worker jobs. Treat them as cache hits.
Mapping took 0.112 µs per first-pass read after eviction and 0.118 µs
with resident backing on the recorded runner. This covers a small dense
stream. Larger fragmented indexes, allocation and multi-group lookup need
separate tests. The [second runner](https://github.com/umutdenizbalkan/AstraFS/pull/27)
also showed meaningful timing variability.

### Grouping

The [queue trials](perf3-queue.csv) compared two widths on one isolated
publisher. Under pressure the median paired throughput ratio was 3.65×.
Dividing the two median rates (4,405 and 1,126 writes/s) gives 3.91×.
Those are different statistics. Under pressure the grouped path cut
512 barriers to 128 per 128 writes. With 16 explicit sync boundaries,
the paired ratio was 2.28×. With spaced arrivals it was 1.00× and the
median paired acknowledgement p50 increased by 246 µs.

The queue measures mapped overwrites on one file, with exclusive
publication and a separate drain. Normal members receive an early durable
publication acknowledgement. Each explicit sync stands alone. Comparing
this rate to PERF1's per-write POSIX sync rate would change the host,
transport, concurrency and durability workload simultaneously.

## Experiments and gates

1. **Keep controls.** Recheck ordered reader admission, one reply,
   cancellation, grouped recovery, replay, torn writes and interrupted
   flushes. Keep precise sparse seeks gated on dirty-range reconciliation.
   A queue experiment can run independently. Mount integration also needs
   delayed-error delivery, starvation, teardown, writeback and sync tests.
2. **[Ready-only dispatch in PERF4](perf4.md).** If one member is ready, issue
   immediately. If several are already admitted, seal the largest legal FIFO
   prefix up to four without crossing a sync or repeated block. Compare
   width one, fixed wait and ready-only under spaced, burst and sustained
   arrivals. Measure per-producer slip, backpressure, expiry, fairness,
   commit sizes and tails. Check for actual latency regressions even with
   zero intentional delay. Require the queue fault matrix plus new schedules
   for every changed publication, drain or acknowledgement boundary.
3. **Separate the paths.** Keep a matched POSIX FUSE versus XFS lane.
   Instrument the library and the regular-file backend as controls.
   Change one factor at a time for handoff, copies, aligned direct I/O,
   asynchronous submission and eventually an approved device backend.
   A direct library result cannot by itself establish a mounted XFS win.
   Keep kernel integration and the YARM port independent of this comparison.
4. **Qualify on dedicated NVMe.** Use equivalent media and capacity,
   filesystem settings, cache states, preconditioning, workload seeds,
   concurrency and sync contracts. Compare one and many clients, sync per
   write and an explicit batch sync on both paths. Add sustained runs
   larger than RAM, realistic fragmentation and a separate append test.
   Report IOPS, MiB/s, CPU/op, p50/p99/p99.9, flushes, bytes written,
   queue depth, lock waits and trial spread. Repeat with probes off.
   Verify contents after reopen and exercise physical loss of power on
   approved disposable hardware before making durability claims.

Retain the [release gates](production-readiness.md) for hardware, unsafe
boundaries and data integrity. No NVMe, kernel port or physical power-loss
claim follows from these measurements.
