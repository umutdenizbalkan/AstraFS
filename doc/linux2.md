# AFS-LINUX2 · Linux sync failures, dirty mappings and sparse copies

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.

This milestone tests how a mounted private image reports backing failures
and how dirty shared mappings, truncation and refused hole punches reach
the surviving bytes. It adds tests, CI steps and documentation only. The
disk format, journal ordering, sync guarantees, write-through default,
experimental writeback mode and CLI are unchanged. The `deferred-admission`
feature stays opt-in and off by default, as [READ1 decided](read1.md#decision).
Every new test passes with both dispatchers.

No production defect was found. Each new regression detects at least one
[temporary mutation](#negative-controls). The checks run on disposable
regular images through Linux FUSE. They do not open a device, drop global
caches or tune system-wide memory.

## Findings

- AstraFS latches the first backing error. A lower file that fails once and
  then succeeds never sees a retry, a new daemon request or a shutdown
  barrier from that session. Every later mutation and durability request
  returns `EIO`.
- A failed caller sync is reported even when the new checkpoint is already
  durable. After unmount, the daemon exits with status 1 and names the
  `Sync` phase.
- A failed final shutdown sync is reported after every client sync
  succeeded. Its diagnostic uses the error's debug form.
- Ordinary space exhaustion stays local. The allocator refuses before any
  backing I/O and the session continues. The same `ENOSPC` from the backing
  file is reported once, then stops the session like any other backing
  error.
- When group 2 fails publication, group 1 reports `SharedDevice` and
  refuses later barriers. Group 1's previously synced record survives
  every outcome.
- Linux reports a refused delayed write once per open file description.
  The page cache can still show the refused bytes while the mount is
  live. A later successful sync on another descriptor does not prove they
  were stored.

## One-shot lower fixture

The [lower fixture](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/lower.rs) is a separate
one-file FUSE filesystem. The unmodified AstraFS daemon opens that file as
its image. An armed fault fires exactly once. Every later call succeeds
and is recorded, so an accidental retry could turn uncertainty into
success. The fixture keeps pending and stable bytes for each block.
Only stable bytes survive a modeled power cut. A block lost by a failed
flush remains visible but never persists again unless rewritten, as with
a page that Linux marks clean after a writeback error.

The fixture derives each root's controls, payload and home ranges from
the [offline check](fsck.md) of the seeded image. It labels every flush with
the barrier each group reached: log, publish, install, checkpoint or none.
The group 2 test first asserts that group 1 keeps its controls at blocks
2 and 3, and that group 2's controls start its own range. A flush that
carries no pending bytes is a clean flush. A caller-sync fault waits
for a confirmed checkpoint flush after arming, so the reopen fence and
setup syncs cannot trigger it.

Test marks divide the trace into setup, the failing request, new daemon
calls after the client saw the error and kernel cleanup at close and
unmount. The fixture can mount its file with direct I/O to reach an
uncached write path. Each test unmounts AstraFS and waits for its daemon
before reading the exit status. On a panic, the AstraFS mount and then the
lower session are dropped before their temporary directories, so cleanup
never recurses through a live mount.

The [HARDEN2 fixture](harden2.md#backing-errors) keeps its permanently
failing device and its group 1 ambiguous publication test. A temporary
retry of failed syncs passed all four HARDEN2 backing tests and failed the
new one-shot test.

## Failure matrix

Each row ran in both upper cache modes. `WT` is write-through and `WB`
is writeback. Every faulted row reported `EIO` for the probes that followed:
write, data-only sync, file sync, create, truncate and directory sync. A
writeback write may still enter the page cache. Its sync fails.

| Fault point | Affected request | Caller-visible result | Sticky state at unmount | Surviving durable bytes | Recovery | Evidence |
| --- | --- | --- | --- | --- | --- | --- |
| Lower rejects one cached image write | Log flush | WT: write and sync `EIO`. WB: write succeeds, sync `EIO`. | Exit 1, Log, session stopped | Old checkpoint | `before`, no replay | [one-shot](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/delivery.rs) |
| Lower rejects one uncached image write | Log write | Same as above | Exit 1, Log | Old checkpoint | `before`, no replay | one-shot, direct lower |
| Log flush fails and loses its bytes | Log flush | Same as above | Exit 1, Log | Old checkpoint | `before` | one-shot |
| Publish flush fails and loses the commit | Publish flush | Same as above | Exit 1, Publish, outcome unknown | Old checkpoint | `before` | one-shot |
| Publish flush fails after the commit persisted | Publish flush | Same as above | Exit 1, Publish, outcome unknown | Committed redo | Replay to `after!` | one-shot, cached and direct lower |
| Install flush fails and loses homes | Install flush | Same as above | Exit 1, Install, already published | Committed redo | Replay to `after!` | one-shot |
| Checkpoint flush fails and loses it | Checkpoint flush | Same as above | Exit 1, Checkpoint, already published | Committed redo and homes | Replay to `after!` | one-shot |
| Caller sync after a confirmed checkpoint | Clean flush for the caller | Write succeeds. Sync `EIO`. | Exit 1, Sync, session stopped | New checkpoint | `after!`, no replay | one-shot and every durability call |
| Final shutdown sync | Daemon's own clean flush | Every client sync succeeded | Exit 1, `Journal(Io { phase: Sync, … code: 5 })` | Already durable | No replay | [shutdown test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/delivery.rs) |
| Allocator exhaustion | Block write and sync | `ENOSPC`. Writes succeed after truncation frees space. | Exit 0, no latch | Clean checkpoint | Offline check finds two files and two allocated blocks | [space test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/delivery.rs) |
| Lower returns `ENOSPC` once | Log write or flush | First error `ENOSPC`, later sync and create `EIO` | Exit 1, Log | Old checkpoint | `before` | space test, cached and direct lower |
| Group 2 publish flush fails, commit lost or kept | Group 2 write and sync, then group 1 barriers | Group 2 `EIO`. Group 1 file sync, directory sync, write, data sync and create `EIO`. | Exit 1. Group 2 Publish. Group 1 SharedDevice. | Group 1 old checkpoint with its synced record. Group 2 old or redo. | Old and old, or old and replay | [group test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/delivery.rs) |

A write-through write returns the commit error. Writeback defers the same
commit to the sync. The group test's sibling write fails in write-through
mode and may be cached in writeback mode.

### Trace evidence

For every faulted row the lower trace shows the following:

- the injection lies between arming and the client's first error;
- no flush follows it until unmount, including no shutdown barrier;
- no read, write or flush arrives between the client's error and unmount;
- no further write reached the lower file between the injection and the
  client's error (`inflight_writes=0` in every case);
- close and unmount add only the flush and release that Linux sends when
  the daemon closes its image descriptor.

The healthy control runs the same probes and reaches the lower file with
12 writes and 15 flushes in each mode. It ends with the shutdown flush.
After each faulted session exits, an independent control rewrites block 0
of the same lower file with identical bytes and syncs it. It uses the
cached or direct path of the injected write. Both calls succeed, and the
durable bytes stay unchanged. The fixture can succeed again, and the
control does not change the state under test.

## Durability calls

The [per-call test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/delivery.rs) repeats
two faults in both cache modes for data-only sync, file sync, directory
sync after rename and `msync` of a dirty shared mapping. A publish failure
keeps the commit. A caller-sync failure follows a confirmed checkpoint.
Each run opens a duplicated descriptor, an independently opened handle and
a second directory handle. The trace locates each layer:

| Call | Mode | Change accepted under a publish fault | Daemon receives the data | Publication | Checkpoint | First durability call |
| --- | --- | --- | --- | --- | --- | --- |
| Data-only and file sync | WT | `EIO` from write | Before write returns | Failed or ok | None or ok | `EIO` |
| Data-only and file sync | WB | Write succeeds | At sync | Failed or ok | None or ok | `EIO` |
| Directory sync after rename | Both | `EIO` from rename | Before rename returns | Failed or ok | None or ok | `EIO` |
| `msync` of a mapped store | Both | Store succeeds | At `msync` | Failed or ok | None or ok | `EIO` |

Publication fails and no checkpoint flush follows for the publish fault.
Both succeed for the caller-sync fault. After either fault, the same call
again, the duplicated descriptor, the independent handle and the directory
all returned `EIO`. Linux reports a delayed writeback error once per open
file description and then forwards later syncs. The repeated call on the
same description still fails, so the refusal comes from the daemon's
latched state. Daemon exit status and diagnostics report the first
failing phase.

### Two kinds of ENOSPC

The allocator's `ENOSPC` belongs to one request. The daemon returns it
before touching the image, and later writes can succeed once space is
freed. An unlinked file holds its blocks until the kernel forgets its
lookup, so the test frees space by truncation. A backing `ENOSPC` comes
from the lower file. AstraFS returns `ENOSPC` to the caller that saw
it, latches, and answers later requests with `EIO`.

A refused delayed write is reported to the kernel, not to the
application that made the change. In the [sparse schedule](#combined-sparse-schedule), a full volume
refuses two dirty mapped pages from two open file descriptions:

| Later call | Result in both modes |
| --- | --- |
| First `msync` | `ENOSPC` (asserted) |
| Same mapping again | Success |
| Second mapping's `msync` | `ENOSPC` |
| File sync on the first description | Success |
| File sync on the second description | Success |
| Cached read of the refused byte | Refused value still visible |

Only the first `msync` and the remounted image are asserted. The others
record observed behavior. Linux 6.18.44 locally and Linux 7.0.0 on the
hosted CI runner produced the same results. The session continues,
unmount exits 0, the offline check reports zero free blocks and remounted
contents match the oracle without either refused byte.

## Two roots

The [group test](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/delivery.rs) formats two
groups and mounts both roots in one daemon. It writes and syncs a record
in group 1, then fails group 2's publish flush. Both cache modes run with
the commit lost and kept.

| Mode | Commit | Group 1 outcome | Group 2 outcome |
| --- | --- | --- | --- |
| Write-through | Lost | Old checkpoint with record | Old checkpoint |
| Write-through | Kept | Old checkpoint with record | Redo replayed |
| Writeback | Lost | Old checkpoint with record | Old checkpoint |
| Writeback | Kept | Old checkpoint with record | Redo replayed |

The failing flush carried only group 2's pending blocks. No lower flush
followed it, and no data request reached the lower file after the
client's error. The daemon log names group 2's `Publish` phase and
group 1's `SharedDevice` state. The sibling requests ran one after
another after the failure, so Linux merged nothing and no gate was needed. An operation already past
its final check before another group fails can still complete. By code
review, a sibling read in that window would report `Read`, not
`SharedDevice`. This window is not tested.

## Predicted recovery

Before AstraFS reopens anything, [the verifier](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/delivery.rs)
predicts each root's restart view from the snapshot taken when the fault
was armed and the fixture's stable bytes. A moved checkpoint predicts the
new state. A moved commit block predicts a pending redo. Otherwise the
old state must survive with every home block unchanged. The live mounts
are gone by then. Each later step uses a fresh copy behind a healthy
lower mount:

1. Check offline. The trace shows no writes or flushes and the bytes are
   unchanged. The reports match an offline reference built through the
   core API, including journal state, sequence, metadata generation and
   free and allocated blocks. A redo must name the reference sequence.
2. Recover with a writable reopen. Its contents must match the reference
   exactly. It writes only if a redo was predicted.
3. Check the recovered bytes again against the reference.
4. Reopen once more. Contents match, the trace shows zero writes and
   flushes, and the bytes stay unchanged.

The test never infers a rollback from `EIO`. Each root must equal either
the complete old or the complete new reference. Every change is one
six-byte write or one page, so no multi-request write is assumed atomic.
In writeback mode the kernel sends the whole cached page. The reference
writes the same full block, which also changes the metadata generation.

## Combined sparse schedule

The [schedule](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/schedule.rs) uses the
[sparse fixture](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/tests/mounted/sparse.rs) offsets on a
fresh incremental image in each cache mode. A byte oracle tracks the
expected contents up to EOF and the blocks written since their last
discard. Each of six rounds uses a deterministic seed and these steps:

1. Touch a fixed 32 MiB working set.
2. Store into two retained mapped pages from two threads. The threads
   meet at a rendezvous with 10-second timeouts. Meanwhile a second
   descriptor writes two other pages.
3. Compare at a synchronized point while both pages are still dirty.
   Odd rounds then refuse an aligned and an unaligned punch.
4. In round 2, close the mapping's writer while its dirty page is live.
5. Sync with `msync` and file sync, then compare. Even rounds refuse both
   punches here.
6. Shrink across the tail page boundary, compare, regrow and compare.
   The original mapping must read zero at the old tail.
7. Write across the same boundary into the discarded range, compare and
   sync.

Every comparison checks the size, a direct read that must stop exactly at
EOF, and a copy built from `SEEK_DATA` and `SEEK_HOLE`. Seeking keeps the
[conservative ENOSYS fallback](harden2.md#sparse-copy-correctness): all
bytes below EOF are data, EOF is an implicit hole and both seeks fail with
`ENXIO` at EOF. Each refused punch returns `EOPNOTSUPP` and leaves size
and bytes unchanged. Comparisons run only after every thread has joined.
The test makes no claim about atomic snapshots across unsynchronized
calls.

After the last round the test unmounts. An offline check must leave the
image unchanged and count exactly the oracle's written blocks. It then
remounts and compares again before the [ENOSPC case](#two-kinds-of-enospc).

Mapped stores reuse the five audited
[test-only operations](harden4.md#five-test-only-operations). The second
mapping is created and dropped inside its scoped thread, and no resize
overlaps a store or a tail read.

### Pressure evidence

The working set's size is not evidence of pressure. The test records
memory-controller counters before and after each mode. The default
container limit was 13.4 GiB, and the run recorded no limit failures. A
private child memory cgroup with a 38 MiB limit then held the test
process and its daemon:

| Limit | Runs | Mode | Limit failures | Peak usage | Result |
| --- | ---: | --- | --- | --- | --- |
| 38 MiB | 3 | Write-through | 0, 0, 0 | 36.1–36.4 MiB | Passed |
| 38 MiB | 3 | Writeback | 79, 107, 1 | 38 MiB | Passed, no OOM kill |
| 37 MiB | 1 | Write-through | 16,549 | 37 MiB | Passed |
| 37 MiB | 1 | Writeback | Not recorded | Not recorded | Client killed |

The OOM killer stopped the client during the writeback pass at 37 MiB.
A 36 MiB limit killed it before the test finished. Each killed client
left its daemon and mount behind because no destructor runs after
`SIGKILL`. They were detached with `fusermount3 -uz` and stopped by PID.
Page-out counts rose by about 9,000 pages per pass. The freed working set
alone accounts for 8,192 of them. These counters show that the group hit
its limit. They do not prove that a particular page was evicted.

## Negative controls

A scratch harness applied each mutation to the working tree, ran the
mounted tests and restored every file from memory. Afterwards
`git diff -- platform/linux/src core/src` was empty and the new fixture
files matched their recorded checksums. No broken variant is retained.

| Temporary mutation | Detected by |
| --- | --- |
| Retry a failed image sync once | One-shot test. The four HARDEN2 permanent-EIO tests still passed. |
| Ignore a caller sync barrier error in the journal | Per-call, shutdown and one-shot tests |
| Ignore the final shutdown sync error | Shutdown test |
| Sync before checking the failed phase at exit | Per-call and one-shot tests |
| Report no shared-device state for a sibling | Group test: group 1 reported `Sync` |
| Map a backing `ENOSPC` to `EIO` | Space test |
| Answer seeks from core extent queries | Sparse schedule at its first comparison |
| The same, without the EOF-hole check | Sparse copy differs while dirty |
| Expose stale bytes after regrowth | `regrown: byte 24571 is 16, expected 0` |
| Drop delayed writes | Per-call test and sparse schedule |
| Zero a punched range, then refuse it | `shrunk: byte 8209 is 0, expected 54` |
| Predict an old state after a moved commit | Verifier's offline report mismatch |
| Tear a commit in the fixture by losing its payload | Offline check refuses `PayloadChecksum` |

## Environment and commands

Local runs used a Linux 6.18.44 x86-64 cloud container as root. They used
`/dev/fuse`, fusermount3 3.14.0, fuser 0.20.0 and Rust 1.97.0. Clippy
also ran with Rust 1.100.1, the toolchain CI used for READ1. The
[Linux workflow](../.github/workflows/linux.yml) uses ordinary GitHub
runners as an unprivileged user. It runs the mounted suite in the
default, `perf-counters`, `deferred-admission` and combined builds, plus
`commit-experiments` in PERF3. The mounted job repeats the LINUX2 tests
three times. On the pull request run, a Linux 7.0.0 runner with Rust
1.100.1 passed every mounted build. Its cgroup v2 counters recorded no
memory events, so CI checks behavior, not pressure.

```sh
cargo test --locked -p astrafs-linux --test mounted -- --ignored --test-threads=1
for f in perf-counters deferred-admission perf-counters,deferred-admission; do
  cargo test --locked -p astrafs-linux --features "$f" --test mounted -- \
    --ignored --test-threads=1
done
cargo test --locked -p astrafs-linux --test mounted -- --ignored \
  --test-threads=1 --nocapture delivery:: sparse::schedule
```

The last command prints `LINUX2_LATCH`, `LINUX2_CALL`, `LINUX2_SHUTDOWN`,
`LINUX2_GROUP`, `LINUX2_SPARSE` and `LINUX2_SPARSE_ENOSPC` evidence lines.
All 32 mounted tests passed in each of the four builds. The six new tests
passed 10 more times in the default build and 5 more times in each other
build.

## Limitations

- The lower fixture models a filesystem with exact one-shot faults. It
  does not model device firmware, broken flush ordering, torn sectors,
  stale reads or physical power loss. Real hardware remains open.
- Pressure is bounded to one private memory cgroup and one working set.
  Sustained reclaim, arbitrary dirty ranges and forced teardown remain
  open. An OOM kill of a client can leave a live mount.
- Linux error sequences depend on the kernel version. The once-per-
  description results are observations on Linux 6.18 and 7.0, not
  guarantees.
- The shutdown diagnostic prints the error's debug form. Unlike the phase
  messages it does not say whether the commit outcome is known.
- The group test does not race a sibling request across the failure.
- Writeback stays experimental. Precise mounted seeks and hole punching
  stay disabled. The [roadmap](roadmap.md) keeps device admission for
  MEDIA1.
