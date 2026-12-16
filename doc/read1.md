# AFS-READ1 · Linux FUSE read handoff

READ1 asks how much the mounted read handoff costs once instrumentation,
backing residency, layout, contention and storage groups are separated.
It adds a [measurement example](../platform/linux/examples/read1/main.rs)
and leaves the library, mounted defaults, worker count, write protocol,
disk format, recovery, trees and allocation unchanged.
See the [review sequence](roadmap.md).

## Decision

**Retain the dispatcher.** This PR delivers the harness and hosted VM
evidence only. Dedicated hardware qualification remains open.

The hosted evidence does show a material and repeatable cost. One mount
admits first-pass reads at about 20,000 per second, whether four or eight
clients wait. Each admitted read then spends about 4 µs in the core with
resident backing. A second active root of the same image adds its own
event loop, dispatcher and workers. It raised paired throughput by
1.49–1.80× with resident backing. Counters moved the median FUSE p50
by about 2%.

The size of this cost follows the host's thread wakeup latency. Idle
wakeup on this KVM guest took 51 µs at the median. The two GitHub-hosted
runners that ran the READ1 job took 8 and 10 µs. A change judged on one
VM could be mostly a judgment about that hypervisor. The milestone asks
for controlled evidence before comparing a handoff change, and a hosted
VM is not dedicated hardware. Record the [candidate](#candidate-for-dedicated-hardware)
and its acceptance criteria now. Compare it only after the unchanged
path meets the entry conditions on dedicated Linux hardware.

## Findings on a hosted VM

[Source 0723d91](https://github.com/umutdenizbalkan/AstraFS/commit/0723d91158e4e53a700939253aa387cd6961886a)
ran in a Docker container on a KVM guest with four vCPUs (Intel Xeon
@ 2.10GHz, one thread per core, one NUMA node), 16 GiB memory and Linux
6.18.44. Images lived on ext4 on a virtio disk (`/dev/vda`, reported
rotational, mq-deadline). Tools were Rust 1.97.0 in release mode,
util-linux fincore 2.39.3 and fusermount3 3.14.0. The process ran as root.
**This is hosted VM evidence, not bare metal.** Device and hypervisor
caches were outside the experiment's control.

The two binaries reported these identities and digests.

| Variant | Identity | SHA-256 |
| --- | --- | --- |
| off | `variant=off perf_counters=false commit_experiments=false debug_assertions=false` | `7a7b2c881789b2e94d25b7923a85eb4fbbb6f27e2ad133a63309a1c29a175e38` |
| on | `variant=on perf_counters=true commit_experiments=false debug_assertions=false` | `2240ade89fc86c6d9221c8258ba6f63bcb012652514adb257363e27ef0b5d7a4` |

Twelve trials ran each binary once over the same 52 cases. Odd trials
ran off first and even trials on first. Each case ran two passes of 1,024
reads, giving 15,360 rows and 7,680 complete off/on pairs. `read1 check`
accepted every file. The [trial rows](read1.csv) keep every whole-case
row. The [paired summary](read1-pairs.csv) is the output of `read1 summary`.
[Calibration rows](read1-wake.csv) cover all twelve trials.

Unless stated otherwise, tables show medians across trials for the
counters-off build. Ratios are computed within each pair first, then
summarized as median (minimum–maximum). Stage times come from the
counters-on build of the same trial and case.

### PERF3 reproduction

Dense 4 MiB stream, 16 MiB v3 image, one client, 1,024 seeded reads per pass.

| Path | Backing | Pass | IOPS | MiB/s | Wall µs/read | p50 µs | p99 µs | p99.9 µs | CPU µs/read | Jobs | Kernel hits |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| API | Evicted | First | 28,284 | 110.5 | 35.36 | 39.71 | 171.01 | 430.41 | 14.07 | — | — |
| API | Evicted | Repeat | 383,857 | 1,499.4 | 2.61 | 1.81 | 7.02 | 41.97 | 2.45 | — | — |
| API | Resident | First | 448,018 | 1,750.1 | 2.23 | 1.70 | 4.13 | 41.83 | 2.15 | — | — |
| API | Resident | Repeat | 481,603 | 1,881.3 | 2.08 | 1.56 | 3.76 | 38.67 | 1.91 | — | — |
| FUSE | Evicted | First | 6,748 | 26.4 | 148.31 | 134.17 | 431.93 | 1,071.79 | 115.90 | 1,024 | 0 |
| FUSE | Evicted | Repeat | 605,832 | 2,366.5 | 1.65 | 1.20 | 4.71 | 24.69 | 1.57 | 0 | 1,024 |
| FUSE | Resident | First | 10,996 | 43.0 | 90.98 | 80.91 | 254.15 | 688.05 | 90.61 | 1,024 | 0 |
| FUSE | Resident | Repeat | 655,805 | 2,561.7 | 1.53 | 1.16 | 4.31 | 23.43 | 1.47 | 0 | 1,024 |

Jobs and kernel hits come from the counters-on build. Mounted repeat
passes again sent **zero** jobs to the daemon. Their rates describe the
kernel page cache. Every p99.9 here is the second-slowest of 1,024 reads,
so the rows flag it as thin. Paired per trial, FUSE added 88.5 µs
(75.4–110.0) of wall time per resident first read and 111.0 µs
(93.1–144.4) per evicted first read over the core API.

The [PERF3 runner](perf3.md#first-and-repeat-reads) measured 7.96 µs of
dispatch and 11.09 µs of worker handoff per resident first read. This
guest took about twice as long in both. Its evicted backing was faster.

### Where a first read waits

Counters-on means per application read. Dispatch, worker handoff, guard
wait, core and reply are consecutive, disjoint stages of one request.
Core contains mapping, group checks and the backing call. Backing
contains the positional read. Do not add nested columns.

| Layout | Path | Backing | Clients | Dispatch µs | Worker µs | Guard µs | Map µs | Group µs | Core µs | Backing µs | pread µs | Reply µs | Off wall µs/read |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| dense4m | API | Evicted | 1 | — | — | — | 0.071 | 0.043 | 32.41 | 31.79 | 30.97 | — | 35.36 |
| dense4m | API | Resident | 1 | — | — | — | 0.047 | 0.030 | 1.80 | 1.46 | 0.90 | — | 2.23 |
| dense4m | FUSE | Evicted | 1 | 16.10 | 26.99 | 0.17 | 0.202 | 0.064 | 54.69 | 53.54 | 51.31 | 13.42 | 148.31 |
| dense4m | FUSE | Resident | 1 | 15.76 | 24.94 | 0.18 | 0.155 | 0.056 | 3.74 | 3.00 | 1.60 | 12.35 | 90.98 |
| dense4m | FUSE | Evicted | 4 | 46.77 | 27.28 | 0.18 | 0.170 | 0.066 | 49.43 | 48.49 | 46.54 | 13.60 | 60.60 |
| dense4m | FUSE | Resident | 4 | 41.50 | 23.40 | 0.18 | 0.132 | 0.060 | 3.90 | 3.12 | 1.66 | 15.32 | 49.86 |
| dense4m | FUSE | Evicted | 8 | 49.41 | 29.19 | 0.18 | 0.166 | 0.075 | 57.67 | 56.61 | 54.44 | 14.89 | 56.01 |
| dense4m | FUSE | Resident | 8 | 38.24 | 22.31 | 0.15 | 0.129 | 0.054 | 4.07 | 3.26 | 1.72 | 14.63 | 49.71 |
| frag16m | FUSE | Resident | 1 | 14.89 | 24.42 | 0.17 | 0.321 | 0.059 | 4.31 | 3.31 | 1.86 | 13.10 | 94.49 |
| group2, one root | FUSE | Resident | 8 | 38.37 | 23.16 | 0.16 | 0.102 | 0.047 | 4.11 | 3.36 | 1.90 | 15.01 | 49.74 |
| group2, two roots | FUSE | Resident | 8 | 40.80 | 22.90 | 0.12 | 0.102 | 0.047 | 6.15 | 5.41 | 2.58 | 16.90 | 28.85 |

- With one client and resident backing, dispatch and worker handoff took
  40.4 µs of each read. Core work took 3.7 µs. Reply took 12.4 µs. The
  visible stages total 57.3 µs against 95.0 µs of counters-on wall time.
  The remainder includes kernel request delivery, decoding before ticket
  registration and client wakeup. It is not measured kernel time.
- Guard wait stayed below 0.2 µs. No writer competed with these reads.
- Wall µs/read for several clients is elapsed time divided by all reads.
  Per-request stage means overlap across clients and can exceed it.

### Probe overhead

Paired counters-on/off ratios for first passes, summarized over the 13
conditions of each path and residency.

| Path | Backing | Median p50 ratio | Condition range | Median IOPS ratio | Median CPU ratio | Median p50 delta µs |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| API | Evicted | 1.014 | 0.91–1.08 | 0.990 | 1.057 | 1.38 |
| API | Resident | 1.312 | 1.12–1.44 | 0.797 | 1.216 | 0.86 |
| FUSE | Evicted | 1.021 | 0.98–1.07 | 0.965 | 1.028 | 3.67 |
| FUSE | Resident | 1.016 | 0.97–1.03 | 0.989 | 1.027 | 1.72 |

For the single-client FUSE resident control, the p50 ratio was 1.01
(0.82–1.19) and the on build was slower in only 6 of 12 pairs. Probes cost
about 0.9 µs per resident API read, which is visible against a 1.7 µs read.
For mounted reads the median ratios stayed within 2.1% of parity, and no
condition's median exceeded 1.07. That is well inside pair-to-pair
variation. Use the counters-off build for API latency claims.

### Clients and saturation

Dense 4 MiB stream, first pass. Client finish is the slowest client's
elapsed time over the fastest client's, per trial.

| Path | Backing | Clients | IOPS | p50 µs | p99 µs | CPU µs/read | Client finish max/min | Dispatch µs (on) | Worker µs (on) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| API | Evicted | 1 | 28,284 | 39.7 | 171.0 | 14.1 | 1.00 | — | — |
| API | Evicted | 4 | 72,613 | 57.4 | 236.6 | 14.6 | 1.02 (1.01–1.04) | — | — |
| API | Evicted | 8 | 87,685 | 84.3 | 410.8 | 15.5 | 1.06 (1.02–1.18) | — | — |
| API | Resident | 1 | 448,018 | 1.7 | 4.1 | 2.2 | 1.00 | — | — |
| API | Resident | 4 | 780,547 | 2.8 | 14.0 | 3.6 | 1.26 (1.07–1.72) | — | — |
| API | Resident | 8 | 674,356 | 2.7 | 25.3 | 3.9 | 3.14 (1.43–4.29) | — | — |
| FUSE | Evicted | 1 | 6,748 | 134.2 | 431.9 | 115.9 | 1.00 | 16.1 | 27.0 |
| FUSE | Evicted | 4 | 16,506 | 216.8 | 498.2 | 100.7 | 1.01 (1.00–1.03) | 46.8 | 27.3 |
| FUSE | Evicted | 8 | 17,856 | 415.6 | 884.1 | 93.3 | 1.02 (1.01–1.05) | 49.4 | 29.2 |
| FUSE | Resident | 1 | 10,996 | 80.9 | 254.1 | 90.6 | 1.00 | 15.8 | 24.9 |
| FUSE | Resident | 4 | 20,055 | 187.3 | 431.8 | 80.2 | 1.01 (1.00–1.07) | 41.5 | 23.4 |
| FUSE | Resident | 8 | 20,118 | 369.3 | 1,064.5 | 78.9 | 1.02 (1.01–1.06) | 38.2 | 22.3 |

- One mount stopped scaling at four clients. Resident throughput moved
  from 20,055 to 20,118 IOPS at eight clients while p50 doubled. That is
  one admitted read per 50 µs.
- Dispatch is the wait from ticket registration until the dispatcher
  takes the command. It rose from 16 to about 40 µs per read with several
  clients. Worker handoff and core time stayed flat.
- The process, daemon included, used about 1.6 of four vCPUs at that
  point. The API path reached 780,547 resident IOPS with four clients.
  The limit lies in the mount's serialized admission, not in the CPU
  budget, the core or the backing file.
- FUSE clients finished within 7% of each other. The API's direct
  resident clients were less even: up to 4.3× apart with eight threads
  on four vCPUs.
- Per-client rows hold 128 or 256 reads. Their p99 and p99.9 are thin.

### Two active roots

The v4 image has two groups with distinct 4 MiB streams. Both roots are
mounted. With two active roots, even clients use root 1 and odd clients
root 2. With one, every client uses root 1 and root 2 stays idle. Each
client reads its own slice of the same seeded plan. Ratios are two
active roots over one, paired by trial.

| Path | Backing | Clients | One-root IOPS | Two-root IOPS | IOPS ratio | p50 ratio | p99 ratio | CPU ratio | Root finish max/min |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| API | Evicted | 4 | 70,555 | 56,592 | 0.74 (0.37–1.14) | 1.07 (0.90–1.15) | 1.04 (0.38–5.59) | 1.22 (0.98–1.85) | 1.02 (1.00–1.15) |
| API | Evicted | 8 | 85,766 | 61,609 | 0.71 (0.51–0.96) | 1.08 (0.96–1.83) | 0.84 (0.59–6.05) | 1.33 (0.97–1.76) | 1.03 (1.00–1.15) |
| API | Resident | 4 | 705,469 | 667,782 | 0.91 (0.72–1.58) | 0.96 (0.84–1.13) | 1.33 (0.51–5.73) | 0.98 (0.81–1.19) | 1.53 (1.02–2.02) |
| API | Resident | 8 | 637,031 | 632,031 | 1.02 (0.73–1.53) | 0.97 (0.88–1.20) | 1.18 (0.24–4.82) | 1.00 (0.82–1.10) | 1.16 (1.04–2.15) |
| FUSE | Evicted | 4 | 16,936 | 20,288 | 1.21 (0.98–1.32) | 0.81 (0.69–0.96) | 0.77 (0.35–1.10) | 1.03 (0.88–1.26) | 1.04 (1.00–1.09) |
| FUSE | Evicted | 8 | 17,015 | 26,315 | 1.59 (1.22–1.83) | 0.56 (0.48–0.78) | 0.82 (0.39–1.88) | 0.92 (0.82–1.31) | 1.12 (1.02–1.29) |
| FUSE | Resident | 4 | 21,169 | 30,830 | 1.49 (1.23–1.96) | 0.59 (0.45–0.72) | 0.80 (0.17–1.11) | 1.02 (0.73–1.16) | 1.05 (1.02–1.23) |
| FUSE | Resident | 8 | 20,104 | 34,878 | 1.80 (1.09–2.14) | 0.48 (0.36–0.75) | 0.76 (0.46–1.53) | 0.82 (0.67–1.31) | 1.18 (1.05–1.46) |

- The second mount did not make storage faster. Without FUSE, two roots
  were no faster with resident backing and 26–29% slower after eviction.
  One root reads its whole 4 MiB stream, while two roots read half of each
  stream from two image regions. Core time per evicted FUSE read with
  eight clients rose from 53 to 100 µs.
- FUSE gained anyway. Each root brings its own event loop, dispatcher and
  four workers. With resident backing, two roots reached 34,878 IOPS on
  eight clients, every pair above 1. CPU per read did not rise.
- Counters were sampled once for the whole process, across both roots.

### Layouts and lookup

| Layout | Image | Stream | Extents | Physical runs | Catalog bytes | Inodes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| dense4m | 16 MiB v3 | 4 MiB | 1 | 1 | 241 | 3 |
| dense16m | 64 MiB v3 | 16 MiB | 1 | 1 | 241 | 3 |
| frag16m | 64 MiB v3 | 16 MiB | 256 | 256 | 10,441 | 3 |
| group2 | 32 MiB v4, two groups | 4 MiB per group | 1 per group | 1 per group | 241 per group | 3 per group |

The fragmented stream is written as 256 runs of 64 KiB in the order
`(k × 97) mod 256`. First fit gives consecutive writes consecutive
physical space, but they are 97 runs apart in the file. No two logical
neighbors are physically adjacent, so no extents merge. Offline diagnosis after
reopen counted 256 mappings, and a raw scan of the data area found
256 separate physical runs in every trial. Its catalog records take
10,441 of the 16,112 bytes that four catalog pages hold. The 256
mappings stay under the 402-mapping recovery limit and the 512-run
workspace.

`map_offset` first resolves the inode through the in-memory B+ tree
index. With three inodes and a fanout of 254, that is one leaf. It then
binary-searches the flat mapping table sorted by file and visible end.
Fragmentation deepens only that search. No extent tree is traversed.

| Path | Backing | Clients | Dense 16 MiB p50 µs | Fragmented p50 µs | Paired ratio | Map ns/read dense | Map ns/read fragmented |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| API | Evicted | 1 | 42.9 | 38.9 | 0.92 (0.68–1.17) | 81 | 194 |
| API | Resident | 1 | 1.9 | 2.1 | 1.08 (0.83–1.49) | 54 | 122 |
| FUSE | Evicted | 1 | 146.7 | 144.0 | 1.00 (0.51–1.23) | 237 | 377 |
| FUSE | Resident | 1 | 85.7 | 82.0 | 1.00 (0.83–1.13) | 159 | 321 |
| FUSE | Resident | 8 | 389.5 | 372.8 | 0.96 (0.84–1.28) | 125 | 264 |

Mapping time roughly doubled but stayed under 0.4 µs. No application
latency difference rose above pair-to-pair variation. Mapping took longer
in a worker than in the API thread. The worker had just been woken, so
its caches were likely colder.

### Handoff calibration

`read1 wake` times the dispatcher's primitive alone. A parked thread
takes a job through a zero-capacity channel and acknowledges it on a
fresh channel. No filesystem is involved. It runs 2,000 samples with a
200 µs gap, letting the receiver park, then 2,000 back to back.

| Host | Samples | Idle wake p50 µs | Idle admission p50 µs | Back-to-back wake p50 µs | Back-to-back admission p50 µs |
| --- | ---: | ---: | ---: | ---: | ---: |
| This KVM guest, 12 trials | 2,000 each | 50.8 (42.9–61.4) | 82.7 (73.0–92.9) | 12.3 (11.4–13.2) | 25.1 (23.3–26.8) |
| GitHub runner, AMD EPYC 9V74 | 2,000 | 7.6 | 15.6 | 6.7 | 13.6 |
| GitHub runner, Intel Xeon Platinum 8370C | 2,000 | 9.6 | 19.5 | 15.0 | 28.3 |

The mount's admission cycle includes such a hop into the dispatcher, a
hop into a worker and an acknowledgement back. At saturation one mount
admitted a read every 50 µs on this guest, close to two back-to-back
admissions. The calibration explains the order of magnitude, not the
exact stage times.

### Hosted CI cross-check

The [READ1 job for 0723d91](https://github.com/umutdenizbalkan/AstraFS/actions/runs/49863414862/job/153654034401)
ran two smoke pairs of 256 reads per pass on an Intel Xeon Platinum 8370C
runner with Linux 7.0.0-1020-azure and Rust 1.100.1. These directional
numbers are not part of the paired evidence.

- A resident first FUSE read had a p50 of 59.7 µs, with 10.4 µs dispatch,
  13.4 µs worker handoff and 6.2 µs reply.
- One mount reached 32,310 resident IOPS with four clients and 33,976
  with eight. The grouped image reached 37,435 IOPS on one root and 59,451
  on two with eight clients.

The same plateau and the same second-root gain appeared on a host with
about one fifth of this guest's idle wake latency.

### Residency and accounting

- Every evicted image held zero resident bytes after conditioning.
  Opening the stream brought in 69,632 bytes for dense images, 65,536
  for the fragmented one and 110,592 for both groups. Each evicted first
  read then added a median 4.2–4.5 KiB of residency. Every resident image
  stayed fully resident through both passes.
- Across 319,488 counters-on FUSE first-pass reads there were exactly
  319,488 commands, jobs, reply attempts, blocks and backing calls.
  Repeat passes had 319,488 kernel hits and no jobs. The 638,976 API reads
  produced the same number of blocks and positional reads.
- No counters-on row recorded a write, flush or copied byte.
- After every case the harness unmounted, checked all roots offline,
  compared the image digest and reread every stream through a fresh
  session. Mounting and reading never changed an image.

## Candidate for dedicated hardware

Compare only this change, and only after the unchanged path meets the
entry conditions on dedicated Linux hardware.

**Change.** Defer each read's admission acknowledgement. The dispatcher
still hands a read to an idle worker through the zero-capacity channel.
It keeps that job's acknowledgement receiver and goes back for the next
command. It collects every outstanding acknowledgement before admitting
a writer, before draining for final sync or image release and before
shutdown. At most four can be outstanding per mount. Add it behind an
opt-in flag. The default stays the current path.

**Hypothesis.** At saturation, the acknowledgement wait sits on each
mount's serialized admission cycle. Deferring it lets the dispatcher
accept the next read while the previous worker takes its guard. Expect
higher single-mount throughput and less dispatch wait with four or more
clients. Expect no change with one client, where the dispatcher already
waits for the next request.

**Preserved invariants.** A later writer still waits for every earlier
read to hold its shared guard. Later reads still cannot pass a waiting
dispatcher writer, because the dispatcher takes no command while it waits.
Nothing waits for admission under a session guard. Backpressure stays
bounded by the zero-capacity channel and four workers. The six-ticket
bound, single reply ownership, ID reuse, sticky errors and draining stay
unchanged. A refused admission must keep its current reply path.

**Entry conditions.** In twelve balanced pairs of the unchanged path with
the counters-off build:

1. FUSE resident first-pass IOPS at eight clients is within 10% of four
   clients for dense4m.
2. Two active roots exceed one by a median paired ratio of at least 1.2,
   with 10 or more of 12 pairs above 1, for FUSE resident with eight clients.
3. Counters-on dispatch per read with four clients is at least twice the
   single-client value.

**Acceptance.** Twelve balanced counters-off pairs of the candidate against
the unchanged path on the same host and build settings:

1. FUSE resident first passes with four and eight clients on dense4m and
   on the one-root group case improve median paired IOPS by at least
   1.10, with at least 9 of 12 pairs improved.
2. In every other condition of the matrix the median paired p50, p99 and
   CPU per read ratios stay at or below 1.05 and IOPS stays at or above
   0.95. Single-client FUSE p50 stays at or below 1.03.
3. Counters-on accounting is unchanged: one command, job, reply attempt
   and backing call per first-pass read, no jobs on repeat passes, no
   writes, flushes or copies.
4. Both mounted suites, the READ1 tests and new deterministic tests pass
   with the flag on and off. The new tests cover a write behind unreleased
   acknowledgements, interruption and receiver loss while one is pending,
   refused admission, group isolation and teardown with pending ones.

Reject the candidate if any criterion fails. No speedup is promised.

## Harness

`read1` is one example built twice: without features and with only
`perf-counters`. Measurement modes refuse `commit-experiments`. The
counters are compiled into the Linux library, so the off build contains
no probe code at all. Both builds run the same workload, validation,
timing and release profile. Unavailable counters are written as `NA`.

The example reuses the original 4 KiB seeded shuffle and data pattern from
the [PERF workload](../platform/linux/examples/perf/plan.rs). A test pins
the original plans and contents. Cache conditioning is
[shared](../platform/linux/examples/perf/cache.rs) with `reads3`.

### Matrix

Each trial runs 52 cases in an order rotated by five per trial.

| Layouts | Active roots | Clients | Paths | Backing |
| --- | --- | --- | --- | --- |
| dense4m, dense16m, frag16m | 1 | 1, 4, 8 | API, FUSE | Evicted, resident |
| group2 | 1 or 2 | 4, 8 | API, FUSE | Evicted, resident |

Eight clients exceed the four workers per mount. Every case reads 1,024
blocks per pass, the first 1,024 positions of the trial's shuffle over the
stream. Clients take equal contiguous slices of that plan. With two
active roots, alternate clients read distinct data in the other group.
Excluded: other worker counts, writeback mounts,
concurrent writers, more than two groups and files larger than 16 MiB.

### Conditioning and validation

- Each case uses a fresh private regular image in a new temporary
  directory. Setup formats, fills, syncs and checks the layout offline.
  No raw device is opened and no global cache is dropped.
- The backing file is synced, then evicted with per-file advice or read
  whole. `fincore` must report zero or full residency, after up to five
  attempts. `prepared_bytes` is recorded before the session opens and
  `opened_bytes` after open, immediately before timing.
- Direct cases open one shared session per root. FUSE cases mount every
  root write-through and open one descriptor per client with random
  access advice. The repeat pass reuses those descriptors.
- Clients wait on a barrier with private 4 KiB buffers. After the pass,
  every returned length and every byte is compared with the oracle.
- FUSE cases keep recursive cleanup disabled while a mount may be live.
  Every path, including failed work, requests unmount and joins the daemon.
- Afterwards each root is checked offline, the digest compared, and every
  stream reread through a fresh session. Setup and verification are
  outside timing. Any mismatch, short read or bad row fails the run.

### Rows, timers and denominators

Each case writes one `all` row per pass, a row per root when two roots
are active and a row per client. Counter columns appear only on `all`
rows of the on build. Groups share one process-wide sample.

- **Elapsed** runs from just before the start barrier opens until every
  client has been joined. IOPS and MiB/s divide reads and bytes by it.
  Client rows use each client's own span and root rows the longest
  span among their clients.
- **Latency** is each client's wall time around one positional read.
  Percentiles are nearest rank. `thin` names any of p99 and p99.9 backed by
  fewer than ten slower observations.
- **CPU** is process CPU time over the pass divided by reads. The daemon,
  its workers and the clients share the process, so this includes them.
- **Counters** are reset after all clients are ready and sampled after
  `await_replies`, when no request is outstanding. They are never reset
  per group. `perf::configure` keeps its legacy-layout checks.
- **Dispatch** runs from just after ticket registration to dispatcher
  pickup. **Worker** runs from job creation to worker receipt. **Guard**
  is the wait for the shared session guard. **Reply** times the winning
  reply call. **Core** surrounds the shared read, including **map**
  (offset translation), **group** (image range checks) and **backing**
  (stamp checks around the positional read, **pread**).
- Stage columns divide accumulated nanoseconds by application reads.
  They are means, not percentiles. Kernel FUSE work before the callback,
  client wakeup and scheduling are not timed.
- **Kernel hits** are application reads minus daemon jobs.

`read1 check` rejects duplicate or missing keys, a missing variant, bad
sample counts, unsorted or unflagged percentiles, residency outside the
condition, extent and run disagreement, counters outside counters-on
`all` rows, and accounting that does not reconcile. The summary
computes every ratio within a pair before taking medians.

## Verification

- `cargo test --locked --release -p astrafs-linux --example read1 -- --include-ignored`
  passes ten tests in each build, including two mounted ones. They cover
  matrix balance, direct cases with full accounting, every layout against
  its catalog and raw bytes after reopen, the fragmented write order, the
  original plan pins, accounting and row rejection, nearest-rank tails and
  a mounted run of three saturated and grouped cases. A failing workload
  and a refused mount still unmount and join, leaving the image unchanged.
- [Linux CI](../.github/workflows/linux.yml) builds both variants, checks
  both identities and that only the on binary contains counter code. It
  runs the tests, the mounted suite with only `perf-counters`, two
  balanced smoke pairs, `read1 check` and an independent row check.
  CI has no performance thresholds.
- The read path is unchanged, so no new interrupt, truncate, writer or
  teardown test was needed. The existing mounted suites cover them.

## Limitations

- All paired evidence comes from one hosted KVM guest. Its virtual disk
  reports as rotational. Host caches and neighbors were uncontrolled.
- Per-client and per-root rows hold 128 to 512 reads, so their tails are
  thin. Whole-case p99.9 is the second-slowest read of 1,024.
- Larger inode trees, files above 16 MiB, writeback mounts and readers
  racing writers were not measured.
- Two-root API results mix group placement with backing locality.
- Counters show where daemon time goes, not kernel time. The remainder
  between stages and wall time is unattributed.

## Reproduction

Use a disposable Linux directory on a filesystem with per-file cache
eviction, FUSE 3 with access to `/dev/fuse`, `fusermount3` and util-linux
`fincore`. Run on an otherwise idle host. Record CPU, kernel, storage,
backing filesystem and Rust version. Keep both binaries.

```sh
for features in "" "--features perf-counters"
do
  cargo test --locked --release -p astrafs-linux $features --example read1 -- --include-ignored
done
cargo build --locked --release -p astrafs-linux --example read1
cp target/release/examples/read1 "$OUT/read1-off"
cargo build --locked --release -p astrafs-linux --features perf-counters --example read1
cp target/release/examples/read1 "$OUT/read1-on"
"$OUT/read1-off" identity
"$OUT/read1-on" identity
for trial in $(seq 1 12)
do
  order="off on"
  if [ $((trial % 2)) = 0 ]; then order="on off"; fi
  for variant in $order
  do
    "$OUT/read1-$variant" full "$DIR" "$trial" > "$OUT/$variant-$trial.csv"
  done
  "$OUT/read1-off" wake "$trial" > "$OUT/wake-$trial.csv"
done
"$OUT/read1-on" check "$OUT"/off-*.csv "$OUT"/on-*.csv
"$OUT/read1-on" summary "$OUT"/off-*.csv "$OUT"/on-*.csv > "$OUT/pairs.csv"
```

The hosted run took about eight minutes. `smoke` runs the same matrix with
256 reads per pass. To rebuild the committed rows, keep the header and the
`all` rows of each file. `read1 check` needs the complete per-trial files.
