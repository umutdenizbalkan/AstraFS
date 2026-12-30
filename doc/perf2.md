# AFS-PERF2 · Journal barriers and first reads

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

**Keep the existing mounted protocol.** Each of its four journal barriers
prevents a specific failure in the current single-slot design. The caller's
fifth flush used 3.1% of mounted 4 KiB overwrite time and 2.4% of rename time.
It can surface a delayed backing error even after a clean checkpoint.

**Test grouping next.** Four ready 4 KiB requests in one transaction reached
719.6 logical writes/s compared with 173.6 for the same experimental path
taking one at a time. Both rates include the complete checkpoint drain.
They exclude queue formation and waiting for peers. The comparison covers
the core API on a regular image in an emulated guest. No mounted optimization
or change to disk format ships here.

## Five barriers

The [journal](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs) labels each barrier at its call site.
The [device contract](../core/src/device.rs) still requires a real flush.
[Linux](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/perf.rs) times from immediately before the
backing flush through return, including lock acquisition, state checks and
sync retries. Counts refer to barrier calls. Each measured control operation
had four ordered journal barriers and one explicit caller barrier. A separate
reopen fence occurs during setup and is excluded. There is no separate
catalog-only flush. A v3 pure overwrite has no catalog updates. Rename
includes the changed catalog page and root in both the log and home phases.

Each value below is the median of six per-trial statistics. Mean µs is the
per-trial sum divided by the number of samples. Wall share divides the sum
by the elapsed workload time. The 99.9th percentile is the sample maximum
in these short trials. Rounding and independent medians prevent exact addition.

| Operation | Phase | n/trial | Mean µs | p50 µs | p99 µs | p99.9 µs | Wall share |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 KiB FUSE | log | 128 | 1,683.2 | 1,724.3 | 4,197.7 | 5,337.2 | 24.5% |
| 4 KiB FUSE | publish | 128 | 1,290.8 | 940.5 | 3,146.6 | 5,727.0 | 18.7% |
| 4 KiB FUSE | install | 128 | 1,249.7 | 909.8 | 4,359.2 | 5,813.5 | 18.2% |
| 4 KiB FUSE | checkpoint | 128 | 1,262.2 | 937.6 | 3,842.4 | 4,223.9 | 18.3% |
| 4 KiB FUSE | caller | 128 | 209.8 | 182.7 | 554.9 | 609.9 | 3.1% |
| 4 KiB API | log | 128 | 1,667.5 | 1,465.8 | 5,056.1 | 7,411.4 | 24.3% |
| 4 KiB API | publish | 128 | 1,538.7 | 1,155.1 | 6,412.9 | 7,098.1 | 21.8% |
| 4 KiB API | install | 128 | 1,559.7 | 1,103.0 | 5,372.4 | 9,012.0 | 22.5% |
| 4 KiB API | checkpoint | 128 | 1,436.5 | 1,070.5 | 4,014.8 | 6,764.1 | 21.6% |
| 4 KiB API | caller | 128 | 217.1 | 182.1 | 704.9 | 833.0 | 3.0% |
| Rename FUSE | log | 64 | 2,274.2 | 2,052.6 | 5,978.5 | 5,978.5 | 23.2% |
| Rename FUSE | publish | 64 | 1,547.6 | 1,636.6 | 5,002.0 | 5,002.0 | 15.5% |
| Rename FUSE | install | 64 | 1,361.7 | 994.3 | 4,913.7 | 4,913.7 | 14.2% |
| Rename FUSE | checkpoint | 64 | 1,328.8 | 913.5 | 4,194.7 | 4,194.7 | 12.9% |
| Rename FUSE | caller | 64 | 220.1 | 184.1 | 555.5 | 555.5 | 2.4% |
| Rename API | log | 64 | 1,842.5 | 1,821.9 | 5,836.2 | 5,836.2 | 24.5% |
| Rename API | publish | 64 | 1,554.5 | 993.5 | 8,187.3 | 8,187.3 | 21.2% |
| Rename API | install | 64 | 1,596.2 | 1,096.6 | 5,870.8 | 5,870.8 | 21.3% |
| Rename API | checkpoint | 64 | 1,605.6 | 1,136.5 | 8,156.7 | 8,156.7 | 20.6% |
| Rename API | caller | 64 | 220.4 | 178.0 | 786.4 | 786.4 | 2.7% |

Together, flushes took 82.9% of the mounted overwrite time and 69.2% of
rename time. The payload barrier was the most expensive on average in both.
The entire mounted caller sync, including transport, had p50 of 507 µs for
the file and 520 µs for the parent directory. The device barrier is only part
of each call. Compare `sync_p50_ns` with `caller_p50_ns` in the [CSV](perf2.csv).

### Which barriers can move?

The [negative controls](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/perf2.rs)
deliberately break one barrier at a time in a private test device and let
the next write reach stable storage first. The ordinary simulator and Linux
device always honor successful flushes.

| Barrier | Dependency | Observed counterexample when omitted |
| --- | --- | --- |
| Log | Persist all after-images before publishing their descriptor | A complete descriptor pointed to stale payload. Recovery rejected the checksum. |
| Publish | Persist the commit before changing any home | With the old descriptor still selected, one byte of the new home survived. The clean old sequence exposed mixed data. |
| Install | Persist all homes before declaring them clean | The new checkpoint selected the old file bytes. |
| Checkpoint | Stabilize the checkpoint before recycling the only redo area | The next payload destroyed the previous transaction's required redo. Recovery refused it. |
| Caller sync | A fresh barrier reports device errors through the caller's requested boundary | With no intervening writes the checkpoint already covers those bytes. Faults before and after caller sync still returned a sync error. Recovery retained the mutation. |

The first four barriers can cover multiple requests included in the same
descriptor. Installation and checkpoint may follow **early acknowledgement**
once Publish has succeeded, provided redo remains intact and the session
cannot serve stale homes. The experiment preserves both later barriers.
Ordinary `fsync`, directory sync, live reopen fencing and all FUSE modes
retain their original behavior.

## Controlled experiments

| Mode | Contract |
| --- | --- |
| `api`, `fuse` | Existing v3 operation, then explicit file or directory sync. |
| `checkpoint` | The benchmark asks only for the ordinary API mutation, which includes checkpointing. No caller sync is requested. This omits a separate error-reporting opportunity. |
| `defer` | Submit one prevalidated overwrite. Return a pending checkpoint after Publish. Measure that acknowledgement and immediately drain it before the next submission. |
| `group4` | Submit four ready, distinct overwrites. Share the publication result and sequence. Drain the whole group before admitting more work. |

| Operation and path | Groups/trial | Flushes/trial | Requests/s | Min–max | Full p50 ms | Full p99 ms | Early p50 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 KiB fuse | 128 | 640 | 146.1 | 119.2–171.4 | 6.37 | 15.33 | — |
| 4 KiB api | 128 | 640 | 146.4 | 106.5–198.3 | 6.16 | 16.21 | — |
| 4 KiB checkpoint | 128 | 512 | 170.2 | 149.7–193.8 | 4.89 | 16.02 | — |
| 4 KiB defer | 128 | 512 | 173.6 | 118.1–241.1 | 5.21 | 14.14 | 2.92 |
| 4 KiB group4 | 32 | 128 | 719.6 | 533.6–868.9 | 5.23 | 9.67 | 2.95 |
| Rename fuse | 64 | 320 | 101.0 | 90.6–128.6 | 8.76 | 23.81 | — |
| Rename api | 64 | 320 | 132.2 | 100.2–170.7 | 6.54 | 21.16 | — |
| Rename checkpoint | 64 | 256 | 171.9 | 141.9–230.6 | 5.13 | 12.81 | — |

For `group4`, CSV `n` counts 32 transactions with 16 KiB of logical data each.
The table multiplies the transaction rate by four. One transaction latency
applies to all four ready requests. Early p50 measures time through the return
of the pending checkpoint. Full p50 and p99 include home installation and
checkpointing. Data preparation and validation of the resulting file occur
outside timing. Admission checks and mapping each submitted request occur
inside timing. No queueing delay or overlapping background work was modeled.

Grouping reduced 128 overwrites from 512 to 128 barriers relative to
`defer`. Total submitted image writes fell from 512 to 320 blocks because
each group shared a descriptor and checkpoint. The single-request controls
overlap in throughput. The run-to-run variation is larger than the measured
cost of the fifth barrier. Do not attribute the entire difference between
`api` and `checkpoint` to omitting the call.

### Safety boundary

The [experimental API](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs/group_commit.rs) requires the
`experimental-commit` core feature. The example additionally requires an
explicit experiment mode. There is no mount flag. The ordinary path still
calls the [same publisher and installer](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal/transaction.rs)
in one operation. The new entry point accepts one to four independent,
aligned, fully mapped block overwrites in one unpartitioned v3 volume.
It checks handle identity, write permission, live links, visible lengths,
capacity and physical aliases before the first write. No growth, hole
filling, metadata changes or cross-group work is supported.

The token borrows the journal, scratch and immutable input. One durable
sequence covers the entire batch. A failed publication is ambiguous and
must never trigger blind resubmission. A drain failure follows a durable
commit. Dropping a token performs no I/O. The committed state blocks reads,
sync and reuse until recovery. A successful finish makes the session clean.
There is no new background worker, unsafe code or heap allocation in the core.

## First 4 KiB random reads

The [PERF1](perf1.md) first-pass result was 1,396 IOPS. A fresh control
here reached 1,807 IOPS. Both used cache advice. Host cache state and
scheduling were uncontrolled, and the new probes have a cost. The difference
between runs is insufficient evidence of a speedup.

| Path | IOPS | Min–max | Wall µs | Dispatch µs | Worker handoff µs | Map µs | Group check µs | Backing checks + I/O µs | pread µs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| ext4 | 6,844.1 | 5,917.9–8,277.9 | 146.11 | — | — | — | — | — | — |
| api | 5,581.3 | 4,480.6–5,875.7 | 179.17 | — | — | 0.83 | 0.28 | 171.37 | 157.81 |
| fuse | 1,806.8 | 1,613.9–1,960.9 | 556.68 | 84.56 | 87.98 | 1.58 | 0.33 | 207.15 | 186.92 |

Times are accumulated µs per application read. In each trial, 1,024
application reads caused 1,024 mapping calls, 1,024 image reads and 1,024
backing positional read calls on each AstraFS path. FUSE delivered 827–883
read jobs. Request sizes seen by the daemon can differ from the application's.

- Dispatch covers command boxing, channel transfer and dispatcher pickup.
  Worker handoff covers read job submission through worker receipt.
  They cost roughly 85 and 88 µs per mounted application read.
- Mapping includes the [inode index](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata.rs) and
  [extent search](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/extent.rs). It consumed about 0.3%
  of mounted elapsed time. The group check tests the image's optional
  group range. This single-volume run has no group table search.
- Backing time includes positional reads and [image checks](../platform/linux/src/image.rs).
  The timed `FileExt::read_at` calls alone accounted for 34.8% of mounted
  elapsed time and 87.5% on the API path. These measurements include waiting
  in the guest kernel. They cannot isolate physical media latency.
- The complete shared core read took 216 µs per mounted application read,
  including mapping, image access and copying from scratch. These timers
  are nested and asynchronous FUSE work can overlap. Summing the columns
  or assigning all remaining time to FUSE would double-count work.
  The app loop, page cache, kernel transport, scheduling and reply path
  remain partly unmeasured.

**Next read experiment.** Measure the worker handoff and reply path under
controlled cache conditions on a native Linux host before changing the
tree layout. Preserve cancellation, single replies and writer ordering.

## Verification and reproduction

The [simulator suite](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/perf2.rs) exercises
eight traces. It covers single overwrites and renames with and without an
explicit sync, plus experimental groups of one through four requests.
Groups of three and four span two files. Each trace is also interrupted
during recovery of an already durable publication.

- 2,136 schedules exercised errors and power cuts before and after I/O,
  selected tears and interrupted flushes with empty, partial, alternating
  and complete persistence. A separate run tested all 4,097 byte prefixes
  at each of 72 commit and replay write positions, totaling 294,984 cases.
- Every scheduled failure was checked using durable bytes alone, offline
  diagnosis, whole-group byte and name checks, and two fresh opens. The
  second open had to issue zero writes and flushes. Pre-publication
  failures selected the old state unless a complete commit had persisted.
  All successfully acknowledged groups survived, including failed drains.
- Separate tests cover rejected batches before I/O, abandoned drains,
  four unsafe orderings and the original five-barrier sequence. The
  simulator samples sector masks. It cannot exhaust arbitrary media
  corruption, prove hardware flush behavior or establish queue fairness.

Use the source in the commit adding this report, based on
[PERF1](https://github.com/umutdenizbalkan/AstraFS/commit/e60a020d95770f4842b763b8bb9bcb7c69ff3c08).
The [benchmark](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/main.rs) used Rust 1.100.1
in release mode on the [PERF1 guest](perf1.md#guest-and-storage), reusing
its ext4 virtual disk across all trials. Linux 6.12.117, QEMU 10.0.13 TCG,
four emulated CPUs, 1 GiB RAM, buffered write-through FUSE, a 16 MiB
regular image and a dense 4 MiB file. No physical device or writeback test
was involved. The first pass follows `POSIX_FADV_DONTNEED`. One untimed
write and sync settle the reopen fence. Each client submits one synchronous
operation at a time. Use a private test directory on a disposable ext4 mount
and a user with access to FUSE 3.

```sh
set -eu
cargo test --locked --release -p astrafs-simulator --features commit-experiments \
  --test paged perf2 -- --include-ignored --nocapture
cargo test --locked --release -p astrafs-linux --features commit-experiments --example perf
cargo build --locked --release -p astrafs-linux --features commit-experiments --example perf
set -- api checkpoint group4 defer fuse native
for trial in 1 2 3 4 5 6
do
    for mode in "$@"
    do
        sync
        target/release/examples/perf "$mode" /ext4 "$trial"
        sync
    done
    first=$1
    shift
    set -- "$@" "$first"
done
```

The [180 rows](perf2.csv) cover 36 clean invocations and 22,656 timed
AstraFS barriers. Each mode occupied each position once. The four
read phases of `defer` and `group4` run for identical setup and are excluded
from their output. The other paths retain the seven PERF1 rows. Each run
checks bytes, final names and length. All 30 AstraFS images also passed
offline checking and fresh API readback.

Keep the first CSV header and all data rows. The native run on ext4 emits
`ext4` in the path column. For each path, workload and
client count, compute per-trial means from the phase nanoseconds divided by
phase count. Use nearest-rank percentiles within each trial, then take the
median of each statistic across the six trials. The CSV contains per-trial
aggregates. Missing probes are zero. The bounded sample buffer holds 1,024
events per phase of the workload, more than the maximum 640 in this trace.
Reporting rejects lost samples or unexpected barrier phases. CI asserts
counts and ordering without enforcing speed thresholds.
