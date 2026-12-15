# AFS-PERF4 · Group only writes already waiting

## Experiment

The [queue](../platform/linux/examples/perf/targets/queue.rs) runs only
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

[queue4](../platform/linux/examples/perf/targets/queue/bench/ready.rs)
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

The CSV uses `scope=all` for the trial and `0` through `3` for individual
producers on multi-client loads. Time fields are nanoseconds. Slip is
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

[Tests](../platform/linux/examples/perf/targets/queue/tests.rs) check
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
