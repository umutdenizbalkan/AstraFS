# AFS-PERF3 · First reads and independently arriving writes

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

PERF3 keeps the tree, disk format, journal barriers and mounted write
protocol unchanged. Only the measurement example can create the queue.
See the [review sequence](roadmap.md).

## Findings on hosted Linux

[Source 910575f](https://github.com/umutdenizbalkan/AstraFS/commit/910575f232adfa204c92a7b3d9b8cb6e85751843)
ran on [one GitHub-hosted runner](https://github.com/umutdenizbalkan/AstraFS/actions/runs/49389767580/job/152010470141).
The pull request test tree matched that revision. The runner used native
x86-64 execution in a Microsoft VM with four available CPUs, AMD EPYC 9V74,
Linux 7.0.0-1020-azure, ext4, util-linux 2.41.3 and Rust 1.100.1.
This establishes a Linux VM baseline. Dedicated bare metal and physical
drive qualification remain open. Do not infer a speedup over the
[emulated PERF2 guest](perf2.md#first-4-kib-random-reads).

Twelve trials produced [96 read rows](perf3-reads.csv) and
[72 queue rows](perf3-queue.csv). Tables give medians across trials.
Calculate each rate as requests divided by trial seconds. Stage times
are per-trial means per application read. Percentiles are medians of
per-trial percentiles. The paired comparisons below use matching trial
numbers before taking the median. They can differ from ratios or
differences between columns.

### First and repeat reads

| Path | Backing at setup | Pass | IOPS | Wall µs/read | p99 µs | Dispatch µs | Worker µs | pread µs | Reply µs | Map µs |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| API | Evicted | First | 10,786 | 92.72 | 285.22 | — | — | 90.16 | — | 0.048 |
| FUSE | Evicted | First | 6,316 | 158.42 | 413.48 | 8.10 | 11.35 | 109.42 | 5.35 | 0.112 |
| API | Resident | First | 325,859 | 3.07 | 3.33 | — | — | 1.05 | — | 0.035 |
| FUSE | Resident | First | 20,563 | 48.63 | 65.08 | 7.96 | 11.09 | 1.38 | 6.01 | 0.118 |
| API | Evicted | Repeat | 328,828 | 3.04 | 3.46 | — | — | 1.07 | — | 0.036 |
| FUSE | Evicted | Repeat | 948,817 | 1.05 | 1.32 | — | — | — | — | — |
| API | Resident | Repeat | 346,692 | 2.88 | 3.26 | — | — | 0.92 | — | 0.036 |
| FUSE | Resident | Repeat | 997,907 | 1.00 | 1.23 | — | — | — | — | — |

Every evicted image went from zero to 69,632 resident bytes on open.
Every resident image stayed at 16 MiB through open. Across 98,304
application reads, the first mounted passes had 24,576 jobs, 24,576
worker reply attempts and 24,576 backing calls. Mounted repeats issued
**zero** jobs and backing calls. Their rates describe the kernel cache.

First-pass FUSE throughput after eviction ranged from 3,999 to 7,268
IOPS. Backing calls dominated this case. With the image already resident,
worker handoff alone took about 11 µs per read. Mapping took under 0.12 µs
in both first-pass medians. Keep the tree unchanged. Compare handoff
costs across clients and layouts before changing dispatch.

### Independent write submissions

| Load | Max group | Writes/s through drain | Commits | Flushes | Queue p50 µs | Ack p50 µs | Ack p99 µs | Drain p99 µs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Spaced | 1 | 818 | 128 | 512 | 12 | 411 | 19,524 | 20,131 |
| Spaced | 4 | 830 | 110 | 440 | 308 | 680 | 17,739 | 19,351 |
| Pressure | 1 | 1,126 | 128 | 512 | 5,387 | 7,205 | 37,570 | 37,917 |
| Pressure | 4 | 4,405 | 32 | 128 | 1,519 | 2,546 | 8,576 | 9,028 |
| Mixed sync | 1 | 1,230 | 128 | 528 | 5,413 | 7,171 | 30,352 | 30,695 |
| Mixed sync | 4 | 2,971 | 51 | 220 | 2,147 | 3,324 | 12,278 | 12,623 |

- Under pressure all 12 trials formed 32 full groups for 128 writes,
  cutting flushes by 75%. The median paired throughput ratio was 3.65×
  (range 2.02–5.27×). With 16 explicit syncs preserved per mixed trial
  the ratio was 2.28× (1.57–4.01×). Both workloads improved in every pair.
- At 1,200 µs spacing the paired throughput ratio was 1.00× (0.44–1.76×).
  Only six pairs improved. Median acknowledgement latency rose in nine
  pairs, with a median paired increase of 246 µs across all twelve.
  Do not put a fixed waiting window on the mounted path.
- The 9,216 writes include backpressured producers. Under pressure, median
  scheduling slip was 40.29 ms at width one and 8.24 ms at width four.
  Ack latency begins at actual offer. It excludes that slip. The target
  arrival schedule does not describe achieved IOPS. Each row has just
  128 samples, so its p99 is the second slowest observation. Repeat with
  longer runs and explicit fairness checks before choosing a policy.

## Read measurements

[reads3](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/read_profile.rs) creates a
private 16 MiB v3 regular image per condition. A single client reads all
1,024 blocks of a dense 4 MiB stream in a seeded random order twice.
Use the same order for four cases per trial. Rotate the starting case.

- Run the core API and a new write-through FUSE mount with the backing
  file evicted. Sync the file, request per-file eviction, and require
  `fincore` to report zero resident bytes. Never drop system caches.
- Repeat with the entire backing image read into cache. Require full
  residency. Record `prepared_bytes` before reopen and `opened_bytes`
  after opening the stream, immediately before timing. Opening reads
  metadata and can trigger readahead. These are snapshots of Linux page
  cache residency, with no control over device or hypervisor caches.
- Advise random access on the mounted file. Observe actual jobs, replies,
  block reads and backing calls. The repeat uses the same open descriptor.
  Check all bytes on both passes, then unmount, run offline diagnosis and
  verify the entire file through a fresh session.

Each row reports wall and process CPU totals, nearest-rank application
latencies and accumulated times in nanoseconds. Divide accumulated times
by application reads for a per-read comparison. Dispatch runs from just
after ticket registration through command pickup. Worker handoff spans
job creation through worker receipt. Reply times the winning worker's
`reply.data` or `reply.error` call. Kernel dispatch before the callback,
client wakeup and other scheduling costs are only partly visible.
The sampler waits for reply accounting after stopping its wall clock.
The core timer includes mapping and image access. The positional read
timer surrounds the backing syscall. Do not sum overlapping timers.
See [ownership and ordering](harden4.md).

## Queue contract

[queue3](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue/bench.rs) compares
width one with width four on the same opt-in v3 publisher. Four producer
threads offer 128 distinct mapped 4 KiB overwrites to one file. They
follow staggered schedules without waiting for each completion. Aggregate
spacing is 1,200 µs for spaced traffic and 25 µs under pressure. Mixed
traffic uses 25 µs and requests sync on every eighth planned write.
Alternate width order, rotate workloads and reuse offsets across controls.

- The [queue](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue.rs) admits
  eight waiting blocks plus one active batch. A blocked producer retains
  its own block. FIFO starts at admission. Scheduling and producer wakeup
  order can differ from planned arrival order. Fairness is unproven.
- Width one has no batching delay. Width four waits at most a nominal
  250 µs from the oldest admission to fill a batch. A full group, close,
  repeated offset, sync boundary or earlier deadline ends the wait.
  Busy service and scheduling can extend residence. The ten-second
  deadline covers admission and waiting to seal, never in-flight I/O.
- Cancellation removes a waiting member under the same mutex as sealing.
  The cutoff precedes publication. Once sealed, a request cannot be
  retracted, even if a receiver disappears. No queue mutex spans I/O.
  All writes in a batch share one commit sequence and publication result.
- Ordinary writes receive an acknowledgement after the publication
  barrier and a separate drain result after checkpoint. A drain failure
  leaves that acknowledgement intact. A sync write runs alone after all
  earlier drains and waits through its own checkpoint and caller sync.
  Later writes cannot cross it.
- Pre-publication, uncertain publication, committed drain and caller sync
  errors stop the service. Pending and future requests get a distinct
  unsubmitted result. A failed sync or uncertain publication can still
  leave durable bytes. Never silently retry.

Report scheduling slip from planned to actual offer, admission delay,
admission-to-seal wait and offer-to-acknowledgement and offer-to-drain
times. Completion timestamps come from the server, independent of when a
producer collects its tickets. Elapsed includes scheduling, backpressure,
final drain and joins. Queue controls share this protocol. A width-one
control still acknowledges a non-sync write before drain. Neither width
measures mounted write latency. Validate group sizes, one sync per
requested boundary, four flushes per commit plus caller syncs, offline
accounting and all reopened bytes outside timing.

## Crash and concurrency checks

[Queue tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue/tests.rs)
exercise full admission, expiration, cancellation racing with sealing,
repeat offsets, receiver loss, closure and error delivery. A separate
reopen check verifies that cancelled and expired writes are absent and
an expired sync adds no barrier. A group of
four, a sync singleton and a trailing write cover **278 interruptions**.
At each write and flush inject I/O errors and power cuts on both edges.
Exercise six torn prefixes per write and three persistence masks per flush.
Check both completion channels once for every request, check the restart
view offline and reopen durable bytes twice. The second open must issue
no writes or flushes. [PERF2](perf2.md#verification-and-reproduction)
separately checks every publisher and replay write prefix.

These tests cannot prove scheduler fairness, hardware persistence or
correct handling of real late device errors. They do not admit namespace
operations, mixed handles, allocation or mount traffic to the queue.

## Reproduction

Use a disposable Linux directory on a filesystem supporting per-file
cache eviction, with FUSE 3, access to `/dev/fuse` and util-linux
`fincore`. No block device is opened. The [Linux workflow](../.github/workflows/linux.yml)
logs trial rows with prefixes and checks invariants without speed thresholds.

```sh
cargo test --locked --release -p astrafs-linux --features commit-experiments --example perf
cargo build --locked --release -p astrafs-linux --features commit-experiments --example perf
for trial in $(seq 1 12)
do
  target/release/examples/perf reads3 "$DIR" "$trial"
  target/release/examples/perf queue3 "$DIR" "$trial"
done
```

The read command also builds with only `perf-counters`. Queue code
requires `commit-experiments`. Select `queue3` for this original
comparison or [`queue4`](perf4.md) for the separate three-policy trials.
