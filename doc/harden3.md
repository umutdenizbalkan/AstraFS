# AFS-HARDEN3

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

This page records HARDEN3 on the original compact catalog. See
[CORE8](core8.md#bounds-and-recovery) for the current defaults, page
limits and additional coverage target.

This pass bounds the work of inspecting or reopening a v0 snapshot. It
keeps the one-block catalog, commit order and successful recovery behavior.
Continue to use private, disposable images.

## Admission limits

Use [`RecoveryLimits`](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/recovery/limits.rs) with
[`journal::inspect_with_limits` or `Journal::recover_with_limits`](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/journal.rs).
[`FileSystem::reopen_with_policy`](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/fs.rs) also takes a predicate
for platform checks on the validated snapshot. On Linux, set the limits
once with [`Workspace::set_recovery_limits`](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/workspace.rs)
to apply them to both inspection and writable reopen.

At HARDEN3 the entry points and CLI used `RecoveryLimits::V0`. Each limit is
inclusive. The independent ceilings below come from packing records into
one block. They cannot all be reached together.

| Field | Default | What counts |
| --- | ---: | --- |
| `redo_images` | 251 | All pending payloads, including the catalog. A clean journal needs zero. |
| `inodes` | 83 | 48-byte records including the root |
| `entries` | 222 | Directory entries, including each hard link, at least 18 bytes each |
| `name_bytes` | 3996 | Sum of raw name lengths, excluding the 17-byte entry prefixes |
| `mappings` | 99 | 40-byte file extents |
| `free_runs` | 249 | 16-byte free extents |
| `directory_depth` | 82 | Parent edges to root, with root at depth zero |

The [decoder](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/core/src/metadata/recovery.rs) reserves 96 bytes for the
catalog prefix and four for CRC32C. It checks counts by dividing the
remaining space by each record width before multiplying. A separate scan
checks name lengths against the space left after reserving all minimum
record widths. No index construction starts until these checks pass.
Larger caller limits cannot bypass format checks or increase caller
storage. The core uses no heap. Linux allocates fixed buffers before
reading the image, including 251 replay blocks (1,028,096 bytes).

The index maps disk IDs to dense local slots. Link counts accumulate once
per name. A nonrecursive walk caches directory depths, marks the active
path to detect cycles and follows each directory's parent at most once.
Each of the link, depth and path arrays has 83 byte-sized slots. A single
ordered pass checks the per-file block totals. Descriptor duplicate checks
and physical overlap checks still use pairwise scans bounded by the
record limits. Neither sparse file length nor device capacity determines
a loop count. Clearing caller-owned storage still costs time proportional
to the buffers the caller supplies.

## Failure and retry

A fresh inspection or reopen asks for capacity and reads two headers and
two journal controls. A valid clean snapshot adds one catalog read. A
pending transaction over the redo budget stops after the controls.
Otherwise validation rereads the descriptor and reads at most one block
per declared payload. The redo budget bounds payload I/O. The initial
control parser always validates the fixed-size descriptor against the
on-disk slot capacity.

`RecoveryError::LimitExceeded { resource, limit, observed }` reports the
first excess encountered. A partial sum or path may suffice. The rest of
the image can still be invalid. Discard private buffer contents. The
journal remains retryable with a larger budget, with no writes or flushes
on refusal. A storage shortage, invalid catalog, platform rejection or I/O
failure retains its own [error path](recovery.md#validation-rules).

These settings apply at admission only. Later edits may produce a valid
image that exceeds a custom budget on the next open. Use the defaults to
admit all supported v0 snapshots. Low-level `Journal::replay` handles raw
block transactions and has no filesystem admission policy.

## Evidence

- [Simulator tests](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/simulator/tests/recovery.rs) exercise exact
  and one-below limits, equal inspection and recovery traces, retry with
  the same journal, a full catalog with 215 links to inode `u64::MAX`,
  depth 59 in both ID orders and a disconnected cycle.
- [Linux image tests](../platform/linux/tests/images.rs) check a pending
  transaction against both APIs and count every read, write and flush.
  [Short transfer tests](../platform/linux/src/image/tests.rs) interleave
  another descriptor after byte 128. A visible overwrite produces a mixed
  read that is rejected. A length change during a write also ends the
  session. Earlier bytes may already have changed.
- The [coverage-guided tests](../fuzz/fuzz_targets) use synthetic inputs.
  `header` checks slice lengths, canonical encoding, bit damage and
  checksummed field errors. `catalog` uses an independent encoder for a
  directory and a sparse file, varying byte names, offsets, clipped tails,
  known invalid records and admission limits on clean and pending images.
  `recovery` cuts power around commit and replay operations, checks the
  expected old or new namespace and data, then verifies a second clean
  reopen without writes. Only simulator bytes survive a power cut.

The separate test workspace keeps the instrumentation runtime out of
the stable core and Linux builds. To repeat the Linux CI smoke run from
the repository root, use a Linux host with a C++ compiler.

```sh
rustup toolchain install nightly --profile minimal
cargo +stable install cargo-fuzz --locked --version 0.13.2
cargo +stable fmt --manifest-path fuzz/Cargo.toml -- --check
cargo +stable clippy --manifest-path fuzz/Cargo.toml --locked --bins -- -D warnings
for target in header catalog recovery
do
  cargo +nightly fuzz run "$target" -- -runs=4096 -max_len=4097 \
    -len_control=0 -seed=13 -timeout=10 -rss_limit_mb=1024
done
```

Local corpora affect future inputs even with a fixed seed. Preserve any
failure as a small deterministic regression before relying on a fix.
The local HARDEN3 run used 16,384 executions per target with AddressSanitizer
and leak detection disabled because the host restricts process tracing.
CI uses the runner's sanitizer defaults.

## Remaining scope

Short runs cover a subset of v0 states. Keep the
[production gate](production-readiness.md#image-integrity-and-recovery)
open for longer campaigns, additional graphs and independent evaluation.
Advisory locks and timestamp checks can miss concurrent same-size edits
during a write or within a timestamp tick. A fresh immutable copy remains
necessary for stable inspection if another process can change the backing
file. Multi-page metadata will need new limits on pages visited, graph
depth, aggregate bytes and repeated references before CORE8 can reuse
these guarantees.
