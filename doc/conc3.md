# AFS-CONC3 · Fair writer admission and burst grouping

This is an isolated Linux image experiment. The mounted path, portable
core, disk format, barriers, acknowledgement timing and recovery rules
are unchanged. See the [PERF4 baseline](perf4.md) and the
[restart contract](crash-contract.md).

## Admission order

[Registration](../platform/linux/examples/perf/targets/queue/admission.rs)
assigns a monotonically increasing arrival number at the first acquisition
of the queue mutex. A later acquisition assigns the admission number if
the FIFO was full. An uncontended submission receives both numbers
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
  three. This bounds the number of admissions. Progress still depends on
  service progress and scheduling of eligible threads.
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

[CONC3](../platform/linux/examples/perf/targets/queue.rs) dispatches a
singleton immediately. Two or three compatible pending requests may wait
until 100 µs from the **first admission**, reserving less than half the
PERF3 window. The clock never restarts. Wakeups reconsider the whole
prefix. Seal immediately on a full group, sync, repeated offset, close
or a deadline at or before the cutoff. A sync at the head runs alone.
Cancellation down to one member ends the wait. A worker seeing only
one request cannot predict future arrivals. Some splits remain possible.

## Verification

The [controlled tests](../platform/linux/examples/perf/targets/queue/tests/fair.rs)
cover head and middle cancellation, dropped registrations, a descheduled
expired sync, promotion before sealing, unequal producer rates and
forced shutdown or a drain failure while an install flush is blocked.
A synthetic clock checks that a singleton never starts a wait. The shared
[queue tests](../platform/linux/examples/perf/targets/queue/tests.rs)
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
