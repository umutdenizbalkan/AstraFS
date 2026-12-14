# AFS-PERF3 · First reads and independently arriving writes

PERF3 keeps the tree, disk format, journal barriers and mounted write
protocol unchanged. Only the measurement example can create the queue.
Hosted Linux results are pending. See the [review sequence](roadmap.md).

## Read measurements

[reads3](../platform/linux/examples/perf/targets/read_profile.rs) creates a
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

[queue3](../platform/linux/examples/perf/targets/queue/bench.rs) compares
width one with width four on the same opt-in v3 publisher. Four producer
threads offer 128 distinct mapped 4 KiB overwrites to one file. They
follow staggered schedules without waiting for each completion. Aggregate
spacing is 1,200 µs for spaced traffic and 25 µs under pressure. Mixed
traffic uses 25 µs and requests sync on every eighth planned write.
Alternate width order, rotate workloads and reuse offsets across controls.

- The [queue](../platform/linux/examples/perf/targets/queue.rs) admits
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

[Queue tests](../platform/linux/examples/perf/targets/queue/tests.rs)
exercise full admission, expiration, cancellation racing with sealing,
repeat offsets, receiver loss, closure and error delivery. A group of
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
requires `commit-experiments` and the explicit `queue3` command.
