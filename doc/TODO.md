# AstraFS work checklist

Checked items are implemented and verified on this branch. They can still be
under review. Keep partial work open and record the remaining part explicitly.
See the [update rule](AI_AGENT_RULES.md#work-checklist).

The [Linux guide](linux.md) describes the first working mount. See
[Linux integration](#linux-integration) for remaining checks and the
[pre-Linux review](pre-linux1-review.md) for baseline device traffic.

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
- [ ] Coordinate concurrent readers and writers. Define a consistent read
  view and lock order across directories, inodes, allocator and journal.
  Add shared contention tests for lookup, cross-directory rename, truncate,
  allocation, reclamation and commit. Check deadlocks, starvation, stale
  completions and cancellation at each wait point.

## Linux integration

- [x] Review CORE7 before Linux integration. Record [simulator I/O counts,
  current guarantees and gaps](pre-linux1-review.md). Hardware timing remains open.
- [x] **AFS-LINUX1** — Mount disposable regular files through
  [Linux FUSE](linux.md) with write-through and opt-in writeback.
  [Test both modes](../platform/linux/tests/mounted.rs) using a real Linux
  kernel, including unmount, remount, space exhaustion and daemon loss.
- [x] **AFS-HARDEN1** — Check Linux limits before replay, stop on observed
  image changes, test backing errors and partial persistence, and implement
  sparse seeks. See the [results and limits](hardening.md).

### Image access and inspection

- [x] Implement the [regular-file device](../platform/linux/src/image.rs).
  Check signed offsets, geometry, size changes, locking and fresh creation.
  Use positional whole-block transfers and durable flushes. Reject device nodes.
- [x] Separate [read-only inspection](../core/src/journal.rs) from replay and
  repair. Report pending recovery. Verify clean, degraded, unsupported,
  corrupt and interrupted images without writing or flushing.
- [x] [Compare image bytes with the simulator](../platform/linux/tests/images.rs)
  after file I/O and rename. Test process exit after sync and interrupted replay.
- [x] Inject short transfers, zero progress, EINTR, partial-write EIO and
  errors after real syncs in [descriptor tests](../platform/linux/src/image/tests.rs).
  Verify replacement and space ownership after reopening at each barrier.
- [x] Check [journal capacity and logical file sizes](hardening.md#image-admission)
  before replay. Preserve read-only inspection of incompatible snapshots.
- [ ] Exercise kernel-originated delayed backing errors and failed syncs with
  unknown persistence on a controlled fault-injection backend.

### First writable mount

- [x] Define [single-user mount restrictions](linux.md#image-ownership-and-recovery).
  Use advisory locks, owner-only FUSE access and a separate empty mountpoint.
- [x] Exercise 512 deterministic mutations of headers, controls, log payloads
  and a pending catalog, including recomputed checksums. Check bounded reads
  and zero installation on rejected transactions in the [image tests](../platform/linux/tests/images.rs).
- [x] Stop on visible external edits and [verify EIO at file and directory
  sync and failed shutdown](../platform/linux/tests/mounted.rs) in both modes.
- [ ] Extend the corpus with coverage-guided fuzzing, races during transfers
  and hostile-image resource limits before considering untrusted inputs.
- [x] Map Linux inode IDs, attributes, offsets and access modes in the
  [adapter](../platform/linux/src/mount.rs). Track lookup references, open
  files and directory snapshots separately. Serialize requests, reserve
  final-close capacity and test unlink, replacement, dup and daemon loss.
- [x] Negotiate a safe request size for misalignment and the catalog slot.
  Test both sides of the [limit](../platform/linux/src/mount/tests.rs),
  sparse writes, partial pages and full volumes.
- [x] Specify [persistence and error behavior](linux.md#durability-and-request-limits).
  Verify file, data-only and directory sync, two-parent rename, clean
  shutdown and remount. Separate flush, release and durability requests.
- [ ] Test interrupted Linux requests during cross-parent replacement,
  lost replies, forced unmount under load and lookup/forget races.

### Writeback and wider Linux behavior

- [x] Verify write-through and writeback with partial-page writes through
  a write-only open, truncate, sparse growth and ENOSPC by sync. Document
  the [initial operation and errno matrix](linux.md#linux-behavior).
- [ ] Stress shared mmap, cache invalidation, truncate races, delayed EIO
  and error delivery during sync and teardown.
- [x] [Test exclusive creation, competing small appends, no-replace rename
  and unsupported exchange](../platform/linux/tests/mounted.rs). Test precise
  write-through sparse seeks and the conservative writeback fallback before
  sync, after sync and after remount.
- [ ] Test larger appends across request boundaries, symlinks and loops,
  `O_TMPFILE` and hole punching. Check unsupported operations and errno.
  Investigate precise writeback sparse seeks with dirty pages.
- [ ] Define ownership, modes, timestamps, xattrs, ACLs and quotas. Test
  authorization, accounting and rollback across restart and failed updates.
- [ ] Isolate any FFI and unsafe code in platform adapters. Audit lifetimes,
  aliasing, initialization, buffer pinning and cleanup. Preserve the portable
  core's ban on unsafe code. For a kernel port, review VFS locks, folio
  lifetime, reclaim and sleep context with kernel diagnostics enabled.

## Tools and durability verification

- [x] Provide fresh-image formatting and read-only inspection in the
  [Linux CLI](../platform/linux/src/main.rs).
- [ ] Provide consistency checking (`fsck`) and benchmarking tools. Separate
  diagnosis from opt-in repair. Test repeated and interrupted repairs on copies.
- [x] Test [reordered block and sector persistence](hardening.md#interrupted-flushes)
  at log, commit, home and checkpoint flushes, including repeated interruption
  of the same recovery. Check atomicity, space ownership and safe refusal.
- [ ] Extend the fault model to stale reads, correlated damage and competing
  pending versions of a block. Model broken flush promises separately.
  Validate against real OS caches and storage behavior before hardware claims.
- [ ] Decide how to detect file data corruption after checkpoint and whether
  any deployment needs authenticated images. Specify evidence and recovery
  behavior when neither a valid log nor a trustworthy home copy remains.

## Performance and storage experiments

- [ ] **AFS-PERF1** — Benchmark the backing file, core API and mounted path
  with matched durability. Record kernel, filesystem, device, topology,
  cache state, request sizes, queue depths and client counts. Report IOPS,
  throughput, CPU per operation, p50, p99 and p99.9 with sample counts.
- [ ] Count bytes copied, allocations, cache misses, CRC time, extent lookups,
  lock waits and metadata bank copies. Compare batched contiguous reads and
  hot record layouts while preserving explicit disk encoding.
- [ ] Measure journal payload, catalog and checkpoint bytes, barriers per
  commit and sync latency against the [CORE7 baseline](pre-linux1-review.md#what-one-operation-costs-today).
  Compare group commit, packed metadata updates and deferred checkpointing.
  Require equivalent crash tests. Separate host writes from NAND telemetry.
- [ ] Specify an async adapter contract for request IDs, buffer ownership,
  completion order, errors and flush dependencies. Test reordered completions
  and shutdown with outstanding I/O before relaxing serialization.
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
  discard. Test bounded TRIM batches and safe reuse ordering. Evaluate large
  folios, atomic write units, flush/FUA support and zoned constraints only
  on compatible stacks. Maintain a tested fallback or reject unsupported media.

## Portability

- [ ] Reuse the portable core in a YARM userspace filesystem server. Validate
  native mount and I/O. Booting YARM from AstraFS on NVMe and eventually
  developing YARM there remain long-term goals.

## Later design and performance work

These are directions to evaluate. Proposed sizes and mechanisms remain open
until measurements and compatibility tests support a decision.

- [ ] Partition work into independent storage groups with concurrent allocation,
  per-group circular journals, cross-group ordering and parallel recovery.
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
