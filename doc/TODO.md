# AstraFS work checklist

Checked items are implemented and verified on this branch. They can still be
under review. Each check covers only its stated scope. Keep partial work
open and record the remaining part explicitly. Track broader release gates
in the [production readiness checklist](production-readiness.md).
See the [update rule](AI_AGENT_RULES.md#work-checklist).

**Entries that name v0 to v4, `astrafs-linux`, `inspect`, writeback mode, the older mount or the PERF1 to PERF4, CONC3 and READ1
examples are history.** Those formats [were retired](kcore1.md#kcore1c1-format-2-alone) on 2026-12-30. Checked entries stay for
review, and their links go to the last revision that has the code. Open entries that only made sense there are marked as cancelled, without a check.

## Milestone order after HARDEN5

Keep the [CORE7 operation counts](pre-linux1-review.md#what-one-operation-costs-today)
and [CORE9 publication traces](core9.md#verification) as regression references.
Review the [Linux boundary audit](harden4.md) whenever its assumptions change.

- [x] Run [AFS-PERF1](perf1.md) after the scoped correctness and concurrency
  checks pass. Include HARDEN4 command handoff and owned write request copies.
- [x] **AFS-PERF2** — [Measure all five barriers and first reads](perf2.md)
  on the original protocol. Verify [opt-in publication and grouping](perf2.md#controlled-experiments)
  under interrupted flushes, torn writes and repeated replay. Mounted
  operations and explicit syncs retain the existing guarantees.
- [x] **AFS-PERF3** — [Test an isolated bounded queue](perf3.md#queue-contract)
  with deadlines, cancellation, sync boundaries, shared errors and
  [post-acknowledgement drain faults](perf3.md#crash-and-concurrency-checks).
- [x] Compare [independent and grouped submissions](perf3.md#independent-write-submissions)
  in twelve paired trials per workload on hosted Linux. Keep grouping
  out of mounts. See [PERF4](perf4.md) for the separate timing and producer tests.
- [x] **AFS-TOOLS1** — Unify [image management](management.md) and
  preserve `astrafs-linux`. Keep device access and helper installation
  out of the image CLI.
- [x] **AFS-TOOLS2** — Stage [Linux helpers](management.md#the-linux-helpers)
  for private images. Keep repair explicit and boot checking disabled.
- [x] **AFS-PERF4** — Measure [ready-only grouping](perf4.md) and
  [producer delays](perf4.md#fairness-before-admission) on hosted Linux.
  Keep the experiment isolated.
- [x] **AFS-CONC3** — Verify [ordered capacity admission](conc3.md#admission-order)
  and [burst grouping](conc3.md#hosted-linux-results) for the isolated
  queue. Exclude mounted writes and wall-clock progress guarantees.

The [production roadmap](roadmap.md#production-roadmap) gives the order and
evidence for each milestone. [READ1](read1.md#decision) has hosted results and
[LINUX2](linux2.md) is complete. [FSTESTS1](fstests1.md) set the fstests
baseline. META2a's [provisional codecs](format2-codecs.md) are merged. The
owner confirmed their three [codec rules](format2-codecs.md#confirmed-rules)
on 2026-12-22. META2b's [formatter and journal 5](format2-journal.md) are
merged and run in the simulator. The owner confirmed their ring overlap and
summary read rules on the same day. META2c.1 adds [tree traversal and group
allocation](format2-trees.md) in the simulator, and META2c.2 adds [inode and
directory trees](format2-namespace.md). META2c.3, META2c.4 and META2c.5 add
[files](format2-mappings.md), [orphans](format2-orphans.md) and an [offline
checker](format2-fsck.md). META2c.6 [crashed them](format2-crash.md) in every
mode, and META2c.7 adds an [opt-in Linux mount](format2-mount.md), with
[corrections](format2-mount.md#corrections-after-the-merge) in FIX1 and FIX2. The owner
accepted the [checksum coverage correction](format1.md#checksum-coverage) and
[amendment A1](format1.md#a1-review-follow-up) on 2026-12-21, with R2 and F1
([A1 decisions](format1.md#a1-decisions)). Q6 and Q7 were
[decided](q6-q7-outcome.md) on 2026-12-25 and are implemented in the
simulator. The format freeze still waits for the conditions under
**AFS-FORMAT1 format frozen**. Dedicated read qualification, dispatcher
tuning, MEDIA1 and MEDIA2 are [deferred](roadmap.md#deferred-work).

## Mainline track

The [roadmap](roadmap.md#mainline-track) gives the order and context.

- [x] **AFS-FSTESTS1** — Run fstests on the current FUSE mount. Publish
  each test as pass, fail or not applicable with the kernel, fstests
  revision and configuration. The [baseline](fstests1.md) covers the 801
  generic tests in the `auto` group: 80 pass, 57 fail, 660 not run and
  4 timeouts. [Each row](fstests1.csv) gives the likely cause, its
  milestone and the ext4 control result. The [harness](../platform/linux/fstests/run.sh)
  formats fresh images per test and checks both with `fsck.astrafs -n`
  afterwards. Verifies a reproducible baseline, the reason for each
  exclusion, the daemon's exit after every test and offline checks of
  every image. No daemon crashed and no image was damaged, so no bug from
  this run blocks the FORMAT1 implementation. Excludes fixes and new
  features, fstests' other groups, writeback mode, grouped layouts,
  a kernel driver and real hardware.
- [x] **AFS-FORMAT1 specification** — Specify [format 2](format1.md) and
  record the owner's [decisions](format1.md#decisions) of 2026-12-18. The
  specification covers layouts, limits, transactions, both commit orders
  including [data-check commits](format1.md#data-check-commits), integrity,
  POSIX attributes, migration, verification and
  [pre-registered guardrails](format1.md#performance-guardrails). Verifies
  that each decision records its choice, date and rejected options, and
  that every relative link resolves. Excludes code, tests, on-disk changes
  and measurements.
- [x] **AFS-FORMAT1 checksum coverage correction** — Propose one
  [coverage table](format1.md#checksum-coverage) for format 2. Kind-1
  journal entries and chains store checksums over `[0, 4092)`, inode leaves
  mask their record CRC fields, and kind-2 images keep all 4,096 bytes. The
  [reference vectors](format1-crc.md) reproduce the constant whole-block
  residue and give 12 fixture blocks and 13 negative cases. Three CRC32C
  implementations, one of them the core's routine, agreed on all 65
  values. Verifies the arithmetic only. Excludes owner acceptance, codecs,
  replay, FSCK, crash testing and any code change.
- [x] **AFS-FORMAT1 review follow-up proposal** — Apply the owner's
  direction on Q1 to Q3 as [amendment A1](format1.md#a1-review-follow-up),
  awaiting acceptance. Q1 keeps [D13](format1.md#d13-checksum-coverage) for
  metadata and chains, with the residue statement limited to C1 and C2
  blocks and a [valid generation-2 pair](format1-crc.md#fixtures). Q2
  replaces the data digest with XXH64: 8 bytes per block, algorithm 2 and
  incompat bit 5, kind-2 images only with a verified digest, and recomputed
  [layout limits](format1.md#file-mappings). Q3 refuses a
  [chain conflict](format1.md#predecessor-chain). Replay gains a first
  flush, durable [retirement](format1.md#discarded-history) and
  [install evidence](format1.md#install-evidence). Three XXH64
  implementations agreed on 17 [vectors](format1-crc.md#xxh64-data-digests),
  and three CRC32C implementations on the generation-2 pair. A
  [restart model](format1-model.md) checked both restart cases, interrupted
  replay and chain conflicts. Verifies arithmetic and a bounded abstract
  model only. Excludes owner acceptance, the Q4 to Q6 choices, codecs,
  replay, FSCK, crash tests, measurements and any code or dependency
  change.
- [x] **AFS-FORMAT1 coverage and A1 review** — The owner accepts, changes
  or rejects [D13](format1.md#d13-checksum-coverage) and
  [A1](format1.md#a1-review-follow-up), and decides the
  [open items](format1.md#open-review-items): Q4, retirement by zeroing or
  by an epoch; Q5, the install evidence mechanism; Q6, whether journal
  damage after acknowledgement blocks the freeze. Q4 and Q5 can change the
  tail and descriptor layouts. META2a starts after this review.
  Recorded 2026-12-21 in [A1 decisions](format1.md#a1-decisions): D13 and
  A1 accepted with clarifications, with C8 offsets relative to the item
  payload; a current-epoch chain conflict refuses with zero writes and
  flushes; R2 and F1 chosen, with F2 unevaluated; Q6 blocks the freeze,
  with its policy decided and its mechanism open. The specification gives
  the [tail layout and selection](format1.md#tail-record), the
  [two recovery phases](format1.md#commit-and-selection) and their
  [crash classification](format1.md#crash-classification), and lists the
  [superseded clauses](format1.md#a1-decisions). Eleven
  [tail vectors](format1-crc.md#epoch-and-install-floor-vectors) agreed
  across three CRC32C implementations. The
  [extended model](format1-model.md#decided-rules-2026-12-21) found no
  resurrection, mixed homes or refusal without a fault, and its restart
  traces passed. The [mapping figures](format1.md#mapping-query) were
  recalculated. Verifies decisions, arithmetic and a bounded abstract
  model only. Excludes the Q6 mechanism, the tail-fallback policy, codecs,
  replay, FSCK, crash tests, measurements and any code change.
- [x] **AFS-FORMAT1 PR #40 review corrections** — Make the install floor
  authoritative through one [decision table](format1.md#decision-for-a-transaction),
  and reject [non-adjacent tail pairs](format1.md#adjacent-publications),
  including a discard tail followed by a recovery tail that skips F1.
  Correct the [failed-flush oracle](format1.md#commit-and-selection):
  the same bytes give the same classification, and reopen reclassifies the
  bytes it finds. Bound memory and reads across both
  [recovery phases](format1.md#recovery-bounds), keeping every approved
  limit. Qualify the [hybrid and chain-conflict claims](format1.md#raw-hybrid-images-at-the-expected-cursor)
  and the fault scope. A [model rerun](format1-model.md#pr-40-review-corrections)
  with the strict pair rule (V4), 24 decision traces, two failed-flush
  traces, a ring-wrap test and the I/O arithmetic back it. Verifies a
  bounded abstract model and arithmetic only. Excludes any protocol, code,
  CI or dependency change and the Q6 and Q7 decisions.
- [x] **AFS-FORMAT1 Q8 recovery memory against reads** — Decided
  2026-12-21 by the owner: writable recovery [retains](format1.md#recovery-bounds)
  the exact validated images of the accepted prefix through the fence and
  until installation no longer needs them, one group at a time. Resources
  are reserved fallibly before the fence. An insufficient budget is a typed
  resource error with zero writes and flushes, and there is no fallback to
  rereading. The read and pin limits, `J * N` and the guardrails are
  unchanged. Verified by arithmetic only: the J=512 example counts 503 ring
  reads for retention and at least 752 for rereading, and total working
  memory is bounded ([bounds](format1.md#recovery-bounds)). Excludes any
  implementation. Q6, Q7, hybrid eligibility and the freeze stay open.
- [ ] **AFS-FORMAT1 raw hybrid images at the cursor** — Before hybrid is
  enabled, either exclude raw kind-2 images from positions the cursor can
  reach, or show that no descriptor row can be reached by file content
  ([open requirement](format1.md#raw-hybrid-images-at-the-expected-cursor)).
  Part of Q6 and Q7.
- [x] **AFS-FORMAT1 Q6 and Q7 evaluation** — Delivered in the
  [Q6 and Q7 decision paper](q6-q7-decision.md), 2026-12-21. It states the
  [contract](q6-q7-decision.md#1-contract), the
  [paired histories](q6-q7-decision.md#2-ambiguity) that no rule over the
  surviving bytes can tell apart, the candidates and the rejected ones
  ([candidates](q6-q7-decision.md#3-candidates)), a Q7 policy for each,
  bounded-model [evidence](q6-q7-decision.md#4-evidence), the
  [pricing](q6-q7-decision.md#5-pricing) against the deterministic limits,
  and the [result](q6-q7-decision.md#recommendation). **No tested
  candidate meets the accepted policy** when faults fall in two restart
  intervals with the first recovery cut before it writes. A ranking exists
  only under a weaker, conditional guarantee the owner has not adopted, and
  no candidate meets every deterministic limit. Verifies a bounded abstract model and arithmetic only. Excludes
  the owner's choice, codecs, replay, FSCK, crash tests, measurements and
  any code, CI, dependency or threshold change.
- [x] **AFS-FORMAT1 Q6 feasibility across interrupted recoveries** —
  Delivered in the [feasibility note](q6-feasibility.md), 2026-12-21. It
  defines the histories the accepted policy admits, runs small deterministic
  traces (two and three copies, a refusal rule, subsets of lost blocks,
  identical rewrites, a completed recovery, a reachable Q7 tail history),
  states the premises of the finite-reversion argument, separates three
  alternative bounds on damage, and prices simple replication. It is not a
  lower bound for every mechanism. Verifies a scratch
  trace engine and arithmetic only. Excludes any mechanism choice, codec,
  code, CI, dependency or threshold change and any policy change.
- [x] **AFS-FORMAT1 Q6 mechanism and tail fallback (owner decision)** —
  Decided 2026-12-25: gap evidence, mirrored tails and a tail repair, under a
  fault scope of one block between two completed recoveries
  ([decision and evidence](q6-q7-outcome.md)). The newest acknowledged
  transaction keeps an [accepted window](q6-q7-outcome.md#policy). Verified
  before the code changed with the owner's model and with an
  [independent model](../platform/simulator/tests/format2_restart_model.rs)
  that adds `DATA_CHECK`, variable lengths, wrap and kernel crashes. Both show
  that each part is necessary, and no violation or false refusal with all
  three. Verifies a bounded abstract model only.
- [x] **AFS-FORMAT1 Q6 and Q7 implementation** — Write the decided mechanism
  into the [specification](format1.md#gap-evidence), the
  [layout](../core/src/format2/layout.rs), the
  [tail](../core/src/format2/journal/tail.rs) and descriptor codecs,
  [`mkfs`](../core/src/format2/mkfs.rs), the
  [scan](../core/src/format2/journal/scan.rs), the
  [recovery](../core/src/format2/journal/recover.rs), the checkpoint, the fuzz
  targets and the [vectors](../tools/format2_vectors.py). The
  [simulator tests](../platform/simulator/tests/format2/limits.rs) run each
  counterexample of the search on the real code: lost and garbage tails,
  descriptors and images, cuts at the new barriers and repeated recovery. Each
  part removed alone [fails a test](format2-journal.md#journal-damage). Verifies
  the simulator only. The loss of the newest acknowledged transaction inside
  the accepted window stays, and faults outside the scope carry no guarantee.
- [x] Owner approval of items 1 to 4 of the META2c.4
  [decisions](format2-orphans.md#for-the-owner-to-decide), given on 2026-12-25.
  Item 5, `linkat` for `O_TMPFILE`, was decided later that day, as below.
- [x] Owner decisions of 2026-12-25 on the idle checkpoint, `linkat` for
  `O_TMPFILE`, the Linux error for `Chunk` and the freeze,
  [recorded](format1.md#decisions-of-2026-12-25). This records them only. Their
  implementation has open entries below.
- [ ] **AFS-FORMAT1 format frozen** — Q6 and Q7 are [decided](q6-q7-outcome.md)
  and implemented, so two of the
  [freeze conditions](format1.md#implementation-plan) hold. The owner
  [decided](format1.md#decisions-of-2026-12-25) that the freeze comes no earlier
  than META2c.6, META2c.7 and a tested POSIX1. All three have their tests now. What still
  blocks it:
  - the first condition, evidence for the layout: META2a's codecs and vectors,
    including the [tail
    vectors](format1-crc.md#epoch-and-install-floor-vectors), cover single
    blocks, and META2c.5's [golden images](format2-fsck.md#golden-images)
    whole volumes. META2c.6 [crashed real metadata
    operations](format2-crash.md) with the new tails. The [opt-in
    mount](format2-mount.md) of META2c.7 uses the format;
  - the owner's review of [POSIX1](posix1.md): owners, modes, times and all file types are
    implemented and tested on the opt-in mount, without a change of the layout. The rule for
    [roots of older images](posix1.md#roots-and-older-images) is decided;
  - the owner's decision to freeze, after these.

  Xattrs, quotas (POSIX2) and [hybrid
  images](format1.md#raw-hybrid-images-at-the-expected-cursor) block nothing.
  They may change behind their feature bits until their first use. Hybrid
  images have [no bit yet](format1.md#decisions-of-2026-12-25). The refusal in
  trees of 8 levels stays, and `Chunk` is `EIO`.
- [ ] **AFS-KCORE1** — Make the core usable inside a kernel module.
  Support format 2 only, use fallible allocation everywhere, bound stack
  use and keep input paths free of panics. Settle the
  [kernel needs for data digests](format1.md#data-checksums-in-the-kernel):
  stable pages during writeback, so that a store cannot change a block
  between digest and device write, and verification before a folio is
  marked up to date. Verifies a build with the kernel's Rust toolchain,
  the fuzz corpus on hostile images and a design for both digest needs.
  Excludes the module and VFS glue. The [record](kcore1.md) has the order of
  the steps and what ends each one.
  - [x] KCORE1a: an exact lookup in a committed tree [returns to its host for each
    read](kcore1.md#the-contract-of-a-waiting-lookup) ([core](../core/src/format2/tree/resume.rs),
    [driver](../platform/simulator/src/delayed.rs), [tests](../platform/simulator/tests/format2_resume.rs)).
    Verifies the same results, claims, errors and device calls as the unchanged
    core for four trees of up to eight levels, late and foreign completions,
    cancellation, commits, checkpoints and recoveries while a read waits.
    Excludes plans, scans, writes and any kernel code.
  - [x] KCORE1a: [stacks in bytes](kcore1.md#stack) for lookups, commits, checkpoints,
    recovery and names, with ceilings, and a [map of the large
    memory](kcore1.md#who-owns-which-memory). Measured paths, no proved bounds.
  - [x] KCORE1a: a [compile-only probe](kcore1.md#a-compile-only-probe-with-kernel-flags) of the core with the
    flags of a configured Linux 7.4-rc7. It needs edition 2024. Nothing was linked or loaded.
    Its sums of frames are partial and no bounds.
  - [x] KCORE1a, [corrections](kcore1.md#corrections-after-the-reviews): a lookup asks the device for its health
    at each step ([tests](../platform/simulator/tests/format2_resume/health.rs)), the random schedules run real
    checkpoints while lookups wait ([test](../platform/simulator/tests/format2_resume/schedule.rs)), and the stack
    probe resolves calls by instruction and in any order of the code, with [tests of its own](../tools/kcore1_probe/test_run.py) in CI.
    Excludes any use of the probe's sums as a limit.
  - [x] KCORE1a: owner [decisions](kcore1.md#decisions-of-2026-12-30) on numbering, edition and provisional stack limits.
  - [x] KCORE1b: [a commit without lists](kcore1.md#kcore1b-a-commit-without-lists). One byte for each image in a page of the
    caller takes the place of two arrays of 4,000 bytes, and a heapsort that of the recursive sort
    ([core](../core/src/format2/journal/images.rs), [tests](../platform/simulator/tests/format2_commits.rs)).
    Verifies commits of 250 images and of 200 and 256 data blocks in 1,782 bytes of stack, and with
    [extents in the inode leaf](../platform/simulator/tests/format2_resume/inline.rs) in 1,971, down from 9,792, with
    the operations, bytes, errors and crash results of the code before. Excludes proved bounds, other
    architectures' release stacks and any kernel run.
  - [ ] Define what happens when the [counter](kcore1.md#decisions-of-2026-12-30) of lookups and instances runs out.
    It wraps now. Until then uniqueness is an assumption.
  - [x] **AFS-KCORE1c.1**: [format 2 alone](kcore1.md#kcore1c1-format-2-alone). The engine of header versions 0 and 1, journals 1 to 4 and
    catalogs 1 to 4 left the [core](../core/src/lib.rs), the simulator, the Linux commands and mount, fuzzing and CI, with `flush_for`. Every other version
    is [refused by the header selector](../core/tests/format2/versions.rs), and [each command](../platform/linux/tests/images/refusals.rs) and
    [the mount](../platform/linux/tests/format2_mount/refusals.rs) refuse it without a change. The [comparison with v3](format2-mount.md#the-reference-v3) needs a pinned
    external build, and its script [takes an empty directory](../platform/linux/tests/matched_order/work.rs) for itself. Verifies equal images, reports, exit codes, writes and flushes for format 2
    against the last revision before it, with two header reads fewer for each mount, and the shared
    properties that only old suites had. Excludes a build with the kernel's flags, a format freeze, timed gates and any device.
  - [x] **AFS-KCORE1c.2**: [the kernel's flags](kcore1.md#kcore1c2-the-kernels-flags). The core of format 2 alone and all seven entries of the
    [probe](../tools/kcore1_probe/probe.rs) compile with edition 2024 and the command of a configured x86-64 Linux 7.4-rc7, against its own `core`. The kernel's edition stays.
    The [script](../tools/kcore1_probe/run.py) fails without a report for each entry, after a failed tool or compile, and with old
    output, and its [tests](../tools/kcore1_probe/test_run.py) run in CI without a Linux tree. Verifies real objects, equal in two
    clean runs, and the same partial sums as KCORE1b. Excludes `-Dwarnings`, `objtool`, a link, a module, other
    architectures with a kernel's flags, and any bound on the stack.
  - [x] **AFS-KCORE1d**: [paths and names in little stack](kcore1.md#kcore1d-paths-and-names-in-little-stack). Walks fill the paths of the caller's
    [working memory](../core/src/format2/mutate.rs) in place, operations keep their records beside them, and the search for the source of a
    failed check begins after the walk has ended. A host can supply the pages. Every operation on names takes at most 4,032 bytes in a release build, down
    from 17,379, with [a limit of 4,096](../platform/simulator/tests/format2_names/stacks.rs), and lookups, names, attributes and symlinks have partial sums of at most 3,856 with a
    kernel's flags, or 4,048 in [pages of the host](../tools/kcore1_probe/supplied.rs), without a frame above 1,424 or a cycle ([second probe](../tools/kcore1_probe/namespace.rs)). Verifies [the same](../platform/simulator/tests/format2_names/before.rs) results, errors, reads, writes and
    flushes as the code before, [the same transactions](kcore1.md#corrections-to-1d) after a restart, second attempts after failed reads, and [reused](../core/src/format2/mutate/tests.rs) and [supplied](../platform/simulator/tests/format2_names/memory.rs) memory. Excludes proved bounds, a claim about speed, the frames of file operations, recovery and reclamation, other
    architectures' stacks, and any kernel run.
  - [ ] Before KERNEL1: document the public items of the core, 800 warnings with the kernel's flags, and look at 19 unreachable `pub`, or keep
    `-Dwarnings` [off](kcore1.md#the-build).
  - [x] KCORE1d: a working memory can [go from a volume without digests to one with them](../platform/simulator/tests/format2_files/modes.rs). A long item that it
    still had made a later change panic, also before KCORE1d. Verifies four slots, lengths around 64 blocks, both commit orders and both kinds of memory. No mount could get there.
  - [ ] **AFS-KCORE1e.1**: less stack for recovery and reclamation, and a failure at every
    reservation. Show that bad input cannot panic: 9 [panicking symbols](kcore1.md#what-the-objects-show) are still referenced.
  - [ ] **AFS-KCORE1e.2**, before 1f: less stack for [file operations](kcore1.md#what-comes-next): writes, preallocation, zeroing, punching, truncation, and
    their failures. They take 7,443 bytes, and 7,542 at the last measurement.
  - [ ] 1f: seeks, scans, summaries and bitmaps that return for each read.
  - [ ] 1g: preparation of a change that can wait.
  - [ ] 1h: ordered writes and flushes with phases. Repeat the crash suites before
    a writer switches.
  - [ ] 1i: the same for checkpoint and recovery.
  - [ ] 1j: a [design for data digests](kcore1.md#data-digests-against-the-kernel-source). The first check
    against 7.4-rc7 is there. Pinned pages, direct reads, partial block
    writes and the time until a commit are open.
  - [ ] Meet the [provisional limits](kcore1.md#decisions-of-2026-12-30): 4,096 bytes for each call chain, 2,048 for a frame
    and 640 for a waiting lookup. Files, orphans and recovery are above the first. They are KCORE1e.1 and KCORE1e.2. Names and lookups [meet them](kcore1.md#results-1) as far as measured.
  - [ ] Measure the stack that callers and reclaim paths in the selected kernel leave, and set the limits again.
  - [x] Stop growth: CI fails if a release build on x86-64 takes more than [today's
    values](format2-fsck.md#stack-ceilings). This reduces nothing.
- **Cancelled, 2026-12-30:** stage 6 of FORMAT1, `astrafs migrate` with its compare mode, `format2_migrate`, the release in which old images stay
  writable, and the read-only period ([decision](format1.md#o6-legacy-cutover)). No other stage waits for it.
- [ ] **AFS-FUSEIOMAP1** — Serve format-2 mappings through fuse-iomap
  where the kernel offers it. Compare it with classic FUSE. Verifies the
  data path, mapping invalidation and the [integrity gap](format1.md#risks),
  and measures why FUSE is not enough. Excludes a default while
  fuse-iomap is outside mainline.
- [ ] **AFS-RFC1** — Post an RFC to linux-fsdevel with the format,
  fstests results, corruption evidence, the FUSE comparison and a
  maintainer plan. Ask about C VFS glue over the Rust core. Verifies
  public review and recorded feedback. Excludes a merge request.
- [ ] **AFS-KERNEL1** — Build an out-of-tree module with folios and
  iomap, mkfs and fsck. Run fstests and a corrupted-image campaign with
  kernel debugging enabled. Verifies the kernel guide's technical bar
  with published results. Excludes mainline submission.
  - [ ] Put `depends on 64BIT` into its Kconfig entry, by the [decision of
    2026-12-26](format1.md#64-bit-targets-only).
- [ ] **AFS-UPSTREAM1** — Submit for mainline once the kernel guide's
  entry conditions hold, including a `MAINTAINERS` entry and sustained
  public development. Verifies the submission and its review record.
  Excludes any promise of acceptance.

## Foundation and metadata

- [x] Support 64-bit targets only, by the [owner's decision of
  2026-12-26](format1.md#64-bit-targets-only). A [check in the
  core](../core/src/lib.rs) stops any other build. The 32-bit stack ceilings are
  gone. The disk format, checked conversions and tests above 4 GiB stay.
- [x] **AFS-CORE1** — Build the portable Rust core, 4 KiB block interface,
  [v0 headers](v0.md), CRC32C, guarded format and read-only probe. Exercise
  power cuts, I/O errors and torn writes in the [simulator](../platform/simulator).
- [x] **AFS-POLICY1** — Adopt the dual license, canonical source header and
  [agent rules](AI_AGENT_RULES.md). Check headers and package licenses in CI.
- [x] **AFS-CORE2** — Implement the [in-memory extent allocator](allocator.md).
  Protect both superblocks and compare free-space operations with a bitmap.
- [x] **AFS-CORE3** — Build the [in-memory B+ tree](btree.md) for ordered
  metadata and [check read-only address and size queries](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/tests/btree.rs)
  against CORE2.
- **Cancelled, 2026-12-30, with the [older formats](kcore1.md#kcore1c1-format-2-alone). Not done:** Replace linear free-space searches and extent-table shifts with coordinated
  address and size indexes. Preserve alignment, accounting, coalescing and
  failure semantics. Compare actual allocation decisions with CORE2.
- [ ] Track allocation ownership and reuse generations. Reject stale releases
  and releases from the wrong owner or volume. FORMAT1 specifies
  [allocation generations](format1.md#file-mappings).
- [x] Reserve journal and metadata blocks in a fresh group. Encode a compact
  [catalog](journal.md#metadata-catalog) with the allocation map and verify
  its bytes after a committed update.
- [x] Reopen the [compact catalog](recovery.md) using its verified allocation
  map without inferring free space from geometry.
- [x] **AFS-CORE8** — Add an opt-in [durable root and up to four
  checksummed pages](core8.md). Verify full-snapshot publication, bounded
  recovery, stale page reuse and [commit and replay cuts](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged.rs).
  Keep version 1 readable and writable.
- [x] **AFS-CORE9** — Add [incremental publication](core9.md) in opt-in
  version 3. Bind the journal sequence to a root generation and exact
  page set. Preserve unchanged pages and omit the catalog on data-only
  writes. Verify [commit and replay cuts](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/incremental.rs)
  and [failed syncs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/backing.rs) for
  one exclusive session. Versions 1 and 2 retain full snapshots.
- [x] **AFS-GROUP1** — Add [opt-in fixed storage groups](group1.md) with
  stable identities, disjoint ranges, separate free maps, journals and
  namespace roots. Preserve v1–v3. Check ownership across the whole image
  in FSCK. Verify [recovery, isolation and shared flush failures](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/groups.rs)
  and [Linux selection](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/images/groups.rs). Specify
  [future integrity metadata](group1.md#file-data-integrity-remains-open).
  Each mount selects one root. This milestone exercised one writer at a time.
- [ ] **AFS-META1** — Define [dynamic metadata](roadmap.md#integrity-and-metadata),
  durable roots, page ownership, reachability, integrity records, transaction
  budgets, migration and safe reclamation. [FORMAT1](format1.md) gives
  this definition, and the owner recorded its [decisions](format1.md#decisions)
  on 2026-12-18 and 2026-12-21. Check it when the format freezes under the
  [freeze conditions](format1.md#implementation-plan).
- [ ] **AFS-META2** — Implement growth past fixed catalog reservations.
  Exercise exhaustion, interrupted publication, page reuse, compatibility
  and bounded recovery. Cross-group allocation stays separate. Follow
  [FORMAT1 stages 1–3](format1.md#implementation-plan).
- [x] META2a encodes the [coverage fixtures](format1-crc.md#fixtures) with
  the real [codecs](../core/src/format2.rs), asserts every value and decodes
  each [negative case](format1-crc.md#negative-cases) to its required
  outcome ([fixture tests](../core/tests/format2/fixtures.rs)). It also
  encodes the [XXH64 vectors](format1-crc.md#xxh64-data-digests), the
  generation-2 pair and the
  [tail vectors](format1-crc.md#epoch-and-install-floor-vectors), and keeps
  the CRC32C digest values as regression controls. The
  [codec notes](format2-codecs.md) map each structure to its tests. They
  verify the header and layout, every block body, journal 5 tails,
  descriptors, pair outcomes, the successor classification, C1 to C8 and
  the kind-2 binding in isolation, with 11 goldens for structures without
  fixtures. An [independent checker](../tools/format2_vectors.py) rebuilds
  35 blocks and 36 further cases outside the Rust dependency graph, and nine
  [fuzz targets](format2-codecs.md#fuzzing) run in CI. The existing probe
  still [refuses version 2](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/tests/format2/legacy.rs). These codecs
  are provisional until the format freezes. They exclude `mkfs`, replay,
  commits, checkpoints, tree traversal, FSCK, migration, hybrid enablement
  and performance, and establish no crash safety or durability.
- [x] Implement the rules for the summary block's envelope
  count (S1), the clean flag (T1) and a sealed descriptor with an invalid
  body (META2a D1), and make each typed decoder enforce its own type, placement
  and owner rules ([rule tests](../core/tests/format2/rules.rs),
  [decoder tests](../core/tests/format2/decoders.rs)). The tests also cover
  install floors near `2^64 - 1` and the precedence of kind-2 failures.
- [x] Owner confirmation of S1, T1 and META2a D1, given on 2026-12-22 for the
  provisional codecs ([record](format1.md#open-review-items),
  [confirmed rules](format2-codecs.md#confirmed-rules)). With it, CLEAN
  requires floor 0 and `c > 1`
  ([rule tests](../core/tests/format2/rules.rs)), and the history from format
  recovers a transaction whose images carry its own generation
  ([journal tests](../core/tests/format2/journal.rs)).
- [x] META2b implements format 2 [`mkfs`](../core/src/format2/mkfs.rs) and
  the [journal 5 engine](../core/src/format2/journal.rs) on the
  block-device abstraction: the ring writer in both orders, the checkpoint,
  the shared read-only classifier and phase 2. The
  [record](format2-journal.md) maps each requirement to its
  [test](../platform/simulator/tests/format2.rs). It verifies the crash
  matrix for nine operation classes with repeated interruption, the
  decision table, the A1 restart cases and the
  [restart rules of 2026-12-21](format1-model.md#decided-rules-2026-12-21),
  the recovery bounds and documented faults, all in bounded simulator runs.
  The metadata images are fixture-supplied. It excludes tree algorithms,
  FSCK, a mount, hybrid images and timing.
- [x] Run the four Q6 cases and the Q7 tail-fallback test on the real
  engine as known limits. Three Q6 cases lost acknowledged transactions, one
  refused, and the Q7 test brought discarded history back. The
  [decision of 2026-12-25](format2-journal.md#journal-damage) changed all five.
- [x] Correct the four defects of the first PR #44 review: read-only
  features and a shared failure at the entry of recovery, root times before
  any `mkfs` I/O, the ring overlap before any charge, and summary work
  driven by the installed bitmap blocks
  ([before and after](format2-journal.md#findings-for-review)).
- [x] Hold every legal ring with one
  [reservation](format2-journal.md#fixed-reservation) inside the Q8 limit,
  chosen from the ring length alone. Verify it with
  [measured capacities and the mixed ring](../platform/simulator/tests/format2/reservation.rs)
  of 507 images and 510 damage reports. Allocator overhead stays unmeasured.
- [x] Decide the [summary page](../core/src/format2/journal/install.rs) of an
  installed bitmap block in 64 bits, so that a distant one cannot alias an
  entry on a 32-bit target. Verify it with a pure test.
- [x] Review the proposed
  [ring overlap rule](format1.md#descriptor-past-the-free-ring) and the
  proposed [summary read count](format1.md#recovery-bounds). The second
  PR #44 review accepts both.
- [x] Owner confirmation of both rules, given on 2026-12-22 for provisional
  format 2 as reviewed at `6ebd213`
  ([record](format2-journal.md#findings-for-review)). The dropped floor
  record was settled with Q7 on 2026-12-25.
- [x] Commit a golden image of a whole format 2 volume with its expected
  check output. There are [ten](format2-fsck.md#golden-images).
- [x] **AFS-META2c.1** — Add a [coherent view](../core/src/format2/view.rs)
  of one group, [on-demand traversal](../core/src/format2/tree.rs) of the
  inode, orphan, directory and mapping trees, and a
  [transaction-local allocator](../core/src/format2/alloc.rs) that commits
  through journal 5. The [record](format2-trees.md) maps each requirement to
  its [test](../platform/simulator/tests/format2_trees.rs). It verifies that
  a root change is visible after its commit, before the checkpoint and after
  recovery from the device alone, that readers use committed pins before
  homes, and that wrong summaries decide neither a promise nor a refusal. All results
  are bounded simulator runs. It excludes every namespace and file
  operation, FSCK, a mount and timing.
- [x] Add the [`format2_tree_walk`](../fuzz/fuzz_targets/format2_tree_walk.rs)
  fuzz target for lookups, seeks and scans, and run it in CI.
- [x] Extend [`format2_tree_walk`](../fuzz/fuzz_targets/format2_tree_walk.rs)
  to names, listings and parent walks with META2c.2.
- [x] Close the four findings of the first PR #46 review: promises rest on
  [counted bits](format2-trees.md#allocation), claims belong to
  [their view](../platform/simulator/tests/format2_trees/claims.rs), cut
  searches [go on](../platform/simulator/tests/format2_trees/search.rs) where
  they stopped, and damage that only a plan has staged does not stop the
  group.
- [x] Close the three findings of the second PR #46 review: the
  [source of a failed check](format2-trees.md#source-of-a-failed-check) is
  looked up in the committed tree instead of guessed from the error
  ([tests](../platform/simulator/tests/format2_trees/source.rs)), and a plan
  that ends without a run leaves the searches of other plans alone.
- [x] Close the finding of the third PR #46 review: a claim on a free block
  finds its [committed owner](format2-trees.md#source-of-a-failed-check) also
  after a plan has moved separators or split extents
  ([tests](../platform/simulator/tests/format2_trees/source.rs)).
- [x] Close the finding of the fourth PR #46 review: the search for the
  extent before a key crosses [gaps between separators](format2-trees.md#source-of-a-failed-check)
  at any number of levels
  ([tests](../platform/simulator/tests/format2_trees/floor.rs)).
- [x] Owner decision on summary repair, given on 2026-12-22: online checking
  is read-only ([rule](format2-trees.md#summary-damage)).
- [x] META2c.5: [repair summary entries](format2-fsck.md#summary-repair) of
  untouched bitmap blocks offline, with a preview by default and an explicit
  apply. [Tested](../platform/simulator/tests/format2_fsck/summaries.rs) with
  a stop at every step and torn writes.
- [ ] Tune the [shares of the reserve](format2-trees.md#allocation) with the
  needs that META2c.2 to META2c.4 measure. META2c.2
  [measured](format2-namespace.md#reserve) names and trees, META2c.4
  [orphans and reclamation](format2-orphans.md#near-full-groups). The shares are
  unchanged and accepted provisionally.
- [x] **AFS-META2c.2** — Add [tree changes](../core/src/format2/mutate.rs) with
  splits, merges and root changes, [names](../core/src/format2/names.rs) with
  buckets, cookies and parent walks, and the
  [operations](../core/src/format2/namespace.rs) create, mkdir, link, unlink,
  rmdir and rename inside one group. The [record](format2-namespace.md#tests)
  maps each requirement to its
  [test](../platform/simulator/tests/format2_names.rs). It verifies that inode
  and directory roots split in one transaction, that a directory moves
  atomically, more than 1,024 live files against a model, and recovery from
  the device alone after power loss and device errors in representative
  operations. It excludes file data, open files without a name, FSCK, a mount,
  operations across groups and timing.
- [x] Owner decisions on META2c.2, given on 2026-12-22: a deletion frees at
  most [`max(1, 2h - 2)`](format1.md#budgets) blocks, the shares of the
  reserve hold provisionally, and three
  [policies](format2-namespace.md#owner-decisions) are accepted.
- [x] Close the findings of the first PR #48 review: checks before a promotion
  to root, promises of a plan that shrinks, committed damage beside other
  edits, a rename in a full leaf at the greatest height, and a rename between
  two names of one inode
  ([record](format2-namespace.md#tests),
  [tests](../platform/simulator/tests/format2_names/review.rs)).
- [x] Close the findings of the second PR #48 review: the anchor's counts
  after a removal, and the two links of an empty directory
  ([record](format2-namespace.md#operations),
  [tests](../platform/simulator/tests/format2_names/counters.rs)). Every read
  of a refused operation [fails once](format2-namespace.md#tests), with the
  damage in pins, in home blocks and only in the plan. Recounts
  stay at 24 blocks, accepted provisionally. A full recount is META2c.5's
  work.
- [ ] Reuse the first walk of a name and a record inside one operation
  ([repeated work](format2-namespace.md#costs)), if the Linux path shows a need.
- [x] META2c.3: file mappings, copy on write, unwritten blocks, tails and
  merging queries in the simulator
  ([record](format2-mappings.md),
  [tests](../platform/simulator/tests/format2_files.rs)). Verifies all bytes,
  mappings, generations, digests, blocks and the bitmap with an independent
  model in three modes, recovery at each barrier of the chosen cases, the
  chunk budgets, and queries of at most 17 leaves. Excludes truncates of more
  than one transaction, orphans, the full crash matrix, FSCK, a mount and any
  timing.
- [x] META2c.3: find the committed owner of an extent that a plan has moved to
  another logical address
  ([rules](format2-mappings.md#owners-of-moved-extents),
  [tests](../platform/simulator/tests/format2_trees/relocate.rs)). Verifies
  moves, swaps, parts, both forms, a full table and each failed read. No
  operation moves an extent inside a file yet, so hand-built plans test it.
- [x] META2c.3, review of PR #49: in-place writes rest on the
  [committed state](format2-mappings.md#ownership), a refusal with nothing done
  [leaves no trace](format2-mappings.md#operations), a mapping that returns to
  the inode has its [exact block count](format2-mappings.md#block-count-of-an-inode),
  a truncate counts its release slots exactly, and
  [chunks and truncates](format2-mappings.md#budgets) stay within the unchanged
  limits, counting leaves that go. An answer names its
  [view](format2-mappings.md#mapping-query). Verified with
  [evidence](../platform/simulator/tests/format2_files/evidence.rs) and
  [bounds](../platform/simulator/tests/format2_files/bounds.rs), which count in
  the raw blocks. Excludes a wrong count inside a tree that stays one, which
  is META2c.5.
- [x] Decide the first seven [points for
  review](format2-mappings.md#points-for-review) of META2c.3. The review of
  PR #49 approved them.
- [x] Decide the three points that the corrections of PR #49 added there. The
  second review approved a [sparse right
  edge](format2-mappings.md#sparse-right-edge) after a truncate, provisionally the
  [refusal](format2-mappings.md#the-largest-first-step) of one first step in trees of
  8 levels, and strict evidence in `convert_extent`.
- [x] META2c.3, second review of PR #49: a chunk [cuts an
  item](format2-mappings.md#budgets) only with room for three leaves, evidence for a
  conversion [belongs to one mapping](format2-mappings.md#ownership), a short call
  [equals a call for its prefix](format2-mappings.md#operations), and a refusal for lack
  of budget has its own numbers. Verified with
  [cuts](../platform/simulator/tests/format2_files/cuts.rs),
  [reuse](../platform/simulator/tests/format2_files/reuse.rs),
  [prefixes](../platform/simulator/tests/format2_files/prefixes.rs) and
  [heights](../platform/simulator/tests/format2_files/heights.rs). Two files that name
  one new block of a plan were left to the third review.
- [x] META2c.3, third review of PR #49: a punch that a bitmap block ends inside an item
  leaves the rest [in its own leaf](format2-mappings.md#forms-of-the-mapping), the commit
  holds the last file mappings [against the plan's own
  tables](format2-mappings.md#ownership), and a call has [one allowance of
  steps](format2-mappings.md#budgets). Verified with
  [clips](../platform/simulator/tests/format2_files/clips.rs),
  [backing](../platform/simulator/tests/format2_files/backing.rs) and
  [allowance](../platform/simulator/tests/format2_files/allowance.rs), first on the
  unchanged core. Excludes owners outside the plan's images and new blocks that no mapping
  names, which are META2c.5.
- [x] META2c.3, fourth review of PR #49: a punch or truncate gives back [only new file
  data](format2-mappings.md#ownership) of its own plan, a whole range or nothing.
  Verified with
  [cancels](../platform/simulator/tests/format2_files/cancels.rs), first on the
  unchanged core. The state [between two
  punches](../platform/simulator/tests/format2_files/clips.rs) of one plan is now
  checked, and the [work of the check at the
  commit](format2-mappings.md#work-of-the-check-at-the-commit) has a right bound with
  counts. Excludes old blocks that a mapping outside the plan owns, which is META2c.5.
- [ ] Shorten the check of the last mappings at the commit, which grows with the square
  of a plan's records. The
  [proposal](format2-mappings.md#work-of-the-check-at-the-commit) compares four ways.
  Performance only, after META2c.7 shows how many records real plans have.
- [x] Review the refusal in trees of 8 levels before the format freeze. The owner
  [keeps it](format1.md#decisions-of-2026-12-25), with 98 images for a chunk.
- [x] META2c.4: orphans, truncates of more than one transaction and reclamation in the
  simulator ([record](format2-orphans.md),
  [tests](../platform/simulator/tests/format2_orphans.rs)). Verifies the state machine of
  an unlinked or shortened file against raw blocks and a model in three modes, orphan
  trees of every height, use after the last name, reclamation in bounded parts that goes on
  after a power loss at each of its barriers, near-full groups, and files beyond 4 GiB on
  32-bit targets. Excludes a mount and its worker, FSCK, the full crash matrix, names for
  `O_TMPFILE` inodes, extended attributes and operations across groups.
- [ ] Give an `O_TMPFILE` inode a name. It needs [41
  images](format2-orphans.md#open-references), more than the 28 of a link. The
  owner [granted](format1.md#decisions-of-2026-12-25) 41 for this call alone.
  Add the budget with the system call.
- [ ] Keep the decoded bitmap block between two releases of one plan. It takes [most of the
  processor time](format2-orphans.md#costs) of reclamation. Performance only.
- [x] META2c.5: an offline [checker for format 2](format2-fsck.md) in the
  [core](../core/src/format2/fsck.rs), behind `astrafs check` and
  `fsck.astrafs`, selected by the header. Verifies each rule with a [damaged
  image](../platform/simulator/tests/format2_fsck/cases.rs), its exact
  findings and [both exit codes](../platform/linux/tests/format2_check.rs), the
  [order of the status](format2-fsck.md#results) with too little memory,
  the checks that the earlier parts [left to
  it](format2-fsck.md#checks-that-earlier-records-left-to-this-milestone),
  bounded memory and reads, valid sparse trees, and agreement with the
  raw-block reader on every image that the suites of names, files and orphans
  read at rest. Adds ten [golden images](../platform/simulator/tests/golden)
  and a [fuzz target](../fuzz/fuzz_targets/format2_fsck.rs). Simulator and
  image files only. Excludes an online check, a mount, and every repair except
  the summaries.
- [ ] Format 2 repair, each with a preview and an explicit apply
  ([design](format1.md#fsck-and-repair)). `astrafs repair` refuses these today:
  - [ ] restore a header copy from the valid one;
  - [ ] replay an image offline with the two phases of recovery;
  - [ ] rebuild the bitmap from the owners when every tree validates;
  - [ ] correct the advisory free count of the anchor;
  - [ ] reclaim orphans offline.
- [x] META2c.6: the crash matrix, one-block faults and costs with **real
  metadata operations and the tail protocol of 2026-12-25**
  ([record](format2-crash.md),
  [tests](../platform/simulator/tests/format2_crash.rs), [fuzz
  target](../fuzz/fuzz_targets/format2_crash.rs)). Verifies names, files,
  orphans and reclamation in three modes with crashes at each barrier of a
  commit, a checkpoint and a recovery, against a model of its own and FSCK. It
  found one bug: new data could take blocks that the newest transaction had
  freed. The owner [approved the rule](format1.md#reuse-of-freed-blocks) that
  closes it. Simulator only. Symlinks were planted, because no operation
  created one yet. Excludes a mount, several groups under one operation, xattrs
  (`format2_xattr` waits for POSIX2) and migration.
  - [ ] Give `fdatasync` a path that does not log an unchanged inode leaf. A 4 KiB
    overwrite of a file with a mapping leaf writes 20 KiB, and the
    [limit](format1.md#deterministic-limits) is 16 KiB. Open for the owner, with
    the [timings](format2-mount.md#open). Not a layout change.
  - [ ] Let recovery skip images that a later one in the ring replaces, as a
    checkpoint does. Performance only: it [wrote up to 207
    blocks](format2-crash.md#longer-workloads) where a checkpoint writes about 15.
- [x] META2c.7: an opt-in Linux mount without the fixed tables
  ([record](format2-mount.md), [code](../platform/linux/src/format2.rs),
  [tests](../platform/linux/tests/format2_mount.rs)). Verifies sessions
  against a model with parallel readers and remounts, kills under load, power
  cuts in a recorded log of writes and flushes, failed writes and flushes,
  full groups, 6,000 inodes, a file above 4 GiB, several groups and memory
  limits, each with a clean FSCK. It reports
  [fstests](format2-mount.md#fstests) against version 3 and
  [timings](format2-mount.md#timings) against the guardrails. Excludes power
  loss of a device or a virtual machine, POSIX1, xattrs, `O_TMPFILE`,
  migration, io_uring and tuning. The format stays unfrozen.
  - [x] First, before the mount: create symlinks, [short ones in the inode and
    long ones in a block](format2-namespace.md#symlinks)
    ([code](../core/src/format2/symlink.rs),
    [tests](../platform/simulator/tests/format2_files/symlinks.rs)). Verifies exact
    budgets, length checks, typed errors, a model, crashes at each write and flush in
    [all modes](format2-crash.md#symlinks), FSCK damage cases, one more golden image
    and two fuzz targets. Simulator only, one group.
  - [x] Return `EIO` for [`Chunk`](format2-mappings.md#operations), as
    [decided](format1.md#decisions-of-2026-12-25)
    ([code](../platform/linux/src/format2/engine.rs)). A [mounted
    test](../platform/linux/tests/format2_chunk.rs) in all modes writes to a tree
    of 8 levels: `EIO`, nothing written, and both groups go on. The simulator builds
    that tree, because no quick workload does.
  - [x] Keep `mkfs` from writing version 2 without an explicit [experimental
    option](format2-mount.md#use), until the freeze
    ([tests](../platform/linux/src/cli/experimental.rs)).
  - [x] Run one checkpoint in a group after 5 seconds idle, only if it has
    live transactions ([decided](format1.md#decisions-of-2026-12-25)). Make
    the interval configurable, and measure its [writes and
    flushes](format2-mount.md#checkpoints-mounts-and-recovery). It shortens
    the [accepted window](q6-q7-outcome.md#policy) in which the newest
    acknowledged transaction rests on one copy.
  - [ ] Write a read-only rescue tool that copies files out of a group whose journal
    recovery refuses. It must warn that the state may be old or inconsistent, and
    never write to the image. **Required before format 2 is offered to users.**
  - [ ] Meet the timed limits that the mount [misses](format2-mount.md#timings).
    META2c.7 only says where the time goes.
  - [ ] Decide whether [several operations share a
    commit](format2-mount.md#several-operations-in-one-commit). The mount does not
    batch.
- [x] **AFS-META2c-FIX1** — Correct two findings of a review of the format 2 mount
  ([record](format2-mount.md#corrections-after-the-merge)). A read request with a bad
  block behind good ones is `EIO` now, where Linux could show zeros before
  ([core](../core/src/format2/query.rs), [tests](../platform/linux/src/format2/tests.rs)).
  A mount [reports](format2-mount.md#recovery-reports) discarded transactions and
  installed damage before recovery writes
  ([code](../platform/linux/src/format2/report.rs),
  [tests](../platform/linux/tests/format2_mount/reports.rs)). Verifies both through
  real mounts in all modes and in the simulator. No change to the layout, recovery
  decisions, writes, flushes or limits. Excludes real devices, a kernel with more than
  128 KiB of readahead, and the findings below.
- [x] **AFS-META2c-FIX2** — Recovery limits and memory of a mount
  ([record](format2-mount.md#recovery-limits)). Both findings were reproduced on `69608bb`. No
  limit was raised.
  - [x] F3: a mount of several groups scanned each ring twice and did not check the
    counters in its first pass. Groups now recover one after the other
    ([decision](format1.md#groups-of-a-mount-recover-one-after-the-other),
    [code](../platform/linux/src/format2/mount.rs)), and a failure [names the state of
    each](../platform/linux/src/format2/failure.rs). Verifies the reads of each
    group, every place of a failure and the messages through [real
    mounts](../platform/linux/tests/format2_mount/recovery.rs) in all modes.
  - [x] F4: a shortage of memory could end the process, also after recovery had written. The
    mount now [reserves](../platform/linux/src/format2/memory.rs) everything before the
    first group and can fail at each request. One workspace serves all groups. Verifies
    [each request](../platform/linux/src/format2/shortages.rs), the real capacities and the
    memory for 1 to 8 groups. Excludes allocations inside the FUSE library and a machine
    that promises more memory than it has.
  - [x] Corrections of the first review ([record](format2-mount.md#start-and-dynamic-tables)). All
    groups [start](../platform/linux/src/format2/start.rs) together or not at all. The [tables that
    follow the kernel](../platform/linux/src/format2/tables.rs) have their full size at the mount.
    A refused page is `ENOMEM`. The cache leaves out the ring. Verifies [each step of a
    start](../platform/linux/src/format2/starts.rs), [full tables and refused
    pages](../platform/linux/src/format2/running.rs), each group by itself at each shortage, and
    the memory with the default options.
  - [x] Corrections of the second review ([record](format2-mount.md#admission-and-outcomes)).
    F4d: requests and reclamation [wait](../platform/linux/src/format2/start.rs) until every FUSE
    session has shown that it works, and a later failure ends only its own group. F4e: the lists of
    the start are reserved with an error. F4f: an open reference without another number [is
    retired](../platform/linux/src/format2/tables.rs). T3: every end of a mount with little address
    space [is counted](../platform/linux/tests/format2_mount/recovery.rs). T4: refusals are counted
    by their end, also after a first commit. Verifies [each step, late sessions, failed cleanup and
    refused memory of a start](../platform/linux/src/format2/starts.rs) with real mounts, and
    recovery afterwards. Excludes aborts inside libraries.
  - [x] Corrections of the third review ([record](format2-mount.md#identity-and-evidence)). F4g: the
    mount [unmounts only its own mounts](../platform/linux/src/format2/place.rs), then known by their numbers,
    and never one of somebody else that has come to the same path. F4h: the number of the child counts
    once and only during the start. F4i: a session that works, the path, the question and the end of a
    session are [separate facts](../platform/linux/src/format2/start.rs), and a failure is final. T5: a mount counts as good [only
    after every file was read](../platform/linux/tests/format2_mount/recovery.rs). Verifies all of it with
    [real mounts](../platform/linux/src/format2/starts.rs) and every order of the start without them.
    Excludes a mount that comes between the look and the unmount, and other mount namespaces.
  - [x] Corrections of the fourth review ([record](format2-mount.md#source-and-children)). F4j: the first
    look at a new mount could take another AstraFS session at the same path for its own and unmount it. Each session now has a [source of
    its own](../platform/linux/src/format2/place.rs). F4k: a mount that had moved and then lost its
    server was reported as unmounted. It is now found by its source, and a table that cannot be read is an error. D2: the documents
    said one child at a time, and there can be [one for each group](format2-mount.md#start-of-the-groups). Verifies all of
    it with [real mounts](../platform/linux/src/format2/starts.rs), tables made for it and limits on tasks. Same exclusions.
- [ ] Shortages of memory inside the FUSE library, deferred from AFS-META2c-FIX2
  ([limits](format2-mount.md#start-of-the-groups)). The owner has accepted the first one for now,
  and it [blocks production use](production-readiness.md#platform-boundaries).
  - [ ] The buffer of 16 MiB for each session ends the process if it is refused. It needs a change
    of fuser, or another way to receive requests. Decide this before anyone runs the mount with
    tight memory limits.
  - [ ] The job of each request and what the library allocates for a reply cannot fail.
- [x] The mount of the older formats let the FUSE library unmount by path, so
  a mount of somebody else at that path could go with it ([finding](format2-mount.md#which-mount-is-ours)). Closed on 2026-12-30: that mount
  [is gone](kcore1.md#kcore1c1-format-2-alone).
- [ ] Close the time between the last look at a format 2 mount and its unmount ([limits](format2-mount.md#which-mount-is-ours)).
  The owner [accepts it](format2-mount.md#source-and-children) for experimental use with mountpoints that nobody else changes. It
  [blocks production use](production-readiness.md#platform-boundaries), and needs an unmount under a condition or another library.
- [ ] Replace the child process of a start if a FUSE library reports that its session is ready. The
  owner [accepts the child](format2-mount.md#identity-and-evidence) for this adapter only.
- [x] **AFS-META2c-FIX3** — [Reclamation, adoption and `statfs`](format2-fix3.md). Five findings of the same
  review, each reproduced on `720beb8` before its correction. One part of F9 was refuted.
  - [x] F5: a truncate and a last removal count the bitmap blocks of the orphan and inode
    trees too, so no transaction is over 128. [Tests](../platform/simulator/tests/format2_orphans/homes.rs), and
    the missing assertion in the [limits](../platform/simulator/tests/format2_orphans/limits.rs).
  - [x] F6: a closed inode without links goes only after the check of its block count, also with
    an empty mapping. [Tests](../platform/simulator/tests/format2_orphans/counts.rs).
  - [x] F7: a search of the reclaimer has four leaves for the whole call.
    [Tests](../platform/simulator/tests/format2_orphans/turns.rs).
  - [x] F8: the adoption token is bound to its plan, group and admission.
    [Tests](../platform/simulator/tests/format2_orphans/tokens.rs).
  - [x] F9: `statfs` counts the committed bitmap, and a start counts nothing. Tests in the
    [core](../platform/simulator/tests/format2_orphans/space.rs) and [mounted](../platform/linux/tests/format2_mount/space.rs). Summary repair stays offline.
  - [x] F8a: an inode without a name stays until the plan that made it has ended, so its token never
    names a removed one. [Tests](../platform/simulator/tests/format2_orphans/tokens.rs).
  - [x] F8b — [The next inode number cannot decrease](format2-fix3.md#f8b-and-the-next-inode-number)
    within a plan. [Regression](../platform/simulator/tests/format2_orphans/tokens.rs).
  - [x] T1: a wrong count or record that only a plan has ends the call. The plan stays usable, with
    [tests](../platform/simulator/tests/format2_orphans/counts.rs) that keep it alive.
  - [x] D1: [what `statfs` answers](format2-fix3.md#d1-statfs-after-a-group-has-stopped) after a group has stopped. Tests in the
    [core](../platform/simulator/tests/format2_orphans/stopped.rs) and [mounted](../platform/linux/src/format2/tests/stopped.rs).
- [x] Decide whether the first `statfs` of a mount may take 0.7 s for each TiB. The owner
  [accepts it provisionally](format2-fix3.md#decision-and-follow-up) for the experimental format. [AFS-METAPERF1](metaperf1.md#p1-the-first-question-for-the-space) measured it further.
- [ ] Correct `open64()` in the test-only [shim of fstests](../platform/linux/fstests/mount-source.c) before the next
  fstests qualification. It reads a mode argument that callers without `O_CREAT` do not pass.
- [ ] Quote paths in the advice of the mount to run `fusermount3 -u` ([place](../platform/linux/src/format2/place.rs)). With a
  space in the path the command as shown does not work.
- [x] **AFS-CORE4** — Implement [volatile inode records](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata.rs),
  nonzero 64-bit identities and B+ tree lookup. Evaluate fixed and variable
  records in the [metadata guide](metadata.md#representation-choices).
- [x] Map logical byte offsets to [physical extents](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/extent.rs).
  Verify sparse growth, hidden tails, truncation and reclamation against a
  [block model](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/tests/metadata_model.rs) and exercise initialization
  failures in the [simulator](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/metadata.rs).
- [x] Implement [directory entries](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/directory.rs), ordered
  lookup, hard links and updates. [Test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/tests/metadata.rs) cycle
  prevention and capacity failures. Evaluate inline storage and hashing.
- **Cancelled, 2026-12-30, with the [older formats](kcore1.md#kcore1c1-format-2-alone). Not done:** Measure compact inline directories, variable records and indexed or
  hashed name lookup against CORE4's sorted tables. Include adversarial
  collisions, memory cost, update cost and ordered scans.

## Transactions, recovery and operations

- [x] **AFS-CORE5** — Implement [transaction states and commit order](journal.md)
  and a bounded [single-group journal](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs). Commit a
  declared set of data and metadata blocks atomically under the simulator
  fault model. Test [block replay and repeated interruption](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/journal_crash.rs).
- [x] **AFS-CORE6** — [Recover a live namespace](recovery.md). Verify inode
  identities, names, links, mappings and the complete free/allocated partition
  in [private storage](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/recovery.rs) before publication.
  Test [corruption and repeated recovery](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/recovery.rs)
  and [interrupted installation](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/journal_crash.rs).
- [x] [Repair a degraded header explicitly](recovery.md#explicit-repair).
  Keep probe read-only and [exercise both copies](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/header_repair.rs)
  under torn writes, power loss and I/O errors.
- [x] **AFS-CORE7** — Implement [file and directory operations](files.md)
  in one exclusive session. Serialize mutations and limit each core
  mutation to one transaction. Support open handles across rename and
  unlink, and explicit group synchronization.
  [Read and write](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs/io.rs) sparse files, initialize recycled
  storage and update clipped tails in place. Versions 1 and 2 include the
  catalog on data-only overwrites. Verify [file semantics](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files.rs)
  and [crash outcomes](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files/crash.rs).
- [ ] Support writes larger than a single journal transaction. Define short
  write and error semantics before splitting a request across commits.
  FORMAT1 proposes [atomic chunks](format1.md#data-writes).
- [x] **AFS-CONC1** — Support [concurrent readers](conc1.md) with independent
  buffers and a serialized writer in one group. Specify consistent views,
  physical block lifetime, transaction reservation and [lock order](conc1.md#admission-and-lock-order).
  Check [late failures and block pins](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/files/concurrent.rs).
  [Stress lookup, cross-directory rename, truncate, allocation, reclamation
  and commit](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/concurrent.rs) with bounded progress
  checks. Exercise [worker saturation, abandoned replies and shutdown](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/readers/tests.rs).
- [x] **AFS-CONC2** — Run [independent group writers](conc2.md) on one
  locked Linux image. Reserve stable IDs together in increasing order
  before taking local locks. Test [contention and reclamation](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/group_writers.rs),
  [stalled transfers, shared barriers and late failures](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/image/groups/tests.rs).
  Serve [separate mounted roots](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/groups.rs).
  Reject cross-root link and rename. One writer per group and one
  device-wide sync at a time. Cross-group transactions remain disabled.
- [ ] **AFS-CONC4** — Qualify mounted concurrency under prolonged contention,
  stalled devices, kernel cancellation at each wait and forced shutdown.
  Check writer progress, reply ownership, lock ordering and block reuse.
  Measure contention on the [counter of lookups](kcore1.md#decisions-of-2026-12-30), here or in AFS-PERF5.

## Linux integration

- [x] Review CORE7 before Linux integration. Record [simulator I/O counts,
  current guarantees and gaps](pre-linux1-review.md). Hardware timing remains open.
- [x] **AFS-LINUX1** — Mount disposable regular files through
  [Linux FUSE](linux.md) with a single-user adapter, write-through
  and opt-in writeback. Concurrent applications can queue requests.
  [Test both modes](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted.rs) using a real Linux
  kernel, including unmount, remount, space exhaustion and daemon loss.
- [x] **AFS-HARDEN1** — Check Linux limits before replay, stop on observed
  image changes and test partial persistence. Scope covers injected
  descriptor errors after real syncs and ordinary sparse writes. See the
  [original results and limits](hardening.md) and the AFS-F01 correction below.
- [x] **AFS-HARDEN2** — [Fix AFS-F01](harden2.md), verify mapped writes,
  conservative mounted seeks, Linux-delivered delayed write errors and both
  outcomes of failed publication in a controlled backing filesystem.
  Physical storage failures and concurrent truncate races remain open.

### Image access and inspection

- [x] Implement the [regular-file device](../platform/linux/src/image.rs).
  Check signed offsets, geometry, size changes, locking and fresh creation.
  Use positional whole-block transfers and durable flushes. Reject device nodes.
- [x] Separate [read-only inspection](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs) from replay and
  repair. Report pending recovery. Verify clean, degraded, unsupported,
  corrupt and interrupted images without writing or flushing.
- [x] [Compare image bytes with the simulator](../platform/linux/tests/images.rs)
  after file I/O and rename. Test process exit after sync and interrupted replay.
- [x] Inject short transfers, zero progress, EINTR, partial-write EIO and
  errors after real syncs in [descriptor tests](../platform/linux/src/image/tests.rs).
  Verify replacement and space ownership after reopening at each barrier.
- [x] Check [journal capacity and logical file sizes](hardening.md#image-admission)
  before replay. Preserve read-only inspection of incompatible snapshots.
- [x] [Exercise delayed backing errors through Linux writeback](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/backing.rs).
  A second FUSE mount controls the fault. Test identical sync errors with
  both lost and retained commit descriptors. Verify failure reporting and
  reopen from the surviving bytes.
- [ ] Qualify real backing filesystems and devices under writeback failures,
  cache loss and interrupted barriers before extending durability claims.

### First writable mount

- [x] Define [single-user mount restrictions](linux.md#image-ownership-and-recovery).
  Use advisory locks, owner-only FUSE access and a separate empty mountpoint.
- [x] Exercise 512 deterministic mutations of headers, controls, log payloads
  and a pending catalog, including recomputed checksums. Check bounded reads
  and zero installation on rejected transactions in the [image tests](../platform/linux/tests/images.rs).
- [x] Stop on visible external edits and [verify EIO at file and directory
  sync and failed shutdown](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted.rs) in both modes.
- [x] **AFS-HARDEN3** — Bound v0 inspection and recovery with
  [seven admission limits](harden3.md#admission-limits). Test clean and
  pending snapshots, rejection before installation and retry.
- [x] Run [coverage-guided checks](harden3.md#evidence) for headers,
  directory and extent decoding, interrupted commits and replay. Exercise
  visible external changes during short positional reads and writes.
- [ ] Extend campaigns and retain regression cases for more metadata graphs.
  Define isolation for same-size edits during writes and timestamp collisions
  before accepting untrusted inputs.
- [x] Recheck [aggregate bounds](core8.md#bounds-and-recovery) and exercise
  [page crossings](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/fuzz/fuzz_targets/paged.rs) on paged images. Check
  [publication clocks and bytes](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/fuzz/fuzz_targets/publication.rs) on version 3.
- [x] Map Linux inode IDs, attributes, offsets and access modes in the
  [adapter](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount.rs). Track lookup references, open
  files and directory snapshots separately. Serialize changes, reserve
  final-close capacity and test unlink, replacement, dup and daemon loss.
- [x] Verify [overlapping reads on a real mount](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/backing.rs)
  and reversed replies in both cache modes. Keep pin changes exclusive.
- [x] Negotiate a safe request size for misalignment and all catalog slots.
  Test both sides of the [limit](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/tests.rs),
  sparse writes, partial pages and full volumes.
- [x] Specify [persistence and error behavior](linux.md#durability-and-request-limits).
  Verify file, data-only and directory sync, two-parent rename, clean
  shutdown and remount. Separate flush, release and durability requests.
- [ ] Decide whether a killed reader may end before the device answers. On format 2 it [waits for a free
  thread](format2-mount.md#open). Found on 2026-12-30, when the shared properties of the older mount were ported.
- [ ] Test interrupted Linux requests during cross-parent replacement,
  lost replies, forced unmount under load and lookup/forget races.

### Writeback and wider Linux behavior

- [x] Verify write-through and writeback with partial-page writes through
  a write-only open, truncate, sparse growth and ENOSPC by sync. Document
  the [initial operation and errno matrix](linux.md#linux-behavior).
- [x] [AFS-F01](harden2.md#sparse-copy-correctness) — Verify that sparse
  copies include dirty shared mappings in both modes. Check writer close,
  truncation after unmap, zero-filled regrowth and ENOSPC at msync.
- [x] Check [error propagation and shutdown](harden2.md#backing-errors) at
  data-only, file and directory sync, including the failing journal phase.
- [x] **AFS-HARDEN5** — [Exercise overlapping mappings, invalidation and
  concurrent truncate](harden5.md#mapped-bytes-and-invalidation) under
  bounded pressure in both cache modes. Verify hole-punch refusal, read
  cancellation with all workers occupied and progress after backing I/O
  drains. Extend [admission and grouped repair properties](harden5.md#recovery-admission).
- [x] **AFS-LINUX2** — Inject [one-shot backing failures](linux2.md#failure-matrix)
  at each journal phase, caller sync and shutdown in both cache modes.
  Check [each durability call](linux2.md#durability-calls), [a failing
  second root](linux2.md#two-roots) and [predicted recovery](linux2.md#predicted-recovery).
  Combine [dirty mappings, sparse copies, truncate, regrowth and refused
  hole punches](linux2.md#combined-sparse-schedule) under bounded pressure.
  Real hardware, sustained reclaim, forced teardown and power loss remain open.
- [ ] Race a sibling request past its final check against another group's
  failure. Report a failed final shutdown sync with the same phase
  sentence as other [backing failures](linux2.md#limitations).
- [ ] Exercise repeated signals during handoff, forced teardown with blocked
  storage, prolonged reclaim and mixed dirty-range races across operations.
- [x] [Test exclusive creation, competing small appends, no-replace rename
  and unsupported exchange](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted.rs). Test
  conservative mounted seeks before sync, after sync and after remount.
  Keep precise [portable extent queries](files.md#byte-io) in the core.
- [ ] Test larger appends across request boundaries, symlinks and loops,
  and `O_TMPFILE`. Implement hole punching only with verified invalidation
  and crash-safe deallocation. Retain the unsupported-operation tests.
  Require dirty-range reconciliation and sparse-copy regressions before
  enabling precise mounted sparse seeks in either cache mode.
- [ ] Report the image path as the mount's source, so `findmnt` and
  fstests find a mount by its image. [FSTESTS1](fstests1.md#harness-design)
  substitutes it with a test-only preload today.
  Format 2 [knows its mounts by their source](format2-mount.md#which-mount-is-ours), so there it needs another
  mark first, such as the number of the connection that recent kernels show for an open `/dev/fuse`.
- [ ] **Persistent file handles** — Design handles that open after the kernel has dropped the inode, within one mount
  and across remounts. Deferred to a design of its own by the owner on 2026-12-29. Today they are `ESTALE`:
  generic/426, 467 and 756 [without any remount](posix1.md#handles), 477 and 777 after one. Number and generation stay
  valid, and the server offers no lookup by them.
- [ ] Decide whether one image may be mounted twice. Today generic/732 cannot do it ([fstests1.csv](fstests1.csv)).
- [ ] Finish fstests' write-heavy tests within their time limit.
  generic/069, generic/551, generic/694 and generic/701 [timed out](fstests1.md#timeouts)
  at 900 seconds in write-through mode. On format 2 generic/074 and generic/750 [do too](posix1.md#fstests).
- [x] Rerun the [fstests baseline](fstests1.md) after META2c.7 and POSIX1 on the format 2 mount.
  [137 of 801 pass](posix1.md#fstests), against 98 before POSIX1 and 80 on version 3, with [one row
  for each test](posix1-fstests.csv). All 98 pass again and no image was damaged. Excludes a new run of ext4.
- **Cancelled, 2026-12-30, with the [older formats](kcore1.md#kcore1c1-format-2-alone). Not done:** Rerun the [fstests baseline](fstests1.md) in writeback mode, and report changes per test.
- [ ] **AFS-RO1** — Mount format 2 read-only, also for a rescue. It must cause **no write and no flush of the image**, which
  includes the journal: an image that needs a replay has to be shown without one, or refused. Required by the owner on
  2026-12-29 as work of its own. Today every mount recovers first. generic/294, 306 and 452 [need `ro`](posix1.md#what-fails-now).
- [x] **AFS-POSIX1** — [Persist owners, modes and timestamps](posix1.md). Verify access
  decisions and failed updates across restart. Follow the
  [FORMAT1 inode layout](format1.md#inodes). On the opt-in mount of format 2:
  `chmod`, `chown`, times and [all file types](posix1.md#file-types), atomic with a new size
  ([core](../core/src/format2/attributes.rs), [adapter](../platform/linux/src/format2/attributes.rs)).
  Verifies [costs, refusals and faults](../platform/simulator/tests/format2_names/attributes.rs),
  [changes with a size](../platform/simulator/tests/format2_orphans/attributes.rs),
  [crashes in all modes](format2-crash.md#attributes), and [real
  mounts](../platform/linux/tests/format2_mount/attributes.rs) with an independent decoder.
  Excludes the older formats, xattrs, ACLs, quotas, `allow_other`, several users on
  one mount and physical power loss.
- [x] Decide how an ordinary user takes over the root of a format 2 image from before POSIX1. Decided by the owner on
  2026-12-29: a superuser [transfers it once](posix1.md#roots-and-older-images), for one group of a trusted experimental image.
  Verifies the [procedure](../platform/linux/tests/format2_mount/handover.rs) with late, failed and foreign mounts. Excludes
  recursive changes, automatic mapping and an offline command.
- [x] Decide whether an inode whose device number is out of range can be removed. Accepted by the owner on 2026-12-29: it
  is [`EIO` for this inode](posix1.md#file-types), also for its removal through the mount. The neighbors stay usable, and FSCK reports it.
  Excludes a repair.
- [x] Correct what the first review of POSIX1 found. A durable change [has its reply without a
  read](posix1.md#changes-of-attributes) ([tests](../platform/linux/src/format2/engine/replies.rs)), a change of attributes refuses
  [records that contradict themselves](../platform/simulator/tests/format2_orphans/records.rs), and the tests of failing devices
  [expect states made before the failure](../platform/simulator/tests/format2_names/verdicts.rs). The causes of the
  [fstests failures](posix1.md#the-21-restrictions) are reviewed one by one.
- [x] Correct what the second review of POSIX1 found. The first reference to a new file [asks the committed
  plan](posix1.md#what-the-second-pass-found) and not a record ([tests](../platform/simulator/tests/format2_orphans/firsts.rs)),
  and the recovery of an inode without a name is held against [exact records](../platform/linux/src/format2/engine/replies.rs).
  Excludes two mounted copies of one image, which nothing can tell apart.
- [x] Refuse the first reference to a new file whose record has [another generation than its
  plan](posix1.md#what-the-third-pass-found) ([test](../platform/simulator/tests/format2_orphans/firsts.rs)). Only a
  caller of the staging calls of the core can make one.
- [ ] Hold the block count of a *file* against its mapping in `link`, `rename` and `unlink` too. They check
  directories only, so they store a new version of a record like the ones that [other operations
  refuse](../platform/simulator/tests/format2_orphans/records.rs). Found on 2026-12-29, and so before POSIX1.
- [ ] **AFS-POSIX2** — Implement xattrs, ACLs and quotas. Verify authorization,
  accounting, rollback and recovery. Stay within the
  [FORMAT1 reservations](format1.md#attribute-fork-reservation).
- [x] **AFS-HARDEN4** — [Audit the current Linux boundary](harden4.md).
  Isolate the original four test-only mapping operations and enforce the unsafe
  policy and reviewed Linux dependencies in [CI](../.github/workflows/linux.yml).
  Verify [owned callbacks and drainage](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/callbacks/tests.rs),
  [pin preflight and read buffers](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/tests.rs)
  and [mapping cleanup](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/sparse.rs).
- [ ] Recheck changed dependencies and ownership contracts before untrusted
  image use or kernel integration. Qualify resource cleanup after lost
  open and lookup replies. Audit registered buffers before async I/O.
- [ ] For a kernel port, review VFS locks, folio lifetime, reclaim and
  sleep context with kernel diagnostics enabled.

## Tools and durability verification

- [x] Provide fresh-image formatting and read-only inspection in the
  [Linux CLI](../platform/linux/src/cli.rs).
- [x] **AFS-FSCK1** — [Diagnose offline images](fsck.md) for one fixed
  group across v1–v3. Check recorded generations, journal and catalog
  consistency, directory reachability, links and block ownership against
  the free map. [Verify read-only outcomes](fsck.md#verification) for
  healthy, degraded, pending, corrupt, unsupported, resource-limited and
  I/O failure cases. Allocation reuse generations and file-data integrity
  remain open.
- [x] **AFS-FSCK2** — [Preview and explicitly apply](repair.md) one header
  restoration, validated replay or descriptor-backed catalog block repair
  on an offline copy. Keep diagnosis read-only. [Verify refusal, interruption,
  retry and repeat behavior](repair.md#verification) across the supported scope.
- [ ] Define any broader salvage policy separately. Keep ambiguous metadata,
  lost journal evidence and checkpointed file-data reconstruction out of
  automatic repair.
- [x] Exercise [multi-gigabyte streams](harden5.md#large-files) through the
  image adapter and sparse high offsets through FUSE in both cache modes.
- [x] Make [`astrafs` the primary CLI](management.md) for format, inspect,
  read-only check, explicit repair and mounts. Compare [image bytes and
  refusals](../platform/linux/tests/images/cli.rs) and [live mount behavior](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/cli.rs).
- [x] Share formatting and diagnosis with `mkfs.astrafs` and `fsck.astrafs`.
  Test [util-linux dispatch, status bits and systemd discovery](../platform/linux/tests/images/helpers.rs)
  on private images and [checker cancellation](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/backing.rs).
- [ ] After device admission, qualify packaged paths and exercise actual
  systemd service flags, cancellation, exit handling and boot outcomes
  in disposable guests. Keep automatic repair disabled.
- [x] Check [predicted restart states](crash-contract.md) against both
  native commands and the Linux checker for ordinary v3 and grouped
  overwrite barriers. Include refusal on reversed control tears.
- **Cancelled, 2026-12-30, with the [older formats](kcore1.md#kcore1c1-format-2-alone). Not done:** Revisit availability after a non-prefix checkpoint tear before
  device qualification. Require evidence before permitting any recovery
  from contradictory controls, including after group acknowledgement.
- [ ] **AFS-MEDIA1** — Qualify safe device admission, failure handling,
  removal and reopen on disposable virtual media. Deferred until FORMAT1 lands.
- [ ] **AFS-MEDIA2** — [Copy, verify and play multi-gigabyte media from USB](management.md#removable-media-acceptance)
  after sync, unmount and reconnect. Test interrupted copies separately.
  Deferred until FORMAT1 lands.
- [ ] Defer resize, subvolumes and tuning until correctness and concurrency
  gates pass. [Separate online settings and persistent properties](management.md#deferred-management-features).
- [x] Provide the [AFS-PERF1 benchmark tools](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/main.rs).
- [x] Test [reordered block and sector persistence](hardening.md#interrupted-flushes)
  at log, commit, home and checkpoint flushes, including repeated interruption
  of the same recovery. Check atomicity, space ownership and safe refusal.
- [ ] Extend the fault model to stale reads, correlated damage and competing
  pending versions of a block. Model broken flush promises separately.
  Validate against real OS caches and storage behavior before hardware claims.
- [ ] **AFS-INTEGRITY1** — Detect post-checkpoint data corruption and verify
  atomic checksum updates, after the [FORMAT1 integrity
  design](format1.md#file-data-integrity). The [record](integrity1.md) has the
  tests, measurements and verdicts. It stays open for the parts below that are
  not done. Integrity is off by default and one-flush commits are experimental.
  - [x] XXH64 data digests in safe Rust without `std` or a new dependency, [measured apart](integrity1.md#xxh64) from the CRC32C of metadata.
  - [x] [Three modes](integrity1.md#options) with `--no-integrity` in both commands. [Tests](../platform/linux/tests/images/modes.rs) of the
    raw header copies and of refusals before the image.
  - [x] [Detection from end to end](integrity1.md#integrity-from-end-to-end) for every form of a written block, in the
    [simulator](../platform/simulator/tests/format2_files/integrity.rs) and on a
    [mount](../platform/linux/tests/format2_mount/integrity.rs), with the damaged place in the messages of the server.
  - [x] [Offline scrub](integrity1.md#offline-scrub) with `astrafs check --data`, which says what it could not verify. Its
    [line](format2-fsck.md#results) is apart from what the journal scan finds, and a group with a failed read
    [is not announced](../platform/simulator/tests/format2_fsck/events.rs).
  - [x] [Data, digest and mapping together](integrity1.md#publication-and-recovery) after crashes, and the decisions for damaged data in both orders.
  - [x] [Authentication](integrity1.md#not-authentication) described as a separate question. No threat model or design exists.
  - [x] Both orders and both states of integrity [compared](integrity1.md#mounts) on one virtual machine, and [full-ring
    replay](integrity1.md#replay-of-a-full-ring) reported. Exploratory only. The first order of the trials was
    [not balanced](integrity1.md#order-of-the-runs). The script and a second run are.
  - [x] What a server says is [kept from its start](../platform/linux/tests/format2_mount/capture.rs) in the mounted tests, so a full pipe
    cannot stop one that has yet to answer.
  - [ ] Meet the `fdatasync` limit of 16 KiB for a file with a mapping leaf. It [writes 20 KiB](integrity1.md#deterministic-limits) in every
    mode. The mount commits at the write, before `fsync` or `fdatasync` arrives, so this needs a policy for times and a design review of its own.
  - [ ] Run the [registered trials](format1.md#timed-limits) on the PERF1 guest or PERF5 hardware, then [choose the
    commit order](format1.md#choosing-the-commit-order) and decide [O2](format1.md#o2-integrity-default) again.
  - [ ] Peak memory with 1,000 and 1,000,000 files against the [limit](format1.md#timed-limits).
  - [ ] An online scrub and tools for rescue. Neither is designed.
  - [x] A faster CRC32C for metadata in safe Rust with no new dependency, measured against the bytewise table:
    [AFS-METAPERF1](metaperf1.md#crc32c). It finds no damage that the old one did not, and closes nothing else here.
- [ ] **AFS-SOAK1** — Exercise long mixed workloads, near-full volumes,
  reclaim and interrupted recovery against an independent model. Measure what
  [sparse right edges](format2-mappings.md#sparse-right-edge) after truncates cost in
  space and fragmentation over time.
- [ ] **AFS-POWER1** — Qualify physical loss of power on each supported
  storage stack. Compare restart outcomes against an external record
  of acknowledged operations. See the [qualification plan](roadmap.md#linux-behavior-and-qualification).
  Then revisit [lost metadata writes](format1.md#o8-lost-metadata-writes),
  which format 2 leaves to FSCK.

## Performance and storage experiments

- [x] **AFS-PERF1** — Benchmark the backing file, core API and mounted path
  with matched application syncs. Record [setup and workloads](perf1.md)
  and [trial counts, IOPS, throughput, CPU and latency percentiles](perf1.csv).
  Compare ext4, XFS and Btrfs on the same guest.
- [x] Time command handoff, owned write copies, session and barrier acquisition.
  Count journal payload, catalog, home and checkpoint bytes and flushes.
  Compare [CORE7 traffic](pre-linux1-review.md#what-one-operation-costs-today)
  and measure explicit sync latency.
- [ ] Isolate contended lock waits and transport, count other copies, allocations,
  cache misses, CRC time, extent lookups and metadata bank copies. Compare
  batched contiguous reads and hot layouts while preserving disk encoding.
- [x] [Measure each journal phase and caller barrier](perf2.md#five-barriers)
  for overwrites and renames. Test the checkpoint-only caller, publication
  before drain and groups of up to four mapped v3 overwrites. Preserve
  [failure witnesses for each required barrier](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/paged/perf2.rs).
- [x] Profile [first reads](perf2.md#first-4-kib-random-reads) through the
  dispatcher, worker queue, mapping lookup, image checks and backing read.
- [x] Measure [FUSE handoff, backing reads and replies](perf3.md#first-and-repeat-reads)
  on native x86-64 Linux in a hosted VM. Verify backing residency and
  observe how many jobs the mounted repeat pass sends to the daemon.
- [x] **AFS-READ1** — [Compare read handoff](read1.md) with counters
  absent and enabled in twelve balanced pairs on a hosted VM. Cover a
  larger dense file, [256 verified extents](read1.md#layouts-and-lookup),
  one, four and eight clients and two active group roots. Check every byte,
  residency and request accounting. See the [harness](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/read1/main.rs),
  [trial rows](read1.csv) and [paired summary](read1-pairs.csv).
- [x] Calibrate the dispatcher's [wake and admission handshake](read1-wake.csv)
  per host and [retain the dispatcher](read1.md#decision) pending dedicated
  hardware. Record the [candidate and acceptance criteria](https://github.com/umutdenizbalkan/AstraFS/blob/384495cec3645537a2c5fa666b3aa12d266923e5/doc/read1.md#candidate-for-dedicated-hardware) first.
- [x] Build the [deferred-admission candidate](read1.md#candidate-comparison)
  behind an opt-in feature with [dispatcher](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/readers/tests.rs)
  and [reply](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/callbacks/tests.rs) tests. Compare
  it in twelve balanced pairs on the hosted VM. It passed throughput,
  accounting and safety but failed the registered guardrail, so it is
  [rejected](read1.md#decision) and stays off by default.
- **Cancelled, 2026-12-30, with the [older formats](kcore1.md#kcore1c1-format-2-alone). Not done:** Register a [revised guardrail and a mixed workload](read1.md#before-another-comparison)
  before comparing the candidate again.
- **Cancelled, 2026-12-30, with the [older formats](kcore1.md#kcore1c1-format-2-alone). Not done:** Repeat READ1 on dedicated hardware with counters off and on. Compare
  the candidate only if the unchanged path meets its entry conditions.
- **Cancelled, 2026-12-30, with the [older formats](kcore1.md#kcore1c1-format-2-alone). Not done:** Exercise larger inode trees and many files per root. READ1 streams
  share one tree leaf with two other inodes.
- [x] [Audit the PERF1–3 comparisons against XFS](xfs-review.md). Keep
  first-pass and cache-hit reads separate from the independent queue trials.
- [x] Exercise [ready-only dispatch](perf4.md) at widths one through four,
  including [interruption and refusal checks](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue/tests.rs)
  and ordered caller syncs. Keep it confined to the measurement example.
- [x] Compare [single, fixed and ready-only dispatch](perf4.md#findings-on-hosted-linux)
  in twelve matched trials each for idle, spaced, burst, sustained and
  mixed-sync writes. Verify [per-producer measurements](perf4-producers.csv),
  deadline handling, sync boundaries and low-load latency.
- [x] Add an opt-in [FIFO for capacity waiters](conc3.md) and a bounded
  wait only after two compatible writes arrive. Test retirement, graceful
  close, shutdown during install and [all group widths](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/targets/queue/tests/fair.rs).
- [x] Compare [ordered admission](conc3.md#who-waited-for-capacity) with
  PERF4 and Single in [twelve matched trials](conc3.csv) per load. Check
  [producer delays and overtakes](conc3-producers.csv) and exercise
  unequal producer counts, expiry and cancellation in the simulator.
- **Cancelled, 2026-12-30, with the [older formats](kcore1.md#kcore1c1-format-2-alone). Not done:** Measure asymmetric rates and repeated service stalls on dedicated
  hardware. Recheck head-of-line delays, scheduler slip and CPU per write
  before any mounted experiment.
- [x] **AFS-PERF6** — Measure [`fdatasync` next to `fsync`](perf6.md) for
  4 KiB random and 128 KiB sequential overwrites on the FUSE mount and on
  ext4 and XFS over loop devices, in six rotated trials ([rows](perf6.csv)).
  Verifies that the mount's `fdatasync` does the same image work as
  `fsync` at about the same rate, which [CI](../.github/workflows/linux.yml)
  now checks for the work, and records the XFS `fdatasync`
  baseline for the [FORMAT1 guardrails](format1.md#timed-limits). Excludes
  ratios comparable with PERF1, flushes that reach a device cache,
  writeback mode and format 2.
- [ ] **AFS-PERF5** — Rerun the matched POSIX lane against XFS on dedicated NVMe after
  device qualification. Report separate API, backing and transport controls.
- [ ] Before merging general [write intentions](crash-contract.md#applying-the-research),
  define snapshot validation, alias and allocation conflicts, group
  dependencies and a serial reference for concurrency tests.
- [ ] Evaluate metadata packing and concurrent or background checkpointing.
  Require equivalent crash tests. Separate host writes from NAND telemetry.
- [x] Specify [FUSE read admission, ownership, replies and shutdown](conc1.md#cancellation-and-shutdown)
  for bounded workers using synchronous storage calls.
- [ ] Specify the async storage contract for request IDs, buffer ownership,
  completion order, errors and flush dependencies. Test reordered device
  completions and shutdown with outstanding I/O before adding async writes.
- [ ] Compare buffered and aligned direct backing I/O, registered files and
  buffers, and batched `io_uring` against synchronous I/O. Account for both
  cache layers, pinning cost, memory limits, io-wq fallback and context
  switches. Measure FUSE request transport separately.
- [ ] Sweep submission and completion ring sizes, shared versus per-worker
  rings, IRQ delivery, IOPOLL and SQPOLL. Check feature support, wakeups,
  backpressure, completion overflow, cancellation and teardown. Require
  completion accounting before buffer reuse.
- [ ] Compare scheduler and merge behavior, CPU/IRQ affinity, hardware queues
  and NUMA locality. If evaluating NVMe passthrough, isolate it as a transport
  experiment and keep allocation, ordering and recovery guarantees explicit.
- [ ] Measure tail latency under steady writes, fragmentation and background
  discard. Test bounded TRIM batches and safe reuse ordering. On format 2 a
  discard follows the [rule for freed blocks](format1.md#reuse-of-freed-blocks)
  or a stricter one. Evaluate large
  folios, atomic write units, flush/FUA support and zoned constraints only
  on compatible stacks. Maintain a tested fallback or reject unsupported media.

- [x] **AFS-METAPERF1** — [Less processor time for metadata](metaperf1.md) of format 2, and a study of the first `statfs`. The disk
  format, the journal order, durability and all limits are the same.
  - [x] [CRC32C](metaperf1.md#crc32c) with 16 bytes for each step, in safe Rust, against a bitwise reference and the old loop.
    [Unit tests](../core/src/checksum.rs) and [C2 and C3](../core/tests/format2/blocks.rs).
  - [x] [Bitmap check and summary](metaperf1.md#bitmap-blocks) by words, against a model that goes bit by bit. [Tests](../core/src/format2/free/tests.rs).
  - [x] P1: [the first count of the free space](metaperf1.md#p1-the-first-question-for-the-space), with one and four workers, four
    sizes of a portion and three schedules, beside reads and durable writes. The exact count and its
    [conditions](format2-fix3.md#decision-and-follow-up) are kept, with [tests of changes on both sides of the
    count](../platform/simulator/tests/format2_orphans/space.rs). The schedule of a mount did not change.
  - [x] Review of P1: the study works only in [directories of its own](metaperf1.md#p1-the-first-question-for-the-space), and every answer of
    each schedule is [compared with the bitmap](../platform/linux/src/format2/engine/study.rs).
- [ ] Return the worker between two portions of a count, before groups of many TiB are qualified. METAPERF1 [compared](metaperf1.md#recommendation)
  portions of 64 and 1,024 blocks in an experiment, and neither is decided. The reply then waits outside
  of a worker, so this needs its own review of unmount, shutdown and [reply lifetimes](harden4.md).
- [ ] Keep a decoded bitmap block between two releases of one plan. METAPERF1 [measured what is left](metaperf1.md#reclamation). It changes how long a
  validation counts, so it needs its own review.
- [ ] Run the [paired trials](metaperf1.md#end-to-end) of METAPERF1 on the machines for which the [limits](format1.md#timed-limits) are registered.

## Portability

- [x] Compile the core for `riscv64gc-unknown-none-elf` in [CI](../.github/workflows/linux.yml). No target code runs.
- [x] **AFS-CI-RISCV1** — Run the core and the `format2` and `format2_orphans` suites on [native 64-bit RISC-V
  Linux](README.md#risc-v), in one [pilot job](../.github/workflows/riscv.yml). The [first
  run](https://github.com/umutdenizbalkan/AstraFS/actions/runs/52284298464) passed 129 tests of the core and 178 of the simulator, with
  none ignored, in 21 of its 30 minutes: about 7 to build and 13.5 to run. The job is not a required check.
- [ ] Extend native RISC-V execution. Not run there so far:
  - [ ] The short selection of `format2_crash`. By the ratio to AArch64 it needs about 6 minutes and its
    build, which is too much for the pilot. Give it a job of its own.
  - [x] `format2_resume`, in a [job of its own](../.github/workflows/riscv.yml) since KCORE1a, and `format2_commits` there since KCORE1b.
  - [ ] `format2_trees`, `format2_names`, `format2_files`, `format2_fsck` with its golden images, and `format2_check` of
    the Linux adapter.
  - [ ] Mounted tests. The runner has `/dev/fuse` for all users but no `fusermount3`, so the job has to install FUSE 3.
  - [ ] The long crash cases and fuzz targets.
- [ ] Reuse the portable core in a YARM userspace filesystem server. Validate
  native mount and I/O. Booting YARM from AstraFS on NVMe and eventually
  developing YARM there remain long-term goals.

## Later design and performance work

These are directions to evaluate. Proposed sizes and mechanisms remain open
until measurements and compatibility tests support a decision.

- [ ] Design a shared namespace and group placement policy. Specify the
  behavior of full groups, online growth, balancing and crash-safe migration
  before allowing reassignment or allocation across group boundaries.
- [ ] Evaluate circular journals, parallel recovery
  and an atomic cross-group commit protocol with independently replayable
  decisions. Exercise repeated interruption before enabling cross-group rename.
- [ ] Make `fsync` dependency-aware so unrelated operations can proceed.
  Verify file, namespace and cross-group ordering under failure.
- [ ] Evaluate adaptive extent sizes for small, medium and large I/O, starting
  with 4 KiB, 64 KiB–1 MiB and 2–256 MiB. Evaluate packed small files.
- [ ] Add selective copy-on-write, reflinks and snapshots with safe sharing
  and reclamation.
- [ ] Publish atomic directory generations.
- [ ] Evaluate I/O quality of service and asynchronous paths for NVMe,
  Linux `io_uring` and GPU-oriented workloads.
- [ ] Evaluate optional LZ4 and Zstandard compression and Linux integration
  with `fscrypt` and `fs-verity`.
