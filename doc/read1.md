# AFS-READ1 · Linux FUSE read handoff

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

READ1 asks how much the mounted read handoff costs once instrumentation,
backing residency, layout, contention and storage groups are separated.
It adds a [measurement example](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/read1/main.rs)
and one opt-in library feature, `deferred-admission`, which is off by
default. Mounted defaults, worker count, write protocol, disk format,
recovery, trees and allocation are unchanged. See the [review sequence](roadmap.md).

## Decision

**The deferred-admission candidate is rejected under its pre-registered
criteria. Retain the dispatcher.** Default builds compile the original
path. The candidate stays an opt-in Cargo feature so the comparison can be
repeated. Dedicated hardware qualification remains open.

The candidate passed the throughput criterion by a wide margin on this
hosted KVM guest. With four or eight clients, one mount completed 1.43–1.69×
as many first-pass reads (median of paired ratios). All 12 pairs improved
in each primary condition. The median p50 fell by 35–41% and CPU per read by
19–29%. Request accounting was unchanged, and the deterministic and
mounted safety tests pass with the flag on and off.

It failed the guardrail criterion as written. In 37 of the 100 other
conditions, at least one median paired ratio crossed the 5% limit. 28 of
those are direct API conditions and 8 are repeat passes that the kernel page
cache served. None of those reads reaches the dispatcher. On API rows the
off and candidate builds run identical source code, yet 28 of 52 API
conditions crossed the limit. Only 1 of the 22 other first-pass mounted
conditions failed, on p99. The guardrail as registered sits below this
host's noise floor. The rule says to reject if any criterion fails, so
this result is a rejection, not a pass on reinterpretation.

The criteria were registered in [384495c](https://github.com/umutdenizbalkan/AstraFS/blob/384495cec3645537a2c5fa666b3aa12d266923e5/doc/read1.md#candidate-for-dedicated-hardware),
before the candidate was written. That registration also required
dedicated hardware. On request, this comparison ran on the same hosted VM,
with entry conditions checked on the same run. It does not count as
dedicated qualification. Register a [revised guardrail](#before-another-comparison)
before any further run.

## Candidate comparison

### What changed

[`Dispatcher::submit`](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/readers.rs) still hands
each read to an idle worker through the zero-capacity channel. With
`deferred-admission`, it keeps that job's acknowledgement receiver instead
of waiting on it, then returns for the next command. Each handoff discards
receivers whose worker has already confirmed. At most one per worker
can remain, within capacity reserved when the dispatcher starts.

`Dispatcher::exclusive` collects every outstanding confirmation before it
asks for the exclusive session guard. Every earlier read therefore holds
its shared guard first. Later reads cannot pass a waiting writer, because
the dispatcher takes no command while it collects or waits. No session
guard is held while it collects. A refused admission still confirms, so
the collection cannot hang. Mutations, lookups, forgets, opens, releases
and syncs take this guard. Only `getattr`, `flush`, `readdir` and `statfs`
take the shared one.

The registration said the dispatcher would also collect before final sync,
image release and shutdown. The implementation uses the existing drain
instead. Dropping the dispatcher drops its receivers, and the scoped joins
wait for every admitted read before mount can sync or release the image.
Reads whose confirmation was never collected are included.

Worker count, the six-ticket bound, reply ownership, ID reuse, buffer
lifetime, sticky errors and draining are unchanged. The feature adds no
dependency, FFI or unsafe code. See the [boundary audit](harden4.md#ownership-and-cleanup).

### Method

[Source 077b652](https://github.com/umutdenizbalkan/AstraFS/commit/077b652618e72a65f1d0d37bae907475b9a1394b)
was built four times. Later commits change only tests and documentation.
Rebuilt from the final tree with the same toolchain, all four binaries have
identical code and data sections. Only local symbol-name hashes and the
build ID differ. Host details are under [findings](#findings-on-a-hosted-vm).

| Build | Identity | SHA-256 |
| --- | --- | --- |
| off | `variant=off perf_counters=false deferred_admission=false commit_experiments=false debug_assertions=false` | `245c99eae3bd5bc82dccb147c93265dd18cc682d7ba7999f755cf08f3a2e0100` |
| on | `variant=on perf_counters=true deferred_admission=false commit_experiments=false debug_assertions=false` | `5da759fff425fc2e803215cc316f032beb64704b9a8169d0476384ea2e180a18` |
| defer-off | `variant=defer-off perf_counters=false deferred_admission=true commit_experiments=false debug_assertions=false` | `756b4dea51536705467374e8d26f93d905633de1be76900b26ca1ac7ce3bd11e` |
| defer-on | `variant=defer-on perf_counters=true deferred_admission=true commit_experiments=false debug_assertions=false` | `9825657a733210c859d7c93462181fad05efc2af5e1a04815b6b601356ca4250` |

Each of twelve trials ran every build over the same 52 cases in the order of
one row of a Williams square. Each build ran three times in each position.
Each build immediately preceded every other build three times. Each pair
ran in each order six times. `read1 check` accepted 30,720 rows with 7,680
complete keys per build. A ratio is candidate over unchanged, computed
within one trial and case. Medians and ranges cover the 12 pairs.

The candidate is judged on `defer-off` against `off`. Stage times compare
`defer-on` with `on`. The [paired summary](read1-pairs.csv) holds all four
comparisons.

### Entry conditions

Measured on the unchanged builds in the same run.

| Condition | Required | Measured | Met |
| --- | --- | --- | --- |
| 1. dense4m FUSE resident first-pass IOPS, eight clients over four | within 10% | 1.01 (0.97–1.23) | yes |
| 2. group2 FUSE resident, eight clients, two active roots over one | median ≥ 1.2, ≥ 10 of 12 pairs above 1 | 1.79 (1.38–2.88), 12 of 12 | yes |
| 3. Counters-on dispatch per read, four clients over one | ≥ 2× | 41.4 / 15.7 µs = 2.64× | yes |

### Acceptance

| Criterion | Measured | Result |
| --- | --- | --- |
| 1. FUSE resident first passes, four and eight clients, dense4m and one-root group2: median paired IOPS ≥ 1.10 with ≥ 9 of 12 pairs improved | 1.43–1.69, 12 of 12 in all four | pass |
| 2. Every other condition: median paired p50, p99 and CPU ratios ≤ 1.05, IOPS ≥ 0.95, single-client FUSE p50 ≤ 1.03 | 37 of 100 conditions outside a limit | **fail** |
| 3. Counters-on accounting unchanged: one command, job, reply attempt and backing call per first-pass read, no repeat jobs, writes, flushes or copies | 319,488 of each in both counted builds, 0 repeat jobs, 0 writes, flushes or copied bytes | pass |
| 4. Mounted suites, READ1 tests and new deterministic tests pass with the flag on and off | all pass; [tests](#verification) | pass |

Primary conditions, counters off:

| Layout | Roots | Clients | Off IOPS | Candidate IOPS | IOPS ratio | Pairs improved | p50 ratio | p99 ratio | CPU ratio |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| dense4m | 1 | 4 | 19,447 | 30,181 | 1.57 (1.42–1.81) | 12/12 | 0.59 (0.53–0.69) | 0.75 (0.39–1.20) | 0.72 (0.66–0.84) |
| dense4m | 1 | 8 | 20,266 | 29,458 | 1.43 (1.26–1.76) | 12/12 | 0.65 (0.55–0.71) | 0.75 (0.43–3.61) | 0.81 (0.68–0.88) |
| group2 | 1 | 4 | 19,568 | 31,024 | 1.64 (1.38–1.85) | 12/12 | 0.60 (0.48–0.70) | 0.74 (0.39–1.16) | 0.74 (0.61–0.87) |
| group2 | 1 | 8 | 19,211 | 33,009 | 1.69 (1.45–2.07) | 12/12 | 0.59 (0.46–0.68) | 0.62 (0.15–0.84) | 0.71 (0.53–0.81) |

### Guardrails and noise

The table counts conditions with any median ratio outside the criterion 2
limits. The two reference columns compare builds whose dispatchers are
identical and differ only by probes.

| Conditions | Reaches the dispatcher | off → defer-off | off → on | defer-off → defer-on |
| --- | --- | ---: | ---: | ---: |
| FUSE first pass, excluding the four primary | yes | 1 of 22 | 13 of 22 | 20 of 22 |
| FUSE repeat pass | no, 0 jobs | 8 of 26 | 12 of 26 | 14 of 26 |
| Direct API | no mount | 28 of 52 | 47 of 52 | 51 of 52 |

- The direct API path runs the same source in `off` and `defer-off`. Its
  28 failures are this host's noise plus the different code layout of
  another binary. Most were p99 (22) and IOPS (10).
- The one mounted first-pass failure was dense4m, one client, evicted:
  p99 ratio 1.053 (0.47–1.60). In the same condition the IOPS ratio was
  1.13 and the p50 ratio 0.89.
- Every single-client FUSE first-pass p50 ratio was between 0.80 and 0.89.
  The registered limit was 1.03.
- Probes cost more with the candidate. Counters-on over counters-off FUSE
  p50 was 1.06 for the candidate and 0.99 for the unchanged path. Use the
  counters-off builds for candidate latency and throughput.

All FUSE first passes, counters off:

| Layout | Roots | Backing | Clients | Off IOPS | IOPS ratio | Improved | p50 ratio | p99 ratio | CPU ratio |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| dense4m | 1 | Evicted | 1 | 6,588 | 1.13 (0.97–1.58) | 10/12 | 0.89 (0.77–1.02) | 1.05 (0.47–1.60) | 0.84 (0.68–0.96) |
| dense4m | 1 | Evicted | 4 | 15,218 | 1.42 (1.15–1.56) | 12/12 | 0.73 (0.61–0.85) | 0.80 (0.22–1.76) | 0.84 (0.70–0.95) |
| dense4m | 1 | Evicted | 8 | 16,799 | 1.45 (1.21–1.99) | 12/12 | 0.68 (0.48–0.80) | 0.89 (0.37–1.38) | 0.79 (0.63–0.94) |
| dense4m | 1 | Resident | 1 | 10,188 | 1.22 (0.92–1.58) | 11/12 | 0.81 (0.69–0.94) | 0.71 (0.48–2.00) | 0.78 (0.67–1.00) |
| dense4m | 1 | Resident | 4 | 19,447 | 1.57 (1.42–1.81) | 12/12 | 0.59 (0.53–0.69) | 0.75 (0.39–1.20) | 0.72 (0.66–0.84) |
| dense4m | 1 | Resident | 8 | 20,266 | 1.43 (1.26–1.76) | 12/12 | 0.65 (0.55–0.71) | 0.75 (0.43–3.61) | 0.81 (0.68–0.88) |
| dense16m | 1 | Evicted | 1 | 5,732 | 1.17 (0.87–2.02) | 9/12 | 0.80 (0.52–1.10) | 0.90 (0.45–1.72) | 0.82 (0.59–1.00) |
| dense16m | 1 | Evicted | 4 | 15,105 | 1.30 (0.83–1.60) | 10/12 | 0.76 (0.64–0.86) | 0.86 (0.17–4.77) | 0.87 (0.67–1.00) |
| dense16m | 1 | Evicted | 8 | 15,741 | 1.34 (1.21–1.82) | 12/12 | 0.71 (0.59–0.89) | 0.83 (0.25–1.87) | 0.82 (0.65–0.95) |
| dense16m | 1 | Resident | 1 | 10,488 | 1.20 (0.95–1.45) | 11/12 | 0.80 (0.69–1.06) | 0.96 (0.38–2.10) | 0.79 (0.63–1.03) |
| dense16m | 1 | Resident | 4 | 19,275 | 1.53 (1.30–2.17) | 12/12 | 0.61 (0.55–0.72) | 0.76 (0.20–1.68) | 0.77 (0.62–0.90) |
| dense16m | 1 | Resident | 8 | 20,164 | 1.38 (1.21–1.48) | 12/12 | 0.67 (0.64–0.75) | 0.97 (0.66–3.86) | 0.84 (0.79–0.98) |
| frag16m | 1 | Evicted | 1 | 6,123 | 1.09 (0.88–1.40) | 10/12 | 0.89 (0.76–1.06) | 0.98 (0.51–1.87) | 0.85 (0.73–0.97) |
| frag16m | 1 | Evicted | 4 | 15,469 | 1.19 (1.08–1.61) | 12/12 | 0.77 (0.62–0.92) | 0.77 (0.33–1.87) | 0.90 (0.70–0.94) |
| frag16m | 1 | Evicted | 8 | 16,274 | 1.28 (0.99–1.85) | 11/12 | 0.74 (0.57–1.04) | 0.91 (0.26–3.76) | 0.87 (0.65–1.10) |
| frag16m | 1 | Resident | 1 | 10,118 | 1.21 (1.06–1.42) | 12/12 | 0.82 (0.74–0.98) | 0.76 (0.56–0.96) | 0.80 (0.66–0.92) |
| frag16m | 1 | Resident | 4 | 19,025 | 1.59 (1.33–1.83) | 12/12 | 0.60 (0.55–0.70) | 0.75 (0.44–1.16) | 0.77 (0.63–0.86) |
| frag16m | 1 | Resident | 8 | 19,995 | 1.58 (1.26–1.84) | 12/12 | 0.63 (0.52–0.79) | 0.73 (0.22–2.38) | 0.80 (0.63–0.99) |
| group2 | 1 | Evicted | 4 | 16,598 | 1.29 (0.98–2.00) | 11/12 | 0.76 (0.61–0.90) | 0.87 (0.24–2.70) | 0.87 (0.64–1.05) |
| group2 | 1 | Evicted | 8 | 17,622 | 1.45 (1.13–1.55) | 12/12 | 0.67 (0.64–0.87) | 0.79 (0.42–1.74) | 0.79 (0.74–0.94) |
| group2 | 1 | Resident | 4 | 19,568 | 1.64 (1.38–1.85) | 12/12 | 0.60 (0.48–0.70) | 0.74 (0.39–1.16) | 0.74 (0.61–0.87) |
| group2 | 1 | Resident | 8 | 19,211 | 1.69 (1.45–2.07) | 12/12 | 0.59 (0.46–0.68) | 0.62 (0.15–0.84) | 0.71 (0.53–0.81) |
| group2 | 2 | Evicted | 4 | 17,524 | 1.22 (0.94–1.81) | 11/12 | 0.88 (0.65–0.98) | 0.83 (0.15–2.31) | 0.82 (0.64–1.06) |
| group2 | 2 | Evicted | 8 | 23,963 | 1.26 (0.76–1.90) | 10/12 | 0.78 (0.60–0.97) | 0.76 (0.41–1.20) | 0.82 (0.61–1.02) |
| group2 | 2 | Resident | 4 | 28,240 | 1.30 (0.90–1.57) | 9/12 | 0.75 (0.68–1.23) | 0.90 (0.34–1.76) | 0.82 (0.71–1.19) |
| group2 | 2 | Resident | 8 | 35,036 | 1.15 (0.90–1.55) | 10/12 | 0.82 (0.65–1.21) | 0.99 (0.28–3.76) | 0.84 (0.76–1.16) |

### Where the time went

Counters-on medians, µs per application read, first pass.

| Layout | Roots | Backing | Clients | Dispatch | Candidate | Worker | Candidate | Reply | Candidate | On IOPS | Candidate IOPS |
| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| dense4m | 1 | Resident | 1 | 15.7 | 14.9 | 25.1 | 26.7 | 13.2 | 13.5 | 10,415 | 11,965 |
| dense4m | 1 | Resident | 4 | 41.4 | 26.7 | 23.2 | 27.5 | 14.8 | 14.4 | 19,356 | 28,510 |
| dense4m | 1 | Resident | 8 | 39.8 | 24.9 | 22.8 | 26.6 | 14.6 | 14.2 | 19,780 | 30,289 |
| dense4m | 1 | Evicted | 8 | 47.0 | 34.1 | 27.0 | 31.7 | 15.2 | 15.2 | 17,440 | 22,396 |
| group2 | 1 | Resident | 8 | 41.2 | 26.0 | 23.6 | 26.6 | 16.6 | 14.3 | 19,210 | 29,130 |
| group2 | 2 | Resident | 8 | 34.8 | 35.5 | 21.0 | 34.5 | 17.1 | 17.8 | 37,680 | 36,659 |

- Dispatch wait fell by 13–15 µs per read once several clients waited.
  Some of that wait moved to the worker channel. The read reached a worker
  3–5 µs later, because the dispatcher now often hands off before a
  worker is free. Guard wait stayed below 0.2 µs and core time was unchanged.
- One mount still plateaued, at a higher rate: about 30,000 counters-off
  reads per second, 33 µs each. Eight clients reached 0.97 (0.83–1.09) of
  four. The process used 1.9 of four vCPUs instead of 1.65.
- With two active roots the gain shrank to 1.15 and vanished with
  counters on. Two mounts run twelve daemon threads beside eight clients on
  four vCPUs, and worker handoff rose from 21 to 35 µs. One candidate mount
  reached 0.97 (0.72–1.16) of two unchanged mounts with eight clients.
- The registered hypothesis expected no single-client change. Instead the
  single-client p50 fell by 11–20%. The timed stages barely moved: 58.2 µs
  unchanged and 59.4 µs with the candidate. Counters-on wall time fell
  from 96.0 to 83.6 µs per read. The saving lies in untimed work. The
  worker's acknowledgement sits between the guard and core timers. In the
  unchanged path it wakes a parked dispatcher on the read's own critical
  path. With the candidate, usually nobody waits on it. This is an
  inference. The probes do not time that send.

### Hosted runner cross-check

The [READ1 job for 077b652](https://github.com/umutdenizbalkan/AstraFS/actions/runs/49870300919/job/153678414858)
ran two smoke pairs of 256 reads per pass on an AMD EPYC 9V74 runner
(Microsoft hypervisor, Linux 7.0.0-1020-azure, Rust 1.100.1), with all
four builds in Williams order. Two pairs are directional, not evidence.

| Layout | Roots | Clients | Off IOPS | Candidate IOPS | IOPS ratio | p50 ratio | Dispatch on → candidate µs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| dense4m | 1 | 1 | 16,233 | 18,044 | 1.11 | 0.89 | 10.4 → 10.2 |
| dense4m | 1 | 4 | 30,916 | 43,199 | 1.40 | 0.70 | 21.9 → 17.2 |
| dense4m | 1 | 8 | 30,750 | 42,846 | 1.39 | 0.71 | 21.8 → 18.0 |
| group2 | 1 | 4 | 32,381 | 39,720 | 1.23 | 0.79 | 23.2 → 17.9 |
| group2 | 1 | 8 | 31,131 | 40,423 | 1.30 | 0.75 | 21.8 → 18.8 |
| group2 | 2 | 8 | 44,057 | 56,275 | 1.29 | 0.76 | 28.5 → 24.4 |

All rows are FUSE resident first passes. A host with about one fifth of
this guest's idle wake latency moved in the same direction, by less.

### Before another comparison

These proposals come from looking at this run. They are not applied to
it and must be registered before the next comparison starts.

- Apply criterion 2 only where reads reach the dispatcher: FUSE first
  passes. Report API and repeat-pass conditions as a same-run control for
  host noise and code layout.
- Treat a condition as regressed only when its median crosses the limit
  and at least 9 of 12 pairs are worse, mirroring criterion 1.
- Add a mixed workload in which opens, writes or truncates interleave
  with saturated reads. Every exclusive operation now waits for pending
  confirmations, and READ1 times no exclusive operation.
- Run on dedicated hardware, as originally registered.

As an illustration only: under the first two rules, this run would have
had 0 of 22 mounted first-pass regressions. The code-identical API control
would still have flagged 7 of 52 conditions.

## Findings on a hosted VM

This section describes the unchanged path, from the off and on builds of the
run above. It ran in a Docker container on a KVM guest with four vCPUs
(Intel Xeon @ 2.10GHz, one thread per core, one NUMA node), 16 GiB memory
and Linux 6.18.44. Images lived on ext4 on a virtio disk (`/dev/vda`,
reported rotational, mq-deadline). Tools were Rust 1.97.0 in release mode,
util-linux fincore 2.39.3 and fusermount3 3.14.0. The process ran as root.
**This is hosted VM evidence, not bare metal.** Device and hypervisor
caches were outside the experiment's control.

The [trial rows](read1.csv) keep every whole-case row of all four builds.
The [paired summary](read1-pairs.csv) is the output of `read1 summary` for
off/on, off/defer-off, on/defer-on and defer-off/defer-on.
[Calibration rows](read1-wake.csv) cover all twelve trials.

Unless stated otherwise, tables show medians across trials for the
counters-off build. Ratios are computed within each pair first, then
summarized as median (minimum–maximum). Stage times come from the
counters-on build of the same trial and case.

### PERF3 reproduction

Dense 4 MiB stream, 16 MiB v3 image, one client, 1,024 seeded reads per pass.

| Path | Backing | Pass | IOPS | MiB/s | Wall µs/read | p50 µs | p99 µs | p99.9 µs | CPU µs/read | Jobs | Kernel hits |
| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| API | Evicted | First | 28,282 | 110.5 | 35.47 | 40.72 | 131.14 | 285.83 | 14.69 | — | — |
| API | Evicted | Repeat | 408,939 | 1,597.4 | 2.45 | 1.84 | 5.78 | 43.86 | 2.40 | — | — |
| API | Resident | First | 453,840 | 1,772.8 | 2.20 | 1.67 | 3.67 | 38.86 | 2.07 | — | — |
| API | Resident | Repeat | 500,137 | 1,953.7 | 2.00 | 1.59 | 3.73 | 46.74 | 1.95 | — | — |
| FUSE | Evicted | First | 6,588 | 25.7 | 151.78 | 140.05 | 448.87 | 1,068.83 | 122.70 | 1,024 | 0 |
| FUSE | Evicted | Repeat | 567,028 | 2,215.0 | 1.76 | 1.28 | 4.90 | 30.08 | 1.71 | 0 | 1,024 |
| FUSE | Resident | First | 10,188 | 39.8 | 98.15 | 88.58 | 243.90 | 648.09 | 101.36 | 1,024 | 0 |
| FUSE | Resident | Repeat | 575,803 | 2,249.2 | 1.74 | 1.27 | 4.89 | 39.46 | 1.66 | 0 | 1,024 |

Jobs and kernel hits come from the counters-on build. Mounted repeat
passes again sent **zero** jobs to the daemon. Their rates describe the
kernel page cache. Every p99.9 here is the second-slowest of 1,024 reads,
so the rows flag it as thin. Paired per trial, FUSE added 96.2 µs
(84.4–114.9) of wall time per resident first read and 118.5 µs
(97.2–153.5) per evicted first read over the core API.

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
| dense4m | API | Evicted | 1 | — | — | — | 0.068 | 0.044 | 34.32 | 33.64 | 32.74 | — | 35.47 |
| dense4m | API | Resident | 1 | — | — | — | 0.068 | 0.035 | 1.96 | 1.56 | 0.92 | — | 2.20 |
| dense4m | FUSE | Evicted | 1 | 16.67 | 28.89 | 0.19 | 0.247 | 0.068 | 57.84 | 56.61 | 54.55 | 14.08 | 151.78 |
| dense4m | FUSE | Resident | 1 | 15.69 | 25.10 | 0.17 | 0.188 | 0.063 | 4.01 | 3.24 | 1.73 | 13.23 | 98.15 |
| dense4m | FUSE | Evicted | 4 | 45.23 | 25.89 | 0.17 | 0.167 | 0.072 | 49.03 | 48.03 | 46.08 | 14.32 | 65.72 |
| dense4m | FUSE | Resident | 4 | 41.38 | 23.21 | 0.16 | 0.129 | 0.061 | 3.90 | 3.18 | 1.69 | 14.84 | 51.43 |
| dense4m | FUSE | Evicted | 8 | 46.96 | 27.01 | 0.16 | 0.164 | 0.070 | 51.86 | 50.79 | 48.77 | 15.18 | 59.54 |
| dense4m | FUSE | Resident | 8 | 39.82 | 22.76 | 0.15 | 0.118 | 0.061 | 3.97 | 3.19 | 1.77 | 14.59 | 49.34 |
| frag16m | FUSE | Resident | 1 | 16.07 | 24.83 | 0.16 | 0.301 | 0.061 | 4.23 | 3.30 | 1.88 | 12.62 | 98.85 |
| group2, one root | FUSE | Resident | 8 | 41.20 | 23.58 | 0.15 | 0.114 | 0.048 | 4.23 | 3.46 | 1.87 | 16.56 | 52.06 |
| group2, two roots | FUSE | Resident | 8 | 34.79 | 21.00 | 0.12 | 0.100 | 0.057 | 6.01 | 5.33 | 2.49 | 17.12 | 28.54 |

- With one client and resident backing, dispatch and worker handoff took
  40.8 µs of each read. Core work took 4.0 µs. Reply took 13.2 µs. The
  visible stages total 58.2 µs against 96.0 µs of counters-on wall time.
  The remainder includes kernel request delivery, decoding before ticket
  registration, the worker's acknowledgement and client wakeup. It is not
  measured kernel time.
- Guard wait stayed below 0.2 µs. No writer competed with these reads.
- Wall µs/read for several clients is elapsed time divided by all reads.
  Per-request stage means overlap across clients and can exceed it.

### Probe overhead

Paired counters-on/off ratios for first passes, summarized over the 13
conditions of each path and residency.

| Path | Backing | Median p50 ratio | Condition range | Median IOPS ratio | Median CPU ratio | Median p50 delta µs |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| API | Evicted | 1.012 | 0.94–1.17 | 1.022 | 1.058 | 0.73 |
| API | Resident | 1.358 | 1.19–1.43 | 0.831 | 1.269 | 0.95 |
| FUSE | Evicted | 0.990 | 0.91–1.05 | 1.011 | 1.008 | −2.30 |
| FUSE | Resident | 0.986 | 0.93–1.04 | 0.995 | 1.005 | −3.47 |

For the single-client FUSE resident control, the p50 ratio was 1.04
(0.83–1.17) and the on build was slower in 7 of 12 pairs. Probes cost
about 1 µs per resident API read, which is visible against a 1.7 µs read.
For mounted reads the median ratios stayed within 1.4% of parity, and no
condition's median exceeded 1.06. That is inside pair-to-pair variation.
Use the counters-off build for API latency claims. With the candidate,
probes cost more on mounted reads. See [guardrails](#guardrails-and-noise).

### Clients and saturation

Dense 4 MiB stream, first pass. Client finish is the slowest client's
elapsed time over the fastest client's, per trial.

| Path | Backing | Clients | IOPS | p50 µs | p99 µs | CPU µs/read | Client finish max/min | Dispatch µs (on) | Worker µs (on) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| API | Evicted | 1 | 28,282 | 40.7 | 131.1 | 14.7 | 1.00 | — | — |
| API | Evicted | 4 | 69,369 | 56.2 | 250.1 | 17.2 | 1.03 (1.01–1.06) | — | — |
| API | Evicted | 8 | 77,024 | 108.9 | 472.6 | 16.2 | 1.05 (1.01–1.18) | — | — |
| API | Resident | 1 | 453,840 | 1.7 | 3.7 | 2.1 | 1.00 | — | — |
| API | Resident | 4 | 682,878 | 2.7 | 11.3 | 3.4 | 1.57 (1.14–1.90) | — | — |
| API | Resident | 8 | 596,297 | 2.7 | 13.9 | 4.1 | 2.10 (1.30–4.78) | — | — |
| FUSE | Evicted | 1 | 6,588 | 140.1 | 448.9 | 122.7 | 1.00 | 16.7 | 28.9 |
| FUSE | Evicted | 4 | 15,218 | 234.3 | 602.0 | 110.7 | 1.01 (1.00–1.05) | 45.2 | 25.9 |
| FUSE | Evicted | 8 | 16,799 | 442.5 | 894.9 | 102.8 | 1.02 (1.01–1.03) | 47.0 | 27.0 |
| FUSE | Resident | 1 | 10,188 | 88.6 | 243.9 | 101.4 | 1.00 | 15.7 | 25.1 |
| FUSE | Resident | 4 | 19,447 | 200.3 | 368.2 | 85.4 | 1.01 (1.01–1.04) | 41.4 | 23.2 |
| FUSE | Resident | 8 | 20,266 | 387.6 | 640.6 | 81.9 | 1.01 (1.01–1.03) | 39.8 | 22.8 |

- One mount stopped scaling at four clients. Resident throughput moved
  from 19,447 to 20,266 IOPS at eight clients while p50 almost doubled.
  That is one admitted read per 49 µs.
- Dispatch is the wait from ticket registration until the dispatcher
  takes the command. It rose from 16 to about 40 µs per read with several
  clients. Worker handoff and core time stayed flat.
- The process, daemon included, used about 1.65 of four vCPUs at that
  point. The API path reached 682,878 resident IOPS with four clients.
  The limit lies in the mount's serialized admission, not in the CPU
  budget, the core or the backing file.
- FUSE clients finished within 5% of each other. The API's direct
  resident clients were less even: up to 4.8× apart with eight threads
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
| API | Evicted | 4 | 66,800 | 52,302 | 0.78 (0.63–1.33) | 1.04 (0.83–1.14) | 0.89 (0.25–1.52) | 1.20 (0.76–1.77) | 1.09 (1.01–1.20) |
| API | Evicted | 8 | 86,327 | 57,321 | 0.61 (0.52–1.14) | 1.20 (0.78–1.52) | 1.12 (0.26–4.73) | 1.33 (1.00–1.70) | 1.05 (1.01–1.24) |
| API | Resident | 4 | 651,575 | 598,974 | 0.95 (0.59–1.53) | 1.03 (0.73–1.25) | 1.28 (0.27–5.37) | 1.17 (0.69–1.23) | 1.14 (1.01–1.66) |
| API | Resident | 8 | 609,212 | 561,128 | 0.95 (0.34–1.63) | 0.98 (0.85–1.17) | 0.60 (0.26–1.98) | 1.10 (0.79–1.25) | 1.20 (1.00–2.13) |
| FUSE | Evicted | 4 | 16,598 | 17,524 | 1.07 (0.66–1.57) | 0.88 (0.75–1.05) | 0.91 (0.23–6.36) | 1.10 (0.82–1.34) | 1.04 (1.01–1.08) |
| FUSE | Evicted | 8 | 17,622 | 23,963 | 1.43 (1.03–1.68) | 0.60 (0.49–0.80) | 1.06 (0.68–2.39) | 1.01 (0.83–1.29) | 1.15 (1.01–1.41) |
| FUSE | Resident | 4 | 19,568 | 28,240 | 1.47 (1.13–1.75) | 0.60 (0.41–0.72) | 0.81 (0.56–1.75) | 0.97 (0.72–1.14) | 1.07 (1.00–1.20) |
| FUSE | Resident | 8 | 19,211 | 35,036 | 1.79 (1.38–2.88) | 0.48 (0.35–0.67) | 0.81 (0.12–2.52) | 0.87 (0.70–1.10) | 1.18 (1.02–1.39) |

- The second mount did not make storage faster. Without FUSE, two roots
  were about 5% slower with resident backing and 22–39% slower after
  eviction. One root reads its whole 4 MiB stream, while two roots read
  half of each stream from two image regions. Core time per evicted FUSE
  read with eight clients rose from 52 to 105 µs.
- FUSE gained anyway. Each root brings its own event loop, dispatcher and
  four workers. With resident backing, two roots reached 35,036 IOPS on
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
| API | Evicted | 1 | 41.7 | 44.2 | 1.02 (0.81–1.52) | 86 | 203 |
| API | Resident | 1 | 1.9 | 2.1 | 1.12 (0.89–1.46) | 55 | 123 |
| FUSE | Evicted | 1 | 155.6 | 144.3 | 0.95 (0.59–1.19) | 236 | 393 |
| FUSE | Resident | 1 | 86.2 | 89.6 | 1.01 (0.83–1.16) | 157 | 301 |
| FUSE | Resident | 8 | 383.5 | 380.7 | 1.00 (0.89–1.11) | 125 | 253 |

Mapping time roughly doubled but stayed under 0.4 µs. Mounted latency
did not change beyond pair-to-pair variation. The resident API read was
slower in 10 of 12 pairs, by a median 0.2 µs. That is more than the
0.07 µs of extra mapping, and the counters do not attribute the rest.
Mapping took longer in a worker than in the API thread. The worker had
just been woken, so its caches were likely colder.

### Handoff calibration

`read1 wake` times the dispatcher's primitive alone. A parked thread
takes a job through a zero-capacity channel and acknowledges it on a
fresh channel. No filesystem is involved. It runs 2,000 samples with a
200 µs gap, letting the receiver park, then 2,000 back to back.

| Host | Samples | Idle wake p50 µs | Idle admission p50 µs | Back-to-back wake p50 µs | Back-to-back admission p50 µs |
| --- | ---: | ---: | ---: | ---: | ---: |
| This KVM guest, 12 trials | 2,000 each | 50.3 (42.4–66.5) | 81.0 (69.8–103.4) | 12.3 (11.2–14.4) | 25.3 (22.7–29.2) |
| GitHub runner, AMD EPYC 9V74, 077b652 | 2,000 | 9.8 | 20.0 | 8.8 | 17.7 |
| GitHub runner, AMD EPYC 9V74, earlier run | 2,000 | 7.6 | 15.6 | 6.7 | 13.6 |
| GitHub runner, Intel Xeon Platinum 8370C | 2,000 | 9.6 | 19.5 | 15.0 | 28.3 |

The mount's admission cycle includes such a hop into the dispatcher, a
hop into a worker and an acknowledgement back. At saturation one mount
admitted a read every 49 µs on this guest, close to two back-to-back
admissions. Without the acknowledgement wait, the candidate admitted one
every 33 µs. The calibration explains the order of magnitude, not the
exact stage times.

### Hosted CI cross-check

The [READ1 job for 0723d91](https://github.com/umutdenizbalkan/AstraFS/actions/runs/49863414862/job/153654034401)
ran on an Intel Xeon Platinum 8370C runner, and the [job for 077b652](https://github.com/umutdenizbalkan/AstraFS/actions/runs/49870300919/job/153678414858)
on an AMD EPYC 9V74 runner. Both used Linux 7.0.0-1020-azure and Rust
1.100.1, with two smoke pairs of 256 reads per pass. These directional
numbers are not part of the paired evidence.

- A resident first FUSE read had a p50 of 59.7 µs on the Intel runner and
  60.1 µs on the AMD runner. Counters-on dispatch took 10.4 µs on both.
- One mount reached about 31,000–34,000 resident IOPS with four clients
  and about the same with eight. With eight clients, the grouped image
  reached 37,435 IOPS on one root and 59,451 on two on the Intel runner,
  and 31,131 and 44,057 on the AMD runner.

The same plateau and the same second-root gain appeared on hosts with
about one fifth of this guest's idle wake latency.

### Residency and accounting

- Every evicted image held zero resident bytes after conditioning.
  Opening the stream brought in 69,632 bytes for dense images, 65,536
  for the fragmented one and 110,592 for both groups. Each evicted first
  read then added a median 4.1–4.4 KiB of residency. Every resident image
  stayed fully resident through both passes.
- In each counted build, 319,488 FUSE first-pass reads produced exactly
  319,488 commands, jobs, reply attempts, blocks and backing calls.
  Repeat passes had 319,488 kernel hits and no jobs. The 638,976 API reads
  produced the same number of blocks and positional reads.
- No counters-on row recorded a write, flush or copied byte.
- After every case the harness unmounted, checked all roots offline,
  compared the image digest and reread every stream through a fresh
  session. Mounting and reading never changed an image.

## Harness

`read1` is one example built four times: without features, with
`perf-counters`, with `deferred-admission` and with both. Measurement modes
refuse `commit-experiments`. The counters are compiled into the Linux
library, so off builds contain no probe code at all. Every build runs the
same workload, validation, timing and release profile. Unavailable
counters are written as `NA`. `identity` names the build and its features.

The example reuses the original 4 KiB seeded shuffle and data pattern from
the [PERF workload](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/plan.rs). A test pins
the original plans and contents. Cache conditioning is
[shared](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/cache.rs) with `reads3`.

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
Excluded: other worker counts, writeback mounts, concurrent writers,
opens or truncates during timing, more than two groups and files larger
than 16 MiB.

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
rows of counted builds. Groups share one process-wide sample.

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
  is the wait for the shared session guard. With the candidate it also
  includes a writer's wait for pending confirmations. READ1 times no
  writer. **Reply** times the winning reply call. **Core** surrounds the
  shared read, including **map** (offset translation), **group** (image
  range checks) and **backing** (stamp checks around the positional read,
  **pread**). The worker's acknowledgement is not timed.
- Stage columns divide accumulated nanoseconds by application reads.
  They are means, not percentiles. Kernel FUSE work before the callback,
  client wakeup and scheduling are not timed.
- **Kernel hits** are application reads minus daemon jobs.

`read1 check` needs at least two builds and rejects any build that does
not cover every key. It also rejects duplicate keys, bad sample counts,
unsorted or unflagged percentiles, residency outside the condition, extent
and run disagreement, counters outside counted `all` rows, and accounting
that does not reconcile. `read1 summary BASE TEST` pairs two builds by
trial and case. It computes every ratio within a pair before taking
medians. Stage columns come from the test build if it is counted, else
from the base build.

## Verification

- `cargo test --locked --release -p astrafs-linux --example read1 -- --include-ignored`
  passes eleven tests in each of the four builds, including two mounted
  ones. They cover matrix balance, direct cases with full accounting, every
  layout against its catalog and raw bytes after reopen, the fragmented
  write order, the original plan pins, accounting and row rejection,
  pairing of any two builds, nearest-rank tails and a mounted run of three
  saturated and grouped cases. A failing workload and a refused mount still
  unmount and join, leaving the image unchanged.
- [Dispatcher tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/readers/tests.rs) cover
  the candidate. A writer collects every deferred admission before its
  guard. Pending confirmations stay bounded and survive loss of the
  dispatcher. A pending admission in one group never holds back another
  group's reads or writer. In both builds, a refused admission still
  confirms and its error stays sticky.
- A [reply test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/callbacks/tests.rs) uses the
  real ticket table. While admissions are pending, a read is interrupted,
  its request ID is reused and another client disappears. Each request
  gets at most one reply, the writer still waits for all three, and
  teardown drains a last pending read.
- Replacing the collection with `clear()` made each of the three ordering
  tests fail in 20 of 20 runs. The unmodified tests passed 30 of 30 runs.
- The library, mounted suite and READ1 tests pass with the flag on and
  off, with and without `perf-counters`. The existing mounted tests cover
  an interrupted reader with all workers busy and independently drained
  group roots.
- [Linux CI](../.github/workflows/linux.yml) builds all four variants and
  checks their identities. Only counted builds may contain counter code.
  It runs the READ1 tests for each build. It also runs the Linux library
  and mounted suites with the candidate, and the mount tests with
  `perf-counters` as well. Two balanced smoke pairs of the four builds
  follow, then `read1 check`, three summaries and an independent row
  check. CI has no performance thresholds.

## Limitations

- All paired evidence comes from one hosted KVM guest. Its virtual disk
  reports as rotational. Host caches and neighbors were uncontrolled.
- The registered guardrail could not be met by a code-identical rebuild on
  this host, so the candidate's rejection says little about real
  regressions. It also proves no absence of one.
- READ1 times no exclusive operation. The candidate makes every open,
  write and other mutation wait for pending confirmations. Mixed
  workloads were not measured.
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
backing filesystem and Rust version. Keep all four binaries.

```sh
declare -A features=([off]="" [on]="perf-counters" [defer-off]="deferred-admission" [defer-on]="perf-counters,deferred-admission")
for variant in off on defer-off defer-on
do
  flags=()
  if [ -n "${features[$variant]}" ]; then flags=(--features "${features[$variant]}"); fi
  cargo test --locked --release -p astrafs-linux "${flags[@]}" --example read1 -- --include-ignored
  cargo build --locked --release -p astrafs-linux "${flags[@]}" --example read1
  cp target/release/examples/read1 "$OUT/read1-$variant"
  "$OUT/read1-$variant" identity
done
rows=("off defer-off defer-on on" "defer-off on off defer-on" "on defer-on defer-off off" "defer-on off on defer-off")
for trial in $(seq 1 12)
do
  for variant in ${rows[$(( (trial - 1) % 4 ))]}
  do
    "$OUT/read1-$variant" full "$DIR" "$trial" > "$OUT/$variant-$trial.csv"
  done
  "$OUT/read1-off" wake "$trial" > "$OUT/wake-$trial.csv"
done
cd "$OUT"
files=$(ls off-*.csv on-*.csv defer-off-*.csv defer-on-*.csv)
./read1-on check $files
for pair in "off on" "off defer-off" "on defer-on" "defer-off defer-on"
do
  ./read1-on summary $pair $files
done > pairs.csv
```

The hosted trials took about sixteen minutes. `summary` prints its header
for each pair; keep the first. `smoke` runs the same matrix with 256 reads
per pass. To rebuild the committed rows, keep the header and the `all` rows
of each file. `read1 check` needs the complete per-trial files.
