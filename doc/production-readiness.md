# AstraFS production readiness

**Experimental. Use private, disposable images only.** Each open item below
needs independent evidence before a production recommendation. Keep
milestone history and implementation tasks in the [work checklist](TODO.md).

The [production roadmap](roadmap.md#production-roadmap) maps these gates
to planned work. LINUX2 and MEDIA1 cover controlled failures. MEDIA2
checks a disposable drive. SOAK1 and POWER1 require separate evidence
for sustained workloads and physical power loss. Keep each unsupported
operation and untested storage stack explicit. The [mainline
track](roadmap.md#mainline-track) adds the [kernel entry gates](#mainline-entry).

## Image integrity and recovery

- [ ] Establish bounded parsing and recovery on untrusted images, including
  resource budgets, malformed graphs and failure before installation.
  Evidence so far includes [v0 admission limits, transfer races and short
  coverage-guided runs](harden3.md#evidence) and [HARDEN5 group and page
  limits](harden5.md#recovery-admission). Extend testing beyond these
  fixtures and address concurrent backing changes before marking this complete.
- [ ] Bound the parsing of every new on-disk structure. Each structure in
  [format 2](format1.md#untrusted-images) needs its listed decoder checks, a
  fuzz target, golden images and FSCK cases before an image in that format is
  accepted from untrusted media. Corrupt input must return an error without a
  panic, a hang, unbounded allocation or out-of-bounds access. Probe must
  refuse `J * N` above 65,536 before replay ([recovery
  bounds](format1.md#recovery-bounds)), and unsupported feature and digest
  algorithm combinations ([feature flags](format1.md#feature-flags)). Tail
  slots must be checked for state, floor bound and pair rules before the ring
  is read ([selecting a tail](format1.md#selecting-a-tail)). META2a adds
  [provisional decoders](format2-codecs.md) for single blocks and the two
  header copies, with typed errors, golden blocks and nine short fuzz targets.
  META2b's simulator [recovery](format2-journal.md) uses them and checks the
  ring limit before journal I/O, with one more fuzz target. META2c.1 adds
  bounded [tree walks](format2-trees.md) with typed errors and a fuzz target.
  META2c.2 adds [checks between trees](format2-namespace.md#operations) and
  bounded parent walks to it, and META2c.3 [bounded mapping
  queries](format2-mappings.md#mapping-query) with a second fuzz target.
  META2c.4 checks [orphan records](format2-orphans.md#checks-between-records)
  against their inodes, with a third one. The [opt-in mount](format2-mount.md)
  uses all of them. META2c.5 opens
  whole images offline with a [checker](format2-fsck.md) that has bounded
  reads and memory, a damage case for each rule, golden images and a fuzz
  target. The format is not frozen, so this gate stays open.
- [ ] Demonstrate atomic publication, restart and safe block reuse for
  multi-page metadata and incremental transactions.
  [CORE8](core8.md#verification) covers bounded full snapshots in the
  simulator and Linux image tests. [CORE9](core9.md#verification) covers
  incremental publication and fixed page reuse in an exclusive session.
  [CONC1](conc1.md#verification) exercises reuse after all active read guards
  drain. Dynamic metadata allocation and cross-group reclamation remain open.
  Format 2's [simulated operations](format2-namespace.md#tests) publish trees
  of any height atomically, and [file
  writes](format2-mappings.md#crash-results) publish their data blocks with
  them. Format 2's [reclamation](format2-orphans.md#crash-results) frees long
  files in bounded transactions that go on after a restart. META2c.6 [crashed
  all of them](format2-crash.md) at each barrier in the simulator, and closed
  a gap in the reuse of freed blocks. The [opt-in mount](format2-mount.md#tests) of
  META2c.7 repeats this with kills and cuts in a recorded write log. The format is
  not frozen, so this gate stays open.
- [ ] Qualify durability and failure reporting on each supported backing
  stack. Include physical power interruption, delayed errors, mixed writes and
  repeated recovery. [HARDEN2](harden2.md#backing-errors) controls the
  surviving bytes in a test filesystem. [LINUX2](linux2.md#failure-matrix)
  adds one-shot faults at each phase, caller and shutdown sync failures and
  recovery predicted from the surviving bytes. No device has been tested. For
  format 2, a [restart model](format1-model.md) found three restart defects in
  the design before any code: a discarded transaction that can return, replay
  acting on blocks still in the device cache after a kernel crash, and mixed
  homes after a partial installation or an interrupted replay.
  [A1](format1.md#a1-review-follow-up), accepted on 2026-12-21, answers all
  three with a fence flush, an epoch (R2) and an install floor (F1) ([A1
  decisions](format1.md#a1-decisions)). An [extended
  model](format1-model.md#decided-rules-2026-12-21) found no defect of these
  rules without a fault. With one fault it found acknowledged history lost
  after journal damage, and lost tail writes that restore retired history or
  mix homes. The owner decided a
  [policy](format1.md#journal-damage-after-acknowledgement) and a mechanism on
  2026-12-25: mirrored tails, a tail repair and gap evidence. Two
  [models](q6-q7-outcome.md) and [simulator
  tests](format2-journal.md#journal-damage) found no silent loss beyond the
  newest acknowledged transaction for one damaged journal block between two
  completed recoveries. That newest transaction can still be lost, and faults
  beyond this scope carry no guarantee. No device was tested. Recovery memory
  against reads (Q8) is decided: retention, with a typed resource error and no
  fallback to rereading. Raw hybrid images at the expected cursor must be
  resolved before hybrid is enabled
  ([requirement](format1.md#raw-hybrid-images-at-the-expected-cursor)). The
  models are not evidence for any implementation.
> **Retired formats.** The formats before format 2 [left the source](kcore1.md#kcore1c1-format-2-alone) on 2026-12-30. Checked
> entries below that name v0 to v4, the older mount, its writeback mode or the PERF and READ1 experiments are history and qualify nothing of today. Gates that
> only those formats had are out of scope. All open gates below are about format 2.

- [x] Ship [read-only consistency diagnosis](fsck.md#verification) for
  single-group v1–v3 images.
- [x] Check [v4 group ownership](group1.md#verification) in read-only
  diagnosis, including the shared directory, local reservations, redo
  destinations and complete data partition in each group.
- [x] Demonstrate [repeatable opt-in offline repair](repair.md#verification)
  on disposable copies for one header, validated replay or a single
  catalog home certified by the current descriptor. Exercise interruptions
  in the simulator and before checkpoint on Linux image copies.
- [ ] Define the file data integrity policy. FSCK1 checks active redo payloads
  and FSCK2 compares replayed homes before checkpoint. In formats 1 to 4,
  checkpointed file contents have no persistent integrity guarantee.
  [FORMAT1](format1.md#file-data-integrity) defines the policy for format 2, and
  the owner accepted it on 2026-12-18 ([decisions](format1.md#decisions)): digests
  on by default once INTEGRITY1 passes, with an option to turn them off.
  [Amendment A1](format1.md#a1-review-follow-up), accepted on 2026-12-21, made
  them XXH64 and kept CRC32C for metadata, because CRC32C digests [fail for
  files that carry their own](format1.md#open-review-items). The checks detect
  accidental damage only. [INTEGRITY1](integrity1.md) tests them on every data
  path and measures them. Its [gates](integrity1.md#verdicts) are not all passed,
  so integrity is off by default. This gate stays open until the format freezes
  ([freeze conditions](format1.md#implementation-plan)).
- [ ] Ship file-data checksums. Verify detection on read, atomic
  publication with data and ownership, scrub, offline checks, CPU cost
  and space accounting against the [FORMAT1 guardrails](format1.md#performance-guardrails).
  [INTEGRITY1](integrity1.md) has evidence for detection, publication, the
  offline check and space for the experimental format, and costs from one virtual
  machine. One deterministic limit is missed, the registered timed trials did not
  run, and an online scrub does not exist.
  Report damage without inventing replacement data. A kernel driver must
  also keep pages stable during writeback and verify blocks before a folio
  is up to date ([kernel needs](format1.md#data-checksums-in-the-kernel)).

## Platform boundaries

**Requirement: a 64-bit target.** The core [refuses to
compile](../core/src/lib.rs) for others, by the [decision of
2026-12-26](format1.md#64-bit-targets-only). No result here holds for a 32-bit
system. A kernel module depends on `64BIT`.

- [ ] Before accepting untrusted images or beginning a kernel port, verify
  that the [HARDEN4 audit](harden4.md) still covers the resolved dependencies,
  features, FFI, lifetimes and cleanup paths. Revisit outstanding replies
  and cancellation under forced shutdown. Audit any new unsafe boundary,
  registered buffer or kernel resource before use. The current evidence
  covers the synchronous Linux image adapter and private test mappings.
- [ ] **A shortage of memory must not end the format 2 mount.** The FUSE library and
  the standard library still abort if they are refused memory: two buffers of 16 MiB
  for each group at the start, the signal stack of each thread, and small requests at any
  time. AstraFS reports an error for its own large requests. The owner accepts the rest
  [for the experimental mount only](format2-mount.md#admission-and-outcomes). To close
  this, change the library or receive requests in another way, and measure again.
- [ ] **A server must never unmount what is not its own.** The format 2 mount [knows its mounts by a source
  of their own](format2-mount.md#which-mount-is-ours) and leaves others alone. One thing is open. The kernel has no unmount under a condition. A mount that comes in the moment between the last look and the
    unmount goes too, and for an ordinary user a path can change while `fusermount3` follows it. The owner accepts this
    [for the experimental mount only](format2-mount.md#source-and-children), with mountpoints that nobody else changes. Changes
    of mounts during a start or an end stay unsupported.
  The mount of the older formats, which unmounted by path, is [gone](kcore1.md#kcore1c1-format-2-alone).

## Linux semantics and concurrency

- [ ] Persist POSIX metadata: owners, modes with file type, link counts,
  sizes, nanosecond access, modification, change and birth times, and
  inode generations. Support symlinks, FIFOs, sockets and device nodes.
  The experimental format 2 mount [does all
  of it](posix1.md) since AFS-POSIX1, with tests for restarts, crashes and
  refusals. The gate stays open: that format is not frozen and not
  supported for production, and other users do not reach the mount.
- [ ] Publish an fstests summary for each supported mount path with pass,
  fail and not-applicable results, the kernel, fstests revision and
  configuration. [FSTESTS1](fstests1.md) sets the FUSE baseline, with
  the likely cause of every result that did not pass. This gate stays
  open until each supported mount path has a current summary. Explain
  every not-applicable result. The experimental format 2 mount has [one
  too](posix1.md#fstests), with 137 of 801 tests passing.
- [ ] Validate the supported operation and permission model, including
  partial writes across commits, namespace persistence, error delivery,
  mount lifecycle and resource exhaustion. [LINUX2](linux2.md#durability-calls)
  traces error delivery for each durability call and both kinds of `ENOSPC`.
- [ ] Demonstrate consistent reads and copies under concurrent mapping,
  truncate, invalidation and memory pressure. Keep the [AFS-F01 regression](harden2.md#sparse-copy-correctness)
  in both cache modes whenever the seek policy changes. [HARDEN5](harden5.md)
  covers selected schedules and bounded pressure. [LINUX2](linux2.md#combined-sparse-schedule)
  combines them with a byte oracle across remount under a private memory
  limit. Sustained reclaim, arbitrary dirty ranges and real hole punching
  remain open.
- [ ] Verify publication and reclamation with parallel readers and writers,
  ordered locking, cancellation, stale completions, cross-group operations
  and bounded progress. [CONC1](conc1.md) covers parallel file reads,
  one serialized writer and bounded contention tests. [GROUP1](group1.md#publication-and-restart)
  tests isolated recovery and shared flush failures with one writer.
  [CONC2](conc2.md#verification) exercises independent writers, ordered
  reservations and ambiguous barriers on one Linux image. Atomic
  cross-group changes, mutation interruption, fairness and progress under
  prolonged stalls remain open. [Read cancellation](harden5.md#read-cancellation)
  releases a waiting client while the worker still drains.
- [x] Provide [unified image management](management.md#the-astrafs-command)
  with the same offline checks, explicit repair consent and exclusive
  mount ownership as the existing Linux executable.
- [x] Validate [private image helpers](management.md#the-linux-helpers)
  through util-linux. Check generated unit dependencies and systemd's
  refusal of regular files. [Barrier tests](crash-contract.md) distinguish
  actionable replay from ambiguous controls that require refusal.
- [ ] Verify [Linux helpers and removable media](management.md) under device
  admission, real boot checks, disconnects and full-file playback. Image
  tests alone cannot qualify a physical device.

## Performance qualification

- [x] Establish a [buffered guest baseline](perf1.md) for matched sync
  requests on the backing file, core API and mounted path. Compare against
  ext4, XFS, Btrfs and [CORE7 operation counts](pre-linux1-review.md#what-one-operation-costs-today).
  Keep [trial-level evidence](perf1.csv) with the measured source revision.
- [x] [Measure the five barriers](perf2.md) and test grouped publication
  and deferred drain in isolation against the original control. See the
  [fault matrix](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/perf2.rs) and [guest trials](perf2.csv).
- [x] Check [isolated queue failures](perf3.md#crash-and-concurrency-checks)
  across a group, an explicit sync and a trailing request in the simulator.
- [x] Collect [hosted Linux measurements](perf3.md#findings-on-hosted-linux)
  for cache-controlled reads and independently scheduled writes. The
  queue runs only in the example on one stream per v3 image.
- [x] Compare [isolated ready-only group commit](perf4.md) with single
  and fixed dispatch. Verify phase order, both completion channels and
  restart at each group size. [Blocked producers](perf4.md#fairness-before-admission)
  can still wait through hundreds of competing admissions.
- [x] Check [ordered registration and promotion](conc3.md#admission-order)
  in isolation with cancellation, deadlines, shutdown and an install
  failure. The admission bound starts at registration. Scheduling before
  the mutex and elapsed time under stalled I/O remain unbounded.
- [x] Measure [mounted read handoff](read1.md) with counters compiled out
  and in on a hosted VM. Cover layouts, one to eight clients and two
  active roots. Mounts keep the original dispatcher and worker count.
- [x] Compare the opt-in [deferred-admission candidate](read1.md#candidate-comparison)
  with the unchanged dispatcher in twelve balanced counters-off pairs on a
  hosted VM. It failed its registered guardrail and stays off by default.
- **Cancelled, 2026-12-30:** a repetition of READ1 on dedicated hardware. Its dispatcher and its candidate [are gone](kcore1.md#kcore1c1-format-2-alone).
- [ ] Qualify queued requests under contention, cancellation and delayed
  errors before changing acknowledgement timing on any mount.
- [ ] Compare [matched POSIX and separate library workloads](xfs-review.md#experiments-and-gates)
  against XFS on dedicated hardware. Preserve the single-client control.
- [ ] Qualify throughput, tail latency, contention and write amplification
  on representative storage. Include workloads larger than RAM, sustained
  concurrent writers, controlled caches and independent device telemetry.
  Repeat with counters off to bound measurement overhead.

## Mainline entry

These gates follow the kernel guide for [adding new filesystems](https://docs.kernel.org/filesystems/adding-new-filesystems.html),
added in Linux 7.2 and observed on 2026-12-17. None is met.

- [ ] Explain with measurements why FUSE is not enough. FUSEIOMAP1 and
  the [XFS review](xfs-review.md) supply the comparison.
- [ ] Use folios and iomap in the kernel driver, not buffer heads.
- [ ] Ship mkfs and fsck for the kernel's on-disk format.
- [ ] Report fstests pass, fail and not-applicable results for the kernel
  driver.
- [ ] Show that corrupted images cause no memory corruption, hang or crash
  in the kernel driver, with fuzzing and kernel debugging enabled.
- [ ] Add a `MAINTAINERS` entry, preferably with two or more maintainers.
- [ ] Develop in public on linux-fsdevel and keep a record of out-of-tree
  maintenance before submission.

A completed milestone establishes its documented scope only. Mark a gate
complete with links to the tested revision, environment, results and
remaining limitations.
