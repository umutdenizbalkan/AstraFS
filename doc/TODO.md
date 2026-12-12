# AstraFS work checklist

Checked items are implemented and verified on this branch. They can still be
under review. Keep partial work open and record the remaining part explicitly.
See the [update rule](AI_AGENT_RULES.md#work-checklist).

## Foundation and metadata

- [x] **AFS-CORE1** — Build the portable Rust core, 4 KiB block interface,
  [v0 headers](v0.md), CRC32C, guarded format and read-only probe. Exercise
  power cuts, I/O errors and torn writes in the [simulator](../platform/simulator).
- [x] **AFS-POLICY1** — Adopt the dual license, canonical source header and
  [agent rules](AI_AGENT_RULES.md). Check headers and package licenses in CI.
- [x] **AFS-CORE2** — Implement the [in-memory extent allocator](allocator.md).
  Protect both superblocks and compare free-space operations with a bitmap.
- [x] **AFS-CORE3** — Build the [in-memory B+ tree](btree.md) for ordered
  metadata and [check read-only address and size queries](../core/tests/btree.rs)
  against CORE2.
- [ ] Replace linear free-space searches and extent-table shifts with coordinated
  address and size indexes. Preserve alignment, accounting, coalescing and
  failure semantics. Compare actual allocation decisions with CORE2.
- [ ] Track allocation ownership and reuse generations. Reject stale releases
  and releases from the wrong owner or volume.
- [x] Reserve journal and metadata blocks in a fresh group. Encode a compact
  [catalog](journal.md#metadata-catalog) with the allocation map and verify
  its bytes after a committed update.
- [x] Reopen the [compact catalog](recovery.md) using its verified allocation
  map without inferring free space from geometry.
- [ ] Extend the experimental single-block catalog to checksummed metadata
  pages and durable roots.
- [x] **AFS-CORE4** — Implement [volatile inode records](../core/src/metadata.rs),
  nonzero 64-bit identities and B+ tree lookup. Evaluate fixed and variable
  records in the [metadata guide](metadata.md#representation-choices).
- [x] Map logical byte offsets to [physical extents](../core/src/metadata/extent.rs).
  Verify sparse growth, hidden tails, truncation and reclamation against a
  [block model](../core/tests/metadata_model.rs) and exercise initialization
  failures in the [simulator](../platform/simulator/tests/metadata.rs).
- [x] Implement [directory entries](../core/src/metadata/directory.rs), ordered
  lookup, hard links and updates. [Test](../core/tests/metadata.rs) cycle
  prevention and capacity failures. Evaluate inline storage and hashing.
- [ ] Measure compact inline directories, variable records and indexed or
  hashed name lookup against CORE4's sorted tables. Include adversarial
  collisions, memory cost, update cost and ordered scans.

## Transactions, recovery and operations

- [x] **AFS-CORE5** — Implement [transaction states and commit order](journal.md)
  and a bounded [single-group journal](../core/src/journal.rs). Commit a
  declared set of data and metadata blocks atomically under the simulator
  fault model. Test [block replay and repeated interruption](../platform/simulator/tests/journal_crash.rs).
- [x] **AFS-CORE6** — [Recover a live namespace](recovery.md). Verify inode
  identities, names, links, mappings and the complete free/allocated partition
  in [private storage](../core/src/metadata/recovery.rs) before publication.
  Test [corruption and repeated recovery](../platform/simulator/tests/recovery.rs)
  and [interrupted installation](../platform/simulator/tests/journal_crash.rs).
- [x] [Repair a degraded header explicitly](recovery.md#explicit-repair).
  Keep probe read-only and [exercise both copies](../platform/simulator/tests/header_repair.rs)
  under torn writes, power loss and I/O errors.
- [x] **AFS-CORE7** — Implement [file and directory operations](files.md),
  open handles across rename and unlink, and explicit group synchronization.
  [Read and write](../core/src/fs/io.rs) sparse files, initialize recycled
  storage and update clipped tails in place. Include the current catalog in
  every transaction, even data-only overwrites. Verify [file semantics](../platform/simulator/tests/files.rs)
  and [crash outcomes](../platform/simulator/tests/files/crash.rs).
- [ ] Support writes larger than a single journal transaction. Define short
  write and error semantics before splitting a request across commits.
- [ ] Coordinate concurrent readers and writers. Exercise conflicting metadata
  updates, space allocation and reclamation under contention.

## Platforms, tools and verification

- [ ] **AFS-LINUX1** — Integrate Linux first. Implement mount, unmount, block
  I/O and writeback. Validate on disposable images before real-device testing.
- [ ] Provide userspace tools for formatting (`mkfs`), inspection, consistency
  checking (`fsck`) and benchmarking.
- [ ] Extend shared crash, concurrency and corruption tests beyond headers.
  Include reordered writeback, partial-sector persistence, correlated damage
  and validation against real OS caches and storage behavior.
- [ ] **AFS-PERF1** — Establish reproducible throughput, latency and scaling
  baselines, identify bottlenecks and compare subsequent optimizations.
- [ ] Reuse the portable core in a YARM userspace filesystem server. Validate
  native mount and I/O. Booting YARM from AstraFS on NVMe and eventually
  developing YARM there remain long-term goals.

## Later design and performance work

These are directions to evaluate. Proposed sizes and mechanisms remain open
until measurements and compatibility tests support a decision.

- [ ] Partition work into independent storage groups with concurrent allocation,
  per-group circular journals, cross-group ordering and parallel recovery.
- [ ] Make `fsync` dependency-aware so unrelated operations can proceed.
- [ ] Evaluate adaptive extent sizes for small, medium and large I/O, starting
  with 4 KiB, 64 KiB–1 MiB and 2–256 MiB. Evaluate packed small files.
- [ ] Add selective copy-on-write, reflinks and snapshots with safe sharing
  and reclamation.
- [ ] Publish atomic directory generations.
- [ ] Evaluate I/O quality of service and asynchronous paths for NVMe,
  Linux `io_uring` and GPU-oriented workloads.
- [ ] Evaluate optional LZ4 and Zstandard compression and Linux integration
  with `fscrypt` and `fs-verity`.
