# AFS-PERF4 · Group only writes already waiting

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

## Findings on hosted Linux

**Keep ready-only as the next experimental baseline.** Under sustained
pressure it captured nearly all of the fixed window's grouping benefit
while preserving singleton dispatch when idle. Keep it out of mounts.
See [CONC3](conc3.md) for the subsequent admission and burst comparison.
This baseline left producer progress open. Its fixed window produced
better burst tails.

[Source 410cb4e](https://github.com/umutdenizbalkan/AstraFS/commit/410cb4ea2c2558ca73a2c2b56fa2333ab82bb1f1)
ran on [one GitHub-hosted Linux runner](https://github.com/umutdenizbalkan/AstraFS/actions/runs/49512234237/job/152429678600).
The PR test tree matched the source tree. The runner exposed four CPUs
on an AMD EPYC 7763 in a Microsoft x86-64 VM with Linux 7.0.0-1020-azure,
ext4 and Rust 1.100.1. The [180 trial summaries](perf4.csv) and
[576 producer rows](perf4-producers.csv) cover 184,320 writes and 4,608
explicit syncs. No request expired before sealing.
All runs passed offline diagnosis and full content comparison on reopen.

The table gives medians across 12 trials. Writes/s includes drain. Each
latency column is a median of trial percentiles, in microseconds. CPU
is process CPU time per write. Half commits in the table result from
averaging the two middle counts. Paired ratios and differences below
compare matching trials first, so they can differ from calculations on
the table medians.

| Load | Policy | Writes/s | CPU µs | Commits | Flushes | Ack p50 | Ack p99 | Ack p99.9 | Drain p99 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| idle | single | 1,166.3 | 203.4 | 1,024 | 4,096 | 401.7 | 862.2 | 2,528.3 | 2,084.3 |
| idle | fixed | 856.4 | 211.7 | 1,024 | 4,096 | 704.9 | 1,271.4 | 2,941.1 | 2,591.7 |
| idle | ready | 1,164.1 | 203.7 | 1,024 | 4,096 | 401.9 | 820.9 | 2,677.2 | 1,826.1 |
| spaced | single | 833.5 | 198.3 | 1,024 | 4,096 | 414.7 | 2,558.5 | 4,002.9 | 3,115.4 |
| spaced | fixed | 833.3 | 197.8 | 1,005.5 | 4,022 | 710.7 | 2,804.8 | 4,217.4 | 3,509.6 |
| spaced | ready | 833.5 | 194.4 | 1,009.5 | 4,038 | 416.8 | 2,363.9 | 3,931.4 | 2,934.6 |
| burst | single | 834.1 | 194.1 | 1,024 | 4,096 | 1,901 | 4,788.1 | 6,268.1 | 5,208 |
| burst | fixed | 835.6 | 104.9 | 256 | 1,024 | 592 | 2,178.6 | 2,637.8 | 2,984.4 |
| burst | ready | 835.3 | 119.2 | 385.5 | 1,542 | 572.6 | 2,512.9 | 4,013.6 | 3,099.1 |
| pressure | single | 1,187.3 | 213.8 | 1,024 | 4,096 | 7,974.5 | 50,602.6 | 145,176.4 | 51,122.7 |
| pressure | fixed | 4,092.6 | 74.9 | 256 | 1,024 | 3,036.4 | 10,821.4 | 38,752.7 | 11,297.3 |
| pressure | ready | 4,085.4 | 76.3 | 257 | 1,028 | 2,912.5 | 9,996.6 | 29,351.3 | 10,424.9 |
| mixed | single | 1,188.5 | 211.4 | 1,024 | 4,224 | 7,983.3 | 54,647.6 | 134,679.8 | 55,080.1 |
| mixed | fixed | 2,837.6 | 100.1 | 394.5 | 1,706 | 3,879.1 | 19,078.5 | 52,079.6 | 19,416.6 |
| mixed | ready | 2,872.2 | 100 | 392.5 | 1,698 | 3,844.9 | 17,981.7 | 48,248.6 | 18,423.9 |

- **Pressure.** Ready delivered 3.44× single throughput (range 3.30–3.57×)
  and cut flushes 74.9%. Across the 12 runs, 3,060 of 3,084 commits
  held four writes. The paired throughput ratio against fixed was 0.99×.
- **Mixed sync.** Ready preserved 128 caller syncs per run, delivered
  2.38× single throughput (2.29–2.50×) and cut flushes 59.8%. It beat
  single in all 12 pairs under both mixed and sustained load.
- **Idle and spaced.** With no peer possible, both single and ready
  spent a median 9 µs in the queue. Fixed spent 310 µs. Ready reduced
  median acknowledgement time versus fixed in all 12 idle and all
  12 spaced pairs, by a paired median of 303 and 293 µs respectively.
  Relative to single, idle p50 moved by −0.2 µs (−24.5 to +7.5 µs)
  and spaced p50 by −4.6 µs (−15.1 to +5.8 µs). Six idle and four
  spaced pairs regressed. The absence of a timer cannot guarantee a
  latency win. Idle p99.9 was also higher than single in the table.
- **Burst.** The offered rate limits throughput here and in the spaced
  case. Ready can split a burst before all four producers arrive. It
  used 50.6% more flushes than fixed. Its p99 acknowledgement was worse
  in nine pairs, by a paired median of 413 µs across all twelve.

### Fairness before admission

The service preserved FIFO order for admitted work. A producer waiting
for space can still lose repeated races when the worker releases slots.
Under pressure the median ready run had 485 blocked requests. In trial
10, producer 1 saw **355 other admissions during one wait**. The
worst single and fixed waits by this measure were 462 and 210 other
admissions. All producers completed their 256 requests. Completion of
these finite workloads establishes no starvation bound.

With ready dispatch under pressure, the median difference between
the slowest and fastest producer p99 admission times in a trial was
7.72 ms. It reached 15.12 ms for mixed syncs. Pressure also had
108 ms of median scheduling slip. A 10.42 ms p99 from actual offer to
drain coexisted with 223.55 ms p99 from scheduled arrival to drain.
Before any mount experiment, compare ordered capacity waiters with this
control under asymmetric traffic. Include expiry, cancellation and shutdown
while producers wait for a slot.

These measurements apply to buffered, mapped 4 KiB overwrites on one
private image. They cannot establish a mounted speedup, a comparison
with XFS, general fairness or performance on dedicated NVMe.

## Experiment

The [queue](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue.rs) runs only
in the opt-in performance example. One worker owns a v3 file and its
journal. The FIFO holds eight waiting writes and the worker holds at
most four active writes. Admission, cancellation and sealing use one
mutex. The worker releases it before I/O. No file format, mount, caller
sync or acknowledgement rule changes.

| Policy | Decision when a request is present |
| --- | --- |
| single | Dispatch the oldest request alone. |
| fixed | Allow 250 µs from the oldest admission to collect up to four. A conflict, sync, earlier deadline, full group or close ends the wait. |
| ready | Seal the longest legal prefix immediately, up to four. Only an empty queue waits for a producer. |

First remove expired entries. End the prefix before a repeated block or
a sync. A sync at the head runs alone after all earlier drains. Later
requests cannot pass it. The sealed members share publication. Ordinary
acknowledgements follow publish and the separate drain result follows
checkpoint. A sync acknowledgement requires its own caller flush. Keep
the [failure and cancellation contract](perf3.md#queue-contract).

## Matched trials

[queue4](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue/bench/ready.rs)
uses the same seed for all policies in a trial. Each run creates a fresh
16 MiB regular image, fills a 4 MiB file and warms the writer before
timing. Overwrite each mapped 4 KiB block once in a seeded permutation.
Rotate the first load and cycle through all six policy orders twice
over 12 trials. Each trial has five loads.

| Load | Producer schedule |
| --- | --- |
| idle | One producer waits for drain before offering the next write. No second request can arrive while the first is waiting. |
| spaced | Four producers alternate planned offers every 1,200 µs. |
| burst | All four have the same due time every 4,800 µs. This matches the mean spaced rate. |
| pressure | Four producers alternate every 25 µs. |
| mixed | Same as pressure with one explicit sync per eight planned writes. Rotate the sync role across producers, 32 per producer. |

Actual admission order determines FIFO order. Producer scheduling and
backpressure can change the realized arrivals and sync positions. Each
request has ten seconds from actual offer through sealing. Expiry or
any missing completion invalidates the run. No retries or dropped samples.
Elapsed time includes release of producers, scheduling, backpressure,
final drain and joins. Process CPU time includes all threads. The timed
path includes counters. Outside timing require consecutive ticket and
commit IDs, whole groups, ordered drain and seal, exactly four ordered
barriers per commit plus each caller sync, correct payload and home
counts, clean offline check and every reopened byte.

The benchmark emits a CSV with `scope=all` for the trial and `0` through
`3` for individual producers on multi-client loads. The published tables
split these rows by scope and omit empty trial-only fields from producer rows. Time fields are nanoseconds. Slip is
planned to actual offer (zero by definition for idle), admit is offer to
admission and wait is admission to sealing. Ack and drain start at actual
offer and end at the server timestamp. Due-to-drain includes slip.
Percentiles use nearest rank. Trial p99.9 is the second slowest of 1,024
samples. Producer rows have 256 samples each. `blocked` counts requests
that waited on a full FIFO. `max_other` is the most other admissions
during any one such wait, excluding initial mutex acquisition. These
measure pressure and possible starvation before admission. FIFO ordering
alone gives no bound on that wait. `g1` through `g4` count commits by size.

## Restart and cancellation checks

[Tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue/tests.rs) check
the decision at admission without relying on timing thresholds. They
exercise full admission, expiry, cancellation against sealing, repeated
offsets, a lost receiver and closure. For each ready prefix length 1–4,
follow the group with a sync and a trailing request. Inject failure and
power loss before and after each write and flush, six torn prefixes per
write and four persistence masks per flush. Require the exact result on
both completion channels once, including shared errors and unsubmitted
work. Predict the [restart view](crash-contract.md) from the schedule.
Check offline, reopen durable bytes twice and verify the full file.
The second reopen must issue no writes or flushes.

The ready matrix has 1,048 interruptions. Of those, 24 reversed control
tears require refusal without writes on both attempts. This can leave
acknowledged data inaccessible outside the prefix model. The fixed and
single controls add 278 and 218 interruptions using the original three
masks. Run the [publisher and replay tests](perf2.md#verification-and-reproduction)
and the [offline checker matrix](crash-contract.md#regression-gate) as well.
The simulator cannot establish physical power-loss safety.

## Reproduction

Use a private directory on a Linux filesystem supporting file cache advice.
No device or FUSE access is required. The [Linux workflow](../.github/workflows/linux.yml)
checks the output with no speed threshold. The original `queue3` command
retains its 128 requests, mixed schedule and CSV columns.

```sh
set -eu
cargo test --locked --release -p astrafs-linux --features commit-experiments --example perf
cargo test --locked --release -p astrafs-linux --features commit-experiments --test images barriers::
cargo build --locked --release -p astrafs-linux --features commit-experiments --example perf
work=$(mktemp -d)
for trial in $(seq 1 12)
do
  target/release/examples/perf queue4 "$work" "$trial" > "$work/trial-$trial.csv"
done
```

### Recalculate paired results

Run this from the repository root. Each speed ratio uses the same number of
writes, so dividing control time by ready time gives the throughput ratio.
A positive acknowledgement difference means ready took longer.

```python
import csv
from statistics import median

with open("doc/perf4.csv", encoding="utf-8") as source:
    data = {(r["load"], r["policy"], int(r["trial"])): r
            for r in csv.DictReader(source)}

for load in ("idle", "spaced", "burst", "pressure", "mixed"):
    for control in ("single", "fixed"):
        speed, latency = [], []
        for trial in range(1, 13):
            a = data[load, "ready", trial]
            b = data[load, control, trial]
            speed.append(int(b["elapsed_ns"]) / int(a["elapsed_ns"]))
            latency.append((int(a["ack_p50_ns"]) - int(b["ack_p50_ns"])) / 1000)
        print(load, control, round(median(speed), 3), round(median(latency), 1))
```
