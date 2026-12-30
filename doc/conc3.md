# AFS-CONC3 · Fair writer admission and burst grouping

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

This is an isolated Linux image experiment. The mounted path, portable
core, disk format, barriers, acknowledgement timing and recovery rules
are unchanged. See the [PERF4 baseline](perf4.md) and the
[restart contract](crash-contract.md).

## Hosted Linux results

**Use FIFO for the next queue experiment.** Under pressure CONC3
eliminated overtakes and cut p99 acknowledgement time, with a higher
median and more CPU per request. Keep it out of mounts.

[Source 7bd1024](https://github.com/umutdenizbalkan/AstraFS/commit/7bd102494160dcc5284599630b842b2862c0d268)
matched the test tree in [Linux CI](https://github.com/umutdenizbalkan/AstraFS/actions/runs/49519432116/job/152454686192).
The runner exposed four CPUs on an Intel Xeon 6975P-C in an x86-64
KVM guest with Linux 7.0.0-1018-aws, ext4 and Rust 1.100.1. The
[180 summaries](conc3.csv) and [576 producer rows](conc3-producers.csv)
cover 184,320 writes and 4,608 explicit syncs. All runs passed offline
diagnosis and byte comparison.

Each cell is the median of 12 per-run values. Writes/s includes drain.
CPU is process time per write. Times are in µs. Fractional counts average
the two middle trials. The comparisons below take ratios or differences
within each matched trial first, then report the median of those 12 values.

| Load | Policy | Writes/s | CPU | Commits | Flushes | Full groups | Ack p50 | Ack p99 | Drain p99 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| idle | single | 2,260 | 117 | 1,024 | 4,096 | 0 | 231.2 | 345.3 | 641.5 |
| idle | perf4 | 2,285.2 | 110.3 | 1,024 | 4,096 | 0 | 229.4 | 298.1 | 645 |
| idle | conc3 | 2,253.4 | 116.4 | 1,024 | 4,096 | 0 | 228 | 375.3 | 758.1 |
| spaced | single | 833.8 | 108.4 | 1,024 | 4,096 | 0 | 232.3 | 490 | 801.6 |
| spaced | perf4 | 833.7 | 108.2 | 1,024 | 4,096 | 0 | 233.5 | 404.2 | 668.8 |
| spaced | conc3 | 833.8 | 110.9 | 1,024 | 4,096 | 0 | 234.3 | 500.8 | 794.4 |
| burst | single | 835.4 | 103 | 1,024 | 4,096 | 0 | 927.5 | 2,145.6 | 2,359.6 |
| burst | perf4 | 835.8 | 66.7 | 385.5 | 1,542 | 126.5 | 314.8 | 1,572.3 | 1,803.3 |
| burst | conc3 | 835.8 | 62.7 | 275.5 | 1,102 | 236.5 | 330.8 | 1,366 | 1,676.8 |
| pressure | single | 2,348.6 | 115.5 | 1,024 | 4,096 | 0 | 4,156.4 | 26,225.8 | 26,430.7 |
| pressure | perf4 | 8,346.6 | 42.8 | 257 | 1,028 | 255 | 1,237.9 | 7,546.4 | 7,751.4 |
| pressure | conc3 | 8,184.6 | 52.4 | 257 | 1,028 | 255 | 1,707.9 | 1,851.9 | 2,090.9 |
| mixed | single | 2,345.9 | 115.1 | 1,024 | 4,224 | 0 | 4,189 | 20,819 | 21,011.5 |
| mixed | perf4 | 5,579.6 | 57 | 392 | 1,696 | 154.5 | 1,765.5 | 10,323.1 | 10,585 |
| mixed | conc3 | 5,760.5 | 61.9 | 396 | 1,712 | 192.5 | 2,168.8 | 3,482.6 | 3,693.4 |

- **Idle and spaced.** Relative to Single, idle p50 changed by −4.65 µs
  (−46.09 to +41.80 µs) and spaced p50 by +1.36 µs. Idle p50 rose in
  five pairs. The timer rule is deterministic, but elapsed time varies.
  The [earlier 402 µs](perf4.md#findings-on-hosted-linux) came from a
  different host. Use the Single control on this runner.
- **Burst.** Flushes fell in every pair against PERF4, by 27.49%
  (21.95–32.92%). Full groups rose from 1,554 to 2,841 across the
  twelve runs. Acknowledgement p50 rose 14.12 µs and p99 fell 204.84 µs.
  The offered rate limits throughput here and in the spaced workload.
- **Pressure and mixed sync.** Throughput relative to Single reached
  3.50× (3.22–3.95×) and 2.46× (2.14–2.71×) respectively. Relative to
  PERF4 it reached 1.00× and 1.04×. Every mixed run kept 128 caller
  syncs. Under both loads p99 acknowledgement latency improved against
  PERF4 in every trial while p50 increased in every trial. The paired
  median p50 costs were 463 µs and 444 µs.

### Who waited for capacity

Every producer completed 256 requests in each four-producer run.
The two admission counts and the longest wait are maxima across all
trials. Other columns are medians of trial statistics in µs. Spread
is the difference between the largest and smallest producer admission
p99 in the same trial. Slip measures scheduled arrival to actual offer.

| Load | Policy | Other admissions | Overtakes | Admission p50 | Admission p99 | Longest wait | Spread | Slip p50 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| pressure | single | 421 | 420 | 434.8 | 22,401.3 | 195,524.7 | 30,747 | 197,795.2 |
| pressure | perf4 | 326 | 323 | 0.1 | 6,425.8 | 40,655.9 | 5,978.6 | 49,011.8 |
| pressure | conc3 | 3 | 0 | 485.8 | 567.1 | 2,749.3 | 11.2 | 47,999.6 |
| mixed | single | 415 | 412 | 435.5 | 17,139.8 | 166,264.5 | 20,858 | 195,456.6 |
| mixed | perf4 | 272 | 269 | 0.1 | 8,397.4 | 48,889.1 | 8,477.5 | 75,715.7 |
| mixed | conc3 | 3 | 0 | 496.3 | 1,771.3 | 2,593.5 | 76.9 | 73,704.4 |

All **61,440 CONC3 requests** had zero overtakes. At most three older
registrations advanced during any wait. This also held for burst and
spaced traffic, where no producer blocked for capacity. The original
[355 admissions](perf4.md#fairness-before-admission) counted both
older and younger registrations, so compare that with the other
admissions column.

Under pressure CONC3 distributed the wait across producers. The median
number that blocked rose from 344 to 1,015 per 1,024 requests. The
p99 time from offer to drain was 2.09 ms, yet p99 from scheduled
arrival to drain reached 98.69 ms. A blocked producer cannot issue
its next request on time. FIFO alone cannot guarantee elapsed latency.
Measure unequal rates and repeated service stalls on dedicated hardware
before extending this experiment. These results only cover buffered
image overwrites. Mounted speed, NVMe performance and comparisons with
XFS remain open.

## Admission order

[Registration](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue/admission.rs)
assigns a monotonically increasing arrival number at the first acquisition
of the queue mutex. A later acquisition assigns the admission number for
a blocked producer. An uncontended submission receives both numbers
in one acquisition. Wall-clock offer times include scheduling before
registration and cannot establish mutex order.

- The queue holds up to eight admitted writes plus one sealed group of up
  to four. Each blocked producer retains its own block. The waiter FIFO
  holds one small registration per blocked producer. The experiment
  has four producers and each can block on at most one registration.
- CONC3 admits only the oldest live waiter. Even a new producer finding
  several free slots must join behind existing waiters. Removing the
  head wakes the next candidate. If there are k older waiters, at most
  k other admissions can precede this waiter after registration. No
  younger registration can pass it. With four producers, k is at most
  three. Elapsed time still depends on storage service and scheduling
  of eligible threads.
- A producer can withdraw before admission. Dropping a blocked
  registration relinquishes its place. A waiter can retire an expired
  predecessor without waiting for that thread to run. Cancellation
  after admission and before sealing rejects both replies. Dropping
  reply receivers alone does not retract an admitted write.
- Graceful close refuses further admissions and drains pending writes.
  Forced shutdown rejects all unsealed work. A storage failure stops
  admission and reports the failure phase to unsubmitted producers.
  None of these actions can retract a sealed group. Its worker must
  deliver the publication and drain outcomes. No mutex spans storage I/O.

## Burst policy

PERF4 seals the prefix visible on the first worker wakeup. Four producers
with one due time rarely acquire the mutex together. An early worker can
therefore seal part of the burst and pay for another commit.

[CONC3](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue.rs) dispatches a
singleton immediately. Two or three compatible pending requests may wait
until 100 µs from the **first admission**, reserving less than half the
PERF3 window. The clock never restarts. Wakeups reconsider the whole
prefix. Seal immediately on a full group, sync, repeated offset, close
or a deadline at or before the cutoff. A sync at the head runs alone.
Cancellation down to one member ends the wait. A worker seeing only
one request cannot predict future arrivals. Some splits remain possible.

## Verification

The [controlled tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue/tests/fair.rs)
cover head and middle cancellation, dropped registrations, a descheduled
expired sync, promotion before sealing, unequal producer rates and
forced shutdown or a drain failure while an install flush is blocked.
A synthetic clock checks that a singleton never starts a wait. The shared
[queue tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue/tests.rs)
also cover expiry after admission, receiver loss and a seal race.

For each initial width one through four, exercise a group, an explicit
sync and another write. Inject errors and power cuts on both sides of
every write and flush, six write prefixes and four flush masks. Verify
both replies, the predicted restart view, offline diagnosis, all file
bytes and a second reopen with zero writes or flushes. The 1,048 CONC3
interruptions include 24 reverse control tears requiring refusal without
writes. The single, fixed and PERF4 controls add 1,544 interruptions.
The [offline helper matrix](crash-contract.md#regression-gate) and
[full publisher and replay suite](perf2.md#verification-and-reproduction)
remain separate. Reversed controls can still make acknowledged bytes
inaccessible outside the prefix guarantee.

## Trial protocol

Run [the same five loads](perf4.md#matched-trials) with 1,024 mapped
4 KiB writes per run. Compare single dispatch, PERF4 ready-only and
CONC3. Single and PERF4 retain competitive admission. All three collect
registration order using the same instrumentation. The six policy orders
each occur twice. All trials validate the ordered barrier trace, explicit
syncs and full content on reopen. A missing completion or deadline expiry
invalidates the run. The benchmark does not silently retry.

The CSV retains [PERF4's fields](perf4.md#matched-trials) and adds maximum
admission, slip and drain times in nanoseconds, and `max_bypass`. For
each completed request, count later registrations admitted before it.
Compute this outside timing from arrival and admission numbers. Earlier
registrations are counted in `max_other` but excluded from bypass.
The benchmark asserts zero bypass and checks the bound on other
admissions on every CONC3 request, before computing per-producer maxima.

```sh
set -eu
cargo test --locked --release -p astrafs-linux --features commit-experiments --example perf
cargo test --locked --release -p astrafs-linux --features commit-experiments --test images barriers::
cargo build --locked --release -p astrafs-linux --features commit-experiments --example perf
work=$(mktemp -d)
for trial in $(seq 1 12)
do
  target/release/examples/perf conc3 "$work" "$trial" > "$work/conc3-$trial.csv"
done
```
