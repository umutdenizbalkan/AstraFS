# AstraFS

Behold, another target for your mockery: yet another filesystem written in Rust. It brings me immense joy to toss fresh fuel on the fire and supply you with brand-new ammunition to roast—before we even get to the benchmarks. Now that we have the obligatory Rust jokes out of the way, here is what AstraFS actually does...

AstraFS is an independent Rust filesystem engine. Linux is the first OS target.
A future YARM userspace server should be able to reuse the same core.

**Goal.** The long-term goal is an in-kernel Linux filesystem. It should
be fast, safe on corrupted or hostile images and strong enough for
mainline review. The [mainline track](roadmap.md#mainline-track) gives
the steps.

**Status.** AstraFS is experimental. Use private, disposable images only.
It has one engine, [format 2](format1.md), whose layout is **provisional and not
frozen**: a later version may refuse an image of today. It mounts regular-file
images through FUSE. Owners, modes, times and all file types are stored. File data
has digests only if the image was made with them, and the default is without. No kernel code exists.

**Older images.** The formats before format 2 were [retired](kcore1.md#kcore1c1-format-2-alone) on 2026-12-30.
No command reads, repairs, mounts or converts one. Each names the version that it
found and changes nothing. The [last revision with the old engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a) stays in the history.

## Try it

Use Linux with stable Rust and FUSE 3, as an ordinary user. Creation and mounting need the option
`--experimental-format2`, because the format can change.

```sh
cargo build --locked -p astrafs-linux --bins
afs=target/debug/astrafs
work=$(mktemp -d) && mkdir "$work/mnt"
$afs format "$work/demo.afs" 65536 --experimental-format2
echo "fusermount3 -u '$work/mnt'"                                # prints the command that unmounts
$afs mount "$work/demo.afs" "$work/mnt" --experimental-format2    # runs until the unmount
$afs check "$work/demo.afs"
```

The mount keeps its terminal busy. Use the volume from a second one, at the path that `echo` printed. That terminal does not know `$work`, so
paste the whole printed command there to unmount. The first one then goes on with the check.

- [The commands](management.md): `astrafs`, `mkfs.astrafs` and `fsck.astrafs`, their exit codes, and what each refuses.
- [The mount](format2-mount.md): options, durability, memory limits, errors and tests.
- Device formatting and boot-time checks are not supported.

## Records of format 2

[AFS-FORMAT1](format1.md) designs format 2, the candidate for a format freeze.
Metadata lives in trees on disk that are loaded on demand. File data stays out of the
journal and can have a digest per 4 KiB block. Inodes store POSIX attributes. The
design lists byte layouts, limits, crash states and pre-registered
performance guardrails. The owner recorded its
[decisions](format1.md#decisions) on 2026-12-18. On 2026-12-21 the owner
accepted the [checksum coverage](format1.md#checksum-coverage) correction,
with its [reference vectors](format1-crc.md), and [amendment
A1](format1.md#a1-review-follow-up): XXH64 data digests, refusal of chain
conflicts, an epoch that retires discarded history and an install floor that
covers installation ([A1 decisions](format1.md#a1-decisions)). A [restart
model](format1-model.md) checks the restart rules. The owner decided the
policy for journal damage (Q6) and the tail fallback (Q7) on 2026-12-25: two
copies of every tail, a repair of a lost copy and a refusal on evidence of a
gap ([record](q6-q7-outcome.md)). The [freeze
conditions](format1.md#implementation-plan) list what remains. Q8, retaining or rereading images during
recovery, was decided on 2026-12-21: retention, one group at a time, with a
typed resource error and no fallback.

The [mainline track](roadmap.md#mainline-track) has its [fstests
baseline](fstests1.md). The FORMAT1 implementation stages have begun: META2a's
[provisional codecs](format2-codecs.md) encode and decode format 2 blocks, and
META2b adds a [formatter and journal 5](format2-journal.md) in the simulator.
META2c.1 adds [tree traversal and group allocation](format2-trees.md),
META2c.2 [inode and directory trees](format2-namespace.md) that grow and
shrink, META2c.3 [file contents and mappings](format2-mappings.md), and
META2c.4 [orphans, long truncates and reclamation](format2-orphans.md).
META2c.5 [checks whole volumes](format2-fsck.md) offline and stores eleven golden images. META2c.6 [crashes
the real operations](format2-crash.md) at every write and flush. META2c.7 adds an
[opt-in Linux mount](format2-mount.md) for experiments. AFS-POSIX1 [stores owners,
modes and times](posix1.md) there and adds FIFOs, sockets and device nodes. AFS-KCORE1a makes a first
[lookup resumable](kcore1.md) for a later kernel driver, and AFS-KCORE1b lowers the
[stack of a commit](kcore1.md#kcore1b-a-commit-without-lists) from 9.8 to 2.0 kB. AFS-KCORE1c.1 [leaves format 2
as the only engine](kcore1.md#kcore1c1-format-2-alone), and AFS-KCORE1c.2 [compiles it with a
kernel's flags](kcore1.md#kcore1c2-the-kernels-flags). AFS-KCORE1d brings [every operation on names
below 4,096 bytes of stack](kcore1.md#kcore1d-paths-and-names-in-little-stack). The format can still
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
independent of FUSE. Kernel mount tests run [separately](format2-mount.md#tests).

```sh
cargo test --workspace
```

- [Core](../core/src/lib.rs) provides a fixed-block I/O contract, checked geometry,
  CRC32C and [format 2](../core/src/format2.rs). It forbids
  unsafe Rust and requires neither heap allocation nor an OS.
- [Simulator](../platform/simulator/src/lib.rs) separates pending writes from durable
  bytes. Its operation trace and explicit fault positions make failures reproducible.
- [Commands](management.md) for private images, and the [Linux mount](format2-mount.md).
- [Format 2 design](format1.md) specifies the on-disk layout: dynamic
  metadata, data outside the journal, data digests, POSIX attributes and feature
  flags. Its decisions are recorded. It is provisional until its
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
  record: commits without lists on the stack and without a recursive sort. So do AFS-KCORE1c.1, format 2 alone,
  AFS-KCORE1c.2, its compile with a kernel's flags and what the objects show, and AFS-KCORE1d, tree paths and
  names in less than 4,096 bytes of stack.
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

### Records of the retired formats

These describe engines that are no longer in the source. Their measurements and decisions stay as evidence,
and their source links go to [`f8af307`](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a).

- Formats: [v0 header](v0.md), [allocator](allocator.md), [trees](btree.md), [metadata](metadata.md),
  [journal](journal.md), [recovery](recovery.md), [file operations](files.md), [CORE8 paged](core8.md) and
  [CORE9 incremental](core9.md) catalogs, [groups](group1.md), [restart contract](crash-contract.md),
  [FSCK1](fsck.md), [repair](repair.md).
- The old mount: [LINUX1](linux.md), [LINUX2](linux2.md), [CONC1](conc1.md), [CONC2](conc2.md), [CONC3](conc3.md),
  [HARDEN1](hardening.md), [HARDEN2](harden2.md), [HARDEN3](harden3.md), [HARDEN5](harden5.md), the [review before
  LINUX1](pre-linux1-review.md) and the [baseline of fstests](fstests1.md).
- Measurements: [PERF1](perf1.md), [PERF2](perf2.md), [PERF3](perf3.md), [PERF4](perf4.md), [PERF6](perf6.md),
  [READ1](read1.md), the [comparison with XFS](xfs-review.md). Version 3 stays the reference of the registered [timed
  limits](format1.md#timed-limits), with a [pinned build of its own](format2-mount.md#the-reference-v3).

## Verification

[Linux CI](../.github/workflows/linux.yml) runs these jobs on pull requests and pushes to main:

- `core`: source headers, licenses, the [unsafe policy and Linux dependencies](harden4.md#enforcement-and-evidence), formatting,
  Clippy, API documentation, the debug workspace tests, the helpers with util-linux and systemd, and builds without an operating system. It compares
  every block of the [codec](format2-codecs.md) tests with an [independent Python encoder](../tools/format2_vectors.py), unpacks the
  [golden images](format2-fsck.md#golden-images) with [another script](../tools/format2_golden.py), and checks the scripts of the
  [fstests harness](fstests1.md#harness-design), which needs root and does not run in CI.
- `core-format2`: the journal matrix in release, and the [stack ceilings](format2-fsck.md#stack-ceilings).
- `fuzz` and four `fuzz-format2` jobs: the separate workspace, and [15 targets](format2-codecs.md#fuzzing).
- Three `format2-crash` jobs: the [long crash tests](format2-crash.md#what-runs-where).
- Five `format2-mount` jobs: [real mounts](format2-mount.md#tests) as an ordinary user and as root, and one run of the
  matched workloads without thresholds.
- Three `aarch64` jobs: the core, the simulator, the checker and the mount.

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
`format2_orphans`. Of `format2_files` it runs a selection: the module `integrity` and the tests of a lost file block. It fails unless its log has a passing result for each suite and for named tests of known CRC32C values, bitmap
accounting, recovery in both commit orders and the F8b case of [FIX3](format2-fix3.md#f8b-and-the-next-inode-number). It also checks that the
machine, the compiler and a test executable are RISC-V. A Python script checks the golden images there,
without AstraFS code.

A second small job runs `format2_resume` and `format2_commits`, the lookups and commits of [KCORE1](kcore1.md).

**Not covered:** the rest of `format2_files`, other suites of the simulator, the crash matrix, the Linux adapter, any mount and performance. The board has no vector or bit manipulation extension that Linux
reports, so code for such extensions would not run there. The [checklist](TODO.md#portability) has the deferred work.

## Project map

Three crates share the stable workspace. The [test workspace](harden3.md#evidence)
keeps nightly instrumentation separate.

| Area | Working | Planned |
| --- | --- | --- |
| `core/` | Device traits, checksum, [format 2](format2-codecs.md): codecs, journal, recovery, trees, allocator, names, files, orphans, checker, summary repair, resumable lookup | [Kernel-facing core](kcore1.md#what-comes-next), xattrs; later snapshots |
| `platform/` | Simulator, Linux file images, FUSE mount, [matched workloads](../platform/linux/examples/matched/run.sh) | yarm |
| `fuzz/` | Codecs, tree walks, names, files, orphans, whole-volume checks and histories with crashes | Attributes |
| Management | [Commands](../platform/linux/src/cli.rs) and [Linux helpers](management.md#the-linux-helpers) | Device and boot qualification |

The [work checklist](TODO.md) tracks remaining Linux semantics, cross-group
coordination, metadata scaling and performance measurements.
