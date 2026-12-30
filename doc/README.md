# AstraFS

Behold, another target for your mockery: yet another filesystem written in Rust. It brings me immense joy to toss fresh fuel on the fire and supply you with brand-new ammunition to roast—before we even get to the benchmarks. Now that we have the obligatory Rust jokes out of the way, here is what AstraFS actually does...

AstraFS is an independent Rust filesystem engine. Linux is the first OS target.
A future YARM userspace server should be able to reuse the same core.

**Goal.** The long-term goal is an in-kernel Linux filesystem. It should
be fast, safe on corrupted or hostile images and strong enough for
mainline review. The [mainline track](roadmap.md#mainline-track) gives
the steps.

**Status.** AstraFS is experimental. Use private, disposable images only.
It mounts regular-file images through FUSE. Each storage group keeps its
metadata in a small fixed catalog that is loaded into memory. File data
has no checksum after checkpoint. Modes, owners and timestamps are not
stored. No kernel code exists. [AFS-FORMAT1](format1.md) designs the
on-disk format for the goal. No code implements it yet.

**[AFS-TOOLS1](management.md) provides the `astrafs` command.**
Run `cargo build --locked -p astrafs-linux --bins` and start with
`target/debug/astrafs --help`. Format new regular images, inspect or
check offline, preview a repair on a copy and mount through FUSE.
Existing `astrafs-linux` scripts remain supported.

**[AFS-TOOLS2](management.md#compatibility-gate)** adds `mkfs.astrafs`
and `fsck.astrafs` for private images. Stage them in a temporary directory.
Checks always leave the image unchanged, even with `-y`. See the
[restart contract](crash-contract.md) for pending and refused images.
Device formatting and boot-time checks remain unsupported.

**AFS-LINUX1 mounts disposable file images on Linux.** Follow the
[Linux guide](linux.md) to create and inspect an image, mount it through
FUSE, write a file and read it back after remount. The default uses
write-through caching. Writeback is experimental. Use private test images only.

[AFS-GROUP1](group1.md) adds `format IMAGE BLOCKS --groups COUNT` for
2–64 persistent storage groups. Each has its own namespace, free space
and journal. Mount one root with `mount IMAGE DIRECTORY --group ID`.

[AFS-CONC2](conc2.md) lets independent groups commit concurrently. Use
`mount IMAGE --groups 1 DIR1 2 DIR2` for two separate mounts under one daemon.
The image has one advisory lock and one shared failure domain. Concurrent
writes within a group and atomic cross-root changes remain outside this scope.

[AFS-FSCK2](repair.md) previews a single offline repair on a working copy.
Choose header restoration, validated replay or a recoverable catalog block.
Only a final `--apply` changes the supplied copy.

[AFS-HARDEN5](harden5.md) adds bounded read cancellation, recovery budgets,
mapped truncate and large-file tests. See the [removable-media
acceptance plan](management.md#removable-media-acceptance) for later device work.

[AFS-PERF1](perf1.md) compares AstraFS through FUSE with ext4, XFS and
Btrfs in one emulated Linux guest. The [trial data](perf1.csv) include
the core API, explicit sync latency and journal traffic. The comparison
covers a small buffered workload on disposable images.

[AFS-PERF2](perf2.md) measures all five flushes and the first random read
pass. An opt-in core experiment publishes up to four mapped overwrites
together. See the [trial data](perf2.csv) and [crash checks](perf2.md#verification-and-reproduction).
The mounted protocol and explicit sync behavior remain unchanged.

[AFS-PERF3](perf3.md) measures the Linux read and reply path with
controlled backing cache residency. A separate example compares independent
arrivals with single submissions. The [hosted Linux measurements](perf3.md#findings-on-hosted-linux)
show a throughput gain under pressure and a latency cost at lower rates.
See the [XFS comparison review](xfs-review.md) and [PR roadmap](roadmap.md).

[AFS-PERF4](perf4.md) compares single dispatch, a fixed wait and grouping
only requests already in the FIFO. The [trial summaries](perf4.csv) and
[producer measurements](perf4-producers.csv) separate time waiting for
admission from time in the queue. Grouping remains an opt-in experiment.
Mounted writes still follow the original protocol.

[AFS-CONC3](conc3.md) orders producers waiting for capacity and groups
active bursts. A lone request starts no timer. Compare the [trial
summaries](conc3.csv) with the [producer rows](conc3-producers.csv) to
distinguish earlier waiters from later requests that overtook a producer.

[AFS-READ1](read1.md) measures the Linux read handoff with counters
compiled out and in. It adds a larger dense file, 256 verified extents,
up to eight clients and two active group roots. It also compares an opt-in
`deferred-admission` dispatcher against the unchanged one. On a hosted VM
the candidate raised saturated single-mount throughput by 1.43–1.69×, but
it failed its pre-registered guardrail and was [rejected](read1.md#decision).
See the [trial rows](read1.csv), [paired summaries](read1-pairs.csv) and
[handoff calibration](read1-wake.csv). Mounted defaults are unchanged.
Dedicated hardware qualification remains open.

[AFS-LINUX2](linux2.md) injects one-shot backing failures at each journal
phase, at caller sync and at shutdown in both cache modes. AstraFS
latches the first error without a retry. Each failure reaches its caller
and the daemon's exit status, and recovery matches a prediction made from
the surviving bytes. A second root reports the shared failure. A combined
sparse schedule checks dirty mappings, truncation, regrowth and refused
hole punches against a byte oracle across remount. No production code changed.

[AFS-FORMAT1](format1.md) designs format 2, the candidate for a format freeze.
Metadata moves into on-disk trees loaded on demand. File data leaves the
journal and gains a digest per 4 KiB block. Inodes store POSIX attributes. The
design lists byte layouts, limits, crash states, migration and pre-registered
performance guardrails. It changes no code or image. The owner recorded its
[decisions](format1.md#decisions) on 2026-12-18. On 2026-12-21 the owner
accepted the [checksum coverage](format1.md#checksum-coverage) correction,
with its [reference vectors](format1-crc.md), and [amendment
A1](format1.md#a1-review-follow-up): XXH64 data digests, refusal of chain
conflicts, an epoch that retires discarded history and an install floor that
covers installation ([A1 decisions](format1.md#a1-decisions)). A [restart
model](format1-model.md) checks the restart rules. The owner decided the
policy for journal damage (Q6) and the tail fallback (Q7) on 2026-12-25: two
copies of every tail, a repair of a lost copy and a refusal on evidence of a
gap ([record](q6-q7-outcome.md)). The format is still provisional. The [freeze
conditions](format1.md#implementation-plan) list what remains. The PR #40
review corrections make the install floor authoritative through one decision
table, tighten the two-slot checks, bound recovery memory and reads, and
qualify hybrid-image claims. Q8, retaining or rereading images during
recovery, was decided on 2026-12-21: retention, one group at a time, with a
typed resource error and no fallback.

[AFS-FSTESTS1](fstests1.md) runs the 801 generic tests in fstests' `auto`
group against the FUSE mount, with an ext4 control on loop devices. 80
passed, 57 failed, 660 did not run and 4 timed out. No daemon crashed, and
both images checked clean after every test. See the [per-test
results](fstests1.csv) and the test-only [harness](../platform/linux/fstests/run.sh).
No filesystem behavior changed.

[AFS-PERF6](perf6.md) adds overwrites followed by `fdatasync` to the
perf example. On the FUSE mount `fdatasync` does the same image work as
`fsync` and runs at about the same rate. See the [trial rows](perf6.csv).

[AFS-FSCK1](fsck.md) powers `astrafs check IMAGE` for unmounted images.
It checks every group's restart view, counts reachable names and verifies
the data partition without writing, flushing or replaying.

[AFS-HARDEN4](harden4.md) documents the Linux FUSE and test mapping
boundaries. It checks handle capacity before creating names and uses
owned requests to keep kernel buffers separate from the borrowed session.

[AFS-CONC1](conc1.md) lets four file reads overlap on one mount. Each
reader keeps a consistent view through its reply. Writers wait for earlier
reads before updating or reusing storage. All image versions support this.

[AFS-CORE9](core9.md) adds incremental publication on fresh images.
Use `format IMAGE BLOCKS --incremental` for version 3. Overwrites of
visible data preserve the metadata generation. The [CORE8](core8.md)
full-snapshot format remains available with `--paged`. The default is
compact. Existing images keep their original format.

[AFS-HARDEN3](harden3.md) adds admission limits for inspection and recovery
and checks header, catalog and journal behavior with coverage-guided tests.

[AFS-HARDEN2](harden2.md) fixes a sparse-copy omission with writable shared
mappings. Both cache modes report all bytes below EOF as data. A failed
shutdown identifies the journal phase and warns about ambiguous commits.
[HARDEN1](hardening.md) covers image admission and partial persistence.

The [mainline track](roadmap.md#mainline-track) has its [fstests
baseline](fstests1.md). The FORMAT1 implementation stages have begun: META2a's
[provisional codecs](format2-codecs.md) encode and decode format 2 blocks, and
META2b adds a [formatter and journal 5](format2-journal.md) in the simulator.
META2c.1 adds [tree traversal and group allocation](format2-trees.md),
META2c.2 [inode and directory trees](format2-namespace.md) that grow and
shrink, META2c.3 [file contents and mappings](format2-mappings.md), and
META2c.4 [orphans, long truncates and reclamation](format2-orphans.md).
META2c.5 [checks whole volumes](format2-fsck.md) offline, from the same
commands as the older formats, and stores eleven golden images. META2c.6 [crashes
the real operations](format2-crash.md) at every write and flush. META2c.7 adds an
[opt-in Linux mount](format2-mount.md) for experiments. AFS-POSIX1 [stores owners,
modes and times](posix1.md) there and adds FIFOs, sockets and device nodes. AFS-KCORE1a makes a first
[lookup resumable](kcore1.md) for a later kernel driver, and AFS-KCORE1b lowers the
[stack of a commit](kcore1.md#kcore1b-a-commit-without-lists) from 9.8 to 1.8 kB. The format can still
change, and the newest acknowledged transaction can be lost to
[journal damage](q6-q7-outcome.md#policy). The owner accepted the [checksum
coverage](format1.md#checksum-coverage) correction and [amendment
A1](format1.md#a1-review-follow-up) before this stage began. The [production
roadmap](roadmap.md#production-roadmap) separates the disposable USB trial
from long-duration and physical power-loss qualification. See the [work
checklist](TODO.md) for milestone scopes and the [production readiness
checklist](production-readiness.md) for open gates.

## Licensing and contributions

AstraFS is dual-licensed under `GPL-2.0-only OR Apache-2.0`. Recipients may
choose either [GNU GPL version 2 only](LICENSE-GPL) or
[Apache License 2.0](LICENSE-APACHE). Contributions must be available under
both alternatives so that recipients retain this choice.

Read the [source header and documentation rules](AI_AGENT_RULES.md) before
contributing.

## Start here

**AstraFS needs a 64-bit target.** The core does not compile for any other.
CI builds it without an operating system for x86-64, AArch64 and RISC-V 64, and
[runs tests](#risc-v) on native Linux of all three.

Run the workspace tests on Linux with stable Rust from the repository root.
Cargo fetches the Linux adapter dependencies. The core and simulator remain
independent of FUSE. Kernel mount tests run [separately](linux.md#verification).

```sh
cargo test --workspace
```

- [Core](../core/src/lib.rs) provides a fixed-block I/O contract, checked geometry,
  CRC32C, a canonical header codec, guarded format and read-only probe. Header
  operations reuse one caller-supplied 4 KiB scratch buffer. The core forbids
  unsafe Rust and requires neither heap allocation nor an OS.
- [Free-space management](allocator.md) covers the usable range, caller-owned
  storage, alignment, exact reservations and release semantics.
- [B+ trees](btree.md) support ordered metadata, range scans and read-only
  lookup of free runs by address or size.
- [Inodes and file mappings](metadata.md) cover the rooted namespace, raw
  byte names, hard links, sparse growth, truncation and block reclamation.
- [Transactions and journal](journal.md) describe how to stage data and
  metadata, commit, handle ambiguous failures and replay a complete block set.
- [Filesystem recovery](recovery.md) covers validated reopen, interrupted
  recovery and the separate operation for repairing a degraded v0 header.
- [File operations](files.md) cover handles, namespace updates, sparse I/O,
  data initialization, commit limits and group-wide synchronization.
- [Simulator](../platform/simulator/src/lib.rs) separates pending writes from durable
  bytes. Its operation trace and explicit fault positions make failures reproducible.
  This synchronous test interface leaves future Linux I/O scheduling open.
- [Linux](linux.md) provides regular-file block I/O, read-only inspection,
  an owner-only FUSE mount and a command-line interface.
- [Volume format and crash model](v0.md) specifies the byte layout,
  selection rules, durability assumptions and expected failure outcomes.
- [Format 2 design](format1.md) proposes the next on-disk layout: dynamic
  metadata, data outside the journal, data digests, POSIX attributes, feature
  flags and migration. Its decisions are recorded. It is provisional until its
  [freeze conditions](format1.md#implementation-plan) hold.
- [Format 2 checksum coverage vectors](format1-crc.md) give fixtures,
  reference values and negative cases for the accepted coverage correction,
  the XXH64 digest vectors of amendment A1, and the epoch and install floor
  vectors of the tail.
- [Format 2 provisional codecs](format2-codecs.md) map each META2a
  structure to its tests, fuzz target and deferred checks, and record the
  goldens, the independent checker and three confirmed rules. The codecs
  mount nothing and freeze nothing.
- [Format 2 mkfs and journal 5](format2-journal.md) record META2b: the
  formatter, writer, checkpoint and recovery, their test coverage, costs,
  memory, the behavior after journal damage and findings for review.
- [Format 2 tree traversal and allocation](format2-trees.md) records
  META2c.1: the coherent view, the walks, the allocator's rules, their
  tests, costs and limits, and the open points for review.
- [Format 2 inode and directory trees](format2-namespace.md) record
  META2c.2: splits and merges, the namespace operations, their budgets,
  tests, costs and the owner's decisions.
- [Format 2 file mappings](format2-mappings.md) record META2c.3: reads,
  writes, copy on write, unwritten blocks, holes, the mapping query, their
  budgets, tests, costs, limits and the points for review.
- [Format 2 orphans](format2-orphans.md) record META2c.4: the states of an
  unlinked or shortened file, open references, long truncates, the reclaimer,
  their budgets, near-full groups, tests, costs and the points for review.
- [Format 2 FSCK](format2-fsck.md) records META2c.5: the rules of the offline
  checker with a test for each, its memory, the summary repair, the golden
  images and the stack ceilings.
- [Format 2 crash qualification](format2-crash.md) records META2c.6: crashes of
  real operations at each barrier, one-block faults, long random histories, the
  deterministic limits, the bug it found and what CI runs.
- [Format 2 Linux mount](format2-mount.md) records META2c.7: how to use the opt-in
  mount, its warnings, durability, memory limits, errors, recovery reports, tests,
  later corrections, fstests results and timings.
- [Owners, modes, times and file types](posix1.md) record AFS-POSIX1: who decides about
  access, atomic changes, the times of each operation, FIFOs, sockets and devices, older
  images, tests, fstests, costs and limits.
- [Reclamation, adoption and exact free space](format2-fix3.md) records
  AFS-META2c-FIX3: five findings, what the unchanged code did, the
  corrections with their tests, and what the first `statfs` of a large
  group costs.
- [Metadata CPU time and the first `statfs`](metaperf1.md) records
  AFS-METAPERF1: a faster CRC32C and bitmap check in safe Rust, paired
  timings of both builds, and the P1 study of requests beside a first count.
- [A core for a kernel driver](kcore1.md) records AFS-KCORE1a: a lookup that returns
  to its host for each read, its contract, stacks in bytes, a compile-only probe with
  the flags of a Linux tree, and the steps that remain. AFS-KCORE1b follows in the same
  record: commits without lists on the stack and without a recursive sort.
- [File data integrity and the commit order](integrity1.md) records
  AFS-INTEGRITY1: the three modes, tests of damaged file data from end to end,
  the offline scrub, the cost of XXH64 and of both commit orders, and a verdict
  for each gate. The defaults stay: integrity off, two flushes.
- [Format 2 restart model](format1-model.md) gives the assumptions,
  transitions, results and counterexamples of the small state model behind
  the replay rules of amendment A1, and its extension to the decided rules
  with tail faults.
- [Q6 and Q7: decision and evidence](q6-q7-outcome.md) records the owner's
  policy for journal damage, the chosen mechanism and the searches that
  support it. The next two papers led to it.
- [Q6 feasibility across interrupted recoveries](q6-feasibility.md)
  analyses whether ordinary journal blocks can meet the accepted policy
  across unbounded interrupted recoveries, and the premises that decide it.
- [Q6 and Q7 decision paper](q6-q7-decision.md) compares independent
  commit evidence with redundancy for journal damage after acknowledgement
  and proposes a tail-fallback table. No tested candidate meets the accepted
  policy under faults in two restart intervals. It ranks them only under a
  conditional guarantee and approves nothing.

## Verification

[Linux CI](../.github/workflows/linux.yml) checks the Rust source headers and the
license declared by each workspace package. It also checks the
[unsafe policy and Linux dependencies](harden4.md#enforcement-and-evidence).
It tests allocator, tree, metadata, journal, recovery, file and Linux group examples,
including three expected compile failures that exercise borrowing rules.
It checks PERF1 traffic and the mounted workload without speed thresholds,
and that mounted `fdatasync` does the same image work as `fsync` ([PERF6](perf6.md)).
The PERF2 job tests experimental group publication and every write prefix
in the measured crash traces. The PERF3 job checks cache state, read
accounting, queue comparisons and reopened file contents. The PERF4
job verifies all five loads, producer counts, sync boundaries and the
ordered barrier trace for each trial. The CONC3 job runs its own three
policies together and checks registration order and producer maxima.
The READ1 job builds the example with counters absent and enabled, each
with and without the deferred-admission candidate. It checks all four
identities and runs the library and mounted suites with the candidate.
Then it runs two balanced smoke pairs and checks their pair coverage.
It checks the syntax and source headers of the [fstests harness](fstests1.md#harness-design),
which needs root and does not run in CI. It compares every block the
[format 2 codec](format2-codecs.md) tests write with an
[independent Python encoder](../tools/format2_vectors.py). It unpacks the
[golden images](format2-fsck.md#golden-images) with [another
script](../tools/format2_golden.py), and fails if the measured
[stacks of format 2](format2-fsck.md#stack-ceilings) grow. A job of its own runs the
[long crash tests](format2-crash.md#what-runs-where).
These checks run on pull requests and pushes to main.

```sh
cargo fmt --all -- --check
cargo check -p astrafs-core --no-default-features
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

To build the portable library for a bare-metal target, install its Rust target
and run the following commands. CI also builds for `aarch64-unknown-none`
and `riscv64gc-unknown-none-elf`. These builds do not execute target code. The
native jobs below do.

```sh
rustup target add x86_64-unknown-none
cargo build -p astrafs-core --no-default-features --target x86_64-unknown-none
```

### RISC-V

There are two kinds of evidence for 64-bit RISC-V, and they are not the same:

- **Cross-build.** Linux CI compiles the core for `riscv64gc-unknown-none-elf` on x86-64. Nothing runs.
- **Native execution.** A [pilot job](../.github/workflows/riscv.yml) builds and runs tests on a RISC-V board with
  Ubuntu 24.04, on pushes to main and on pull requests from this repository. It uses stable Rust in release mode with debug
  assertions and overflow checks, as the AArch64 jobs do.

The pilot runs all tests of the core, and the simulator suites `format2` (formatter, journal, recovery) and
`format2_orphans`. It fails unless its log has a passing result for each suite and for named tests of known CRC32C values, bitmap
accounting, recovery in both commit orders and the F8b case of [FIX3](format2-fix3.md#f8b-and-the-next-inode-number). It also checks that the
machine, the compiler and a test executable are RISC-V. A Python script checks the golden images there,
without AstraFS code.

A second small job runs `format2_resume` and `format2_commits`, the lookups and commits of [KCORE1](kcore1.md).

**Not covered:** other suites of the simulator, the crash matrix, the Linux adapter, any mount, format 1 beyond
the tests of the core, and performance. The board has no vector or bit manipulation extension that Linux
reports, so code for such extensions would not run there. The [checklist](TODO.md#portability) has the deferred work.

## Project map

Three crates share the stable workspace. The [test workspace](harden3.md#evidence)
keeps nightly instrumentation separate.

| Area | Working through AFS-READ1 | Planned |
| --- | --- | --- |
| `core/` | device, checksum, header, volume, allocator, btree, inode, directory, file extents, transaction, journal, recovery, header repair, file operations, paged catalog, incremental updates, shared positional reads, storage groups, offline diagnosis and repair; [provisional format 2 codecs](format2-codecs.md) | [format 2](format1.md): dynamic metadata, data digests, POSIX attributes; later snapshots |
| `platform/` | simulator, Linux file images, FUSE read workers, parallel group writers, [performance experiments](../platform/linux/examples/perf/main.rs), [read handoff comparison](../platform/linux/examples/read1/main.rs) | yarm |
| `fuzz/` | header, compact and paged catalogs, recovery, incremental publication, grouped repair, format 2 codecs, tree walks, names, files, orphans, whole-volume checks and histories with crashes | broader metadata graphs |
| Management | [Unified image CLI](../platform/linux/src/cli.rs), `astrafs-linux` compatibility and [Linux helpers](management.md#compatibility-gate) | device and boot qualification |
| `tests/` | File, metadata, tree, allocator, crash, corruption, group isolation and concurrent reader and writer tests | sustained pressure and cancellation |

The [pre-Linux review](pre-linux1-review.md) records CORE7 device traffic.
The [work checklist](TODO.md) tracks remaining Linux semantics, cross-group
coordination, metadata scaling and performance measurements.
