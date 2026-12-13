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
- [ ] Define checksummed, versioned metadata pages and durable roots. Reserve
  metadata blocks, persist allocation state and reopen without inferring free
  space from geometry. Keep the format experimental until tested.
- [ ] **AFS-CORE4** — Add 64-bit inode identifiers, inode records and lookup.
  Evaluate variable-sized inode records.
- [ ] Map logical file offsets to physical extents. Support growth, holes,
  truncation and reclamation.
- [ ] Implement directory entries, name lookup and updates. Evaluate inline
  storage for small directories and hashing for larger ones.

## Transactions, recovery and operations

- [ ] **AFS-CORE5** — Define transaction states, commit order and a single-group
  write-ahead journal. Make multi-step data and metadata updates atomic.
- [ ] **AFS-CORE6** — Recover after interrupted commits, verify metadata and
  allocation consistency, and test repeated replay. Define explicit repair
  behavior for damaged redundant metadata while keeping probe read-only.
- [ ] **AFS-CORE7** — Implement filesystem operations including file creation,
  open, read, write, rename, unlink and synchronization.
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
