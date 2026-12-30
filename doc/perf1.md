# AFS-PERF1 results

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.
> Its figures stay as evidence, and so do the [thresholds](format1.md#timed-limits) that refer to version 3.

**AstraFS spent 84.1% of its mounted 4 KiB overwrite time in backing
flushes.** With one sync after each overwrite, it completed 89.8 operations
per second. The same workload reached 484.5 on ext4, 718.0 on XFS and
232.0 on Btrfs. That puts all three ahead even at the slow end of their
observed ranges. The strongest lead for further work is the journal's
four ordered flushes, followed by the caller's fifth flush.

This is a **software-emulated Linux guest** with disposable files on
virtual disks. AstraFS runs in userspace on an ext4 image. Each comparator
runs in the guest kernel. These results describe this stack and this small
workload. They cannot predict USB playback, NVMe performance or behavior
under physical power loss.

## Six trials per path

Values are medians across six trials. Each column uses one client unless
marked otherwise. The [252 CSV rows](perf1.csv) summarize 344,448 timed
operations. All 36 invocations completed their readback and namespace
checks. All 18 AstraFS images passed offline checks and fresh API readback.
See the [ranges and percentiles](#throughput-and-latency) before interpreting
small differences.

| Path | First 4 KiB IOPS | Warm 4 KiB IOPS | Warm 4 KiB, 4 clients IOPS | Warm 128 KiB MiB/s | 4 KiB + sync IOPS | 128 KiB + sync MiB/s | Renames + sync/s |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| AstraFS FUSE | 1,396.2 | 55,950.7 | 130,964.7 | 270.72 | 89.8 | 6.52 | 75.7 |
| ext4 | 5,989.3 | 63,674.6 | 149,348.1 | 303.75 | 484.5 | 37.39 | 380.1 |
| XFS | 5,893.5 | 66,102.7 | 129,285.2 | 319.29 | 718.0 | 53.77 | 752.5 |
| Btrfs | 3,913.6 | 66,740.7 | 156,989.7 | 314.67 | 232.0 | 21.04 | 204.5 |
| v3 API | 4,886.5 | 37,999.4 | 102,175.3 | 166.93 | 136.4 | 10.25 | 123.5 |
| Compact API | 5,277.5 | 35,108.5 | 101,379.0 | 156.26 | 115.9 | 8.47 | 125.0 |

**First reads and cached reads tell different stories.** The first random
pass caused 1,024 image reads on every AstraFS mount. The API reached
4,887 IOPS and the mounted path reached 1,396. On every warm mounted
pass the guest kernel served all reads without a single dispatcher command
or image read. Even 130,965 warm IOPS with four clients says little about
AstraFS read workers or media bandwidth. The API still had to read the
backing file on every block.

**Sync time alone would be misleading.** The median trial p50 for the
final mounted file sync after a 4 KiB write was 0.67 ms. The p50 of the
whole operation was 8.71 ms, with p99 of 26.65 ms. Most of the durability
work happened before the program called sync. The 128 KiB sequential
overwrite result also includes sync after every request. A streaming copy
with a single final sync would be a different experiment.

## What reached the image

Traffic below is in KiB per application operation, identical in all
six trials of each path. The payload includes logged catalog blocks.
The two home columns count installation at the final locations.
Each commit record and checkpoint is one 4 KiB block. No additional
blocks were read or written during these measured mutations.

| Operation | Log payload | Commit | Data home | Catalog home | Checkpoint | Total KiB | Flushes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 KiB overwrite, compact | 8 | 4 | 4 | 4 | 4 | 24 | 5 |
| 4 KiB overwrite, v3 API and FUSE | 4 | 4 | 4 | 0 | 4 | 16 | 5 |
| 128 KiB overwrite, compact | 132 | 4 | 128 | 4 | 4 | 272 | 5 |
| 128 KiB overwrite, v3 API and FUSE | 128 | 4 | 128 | 0 | 4 | 264 | 5 |
| Rename, compact | 4 | 4 | 0 | 4 | 4 | 16 | 5 |
| Rename, v3 API and FUSE | 8 | 4 | 0 | 8 | 4 | 24 | 5 |

The compact 4 KiB overwrite reproduced the six writes and five flushes
of CORE7 with explicit sync. Incremental publication removed both catalog
writes, reducing submitted bytes by one third, from 6× to 4× logical bytes.
For 128 KiB the ratio fell from 2.125× to 2.0625×. The small rename moved
in the opposite direction because v3 published two metadata blocks.
The traffic differences are repeatable. Overlapping API rate ranges
make the magnitude of any speedup uncertain.

### Where the time went

These are medians of per-trial sums divided by operation count. Flush
share is the median of each trial's flush time divided by its wall time.

| Phase and path | Wall µs/op | Block I/O µs/op | Flush µs/op | Lock µs/op | Flush share |
| --- | ---: | ---: | ---: | ---: | ---: |
| overwrite4k AstraFS FUSE | 11,188.3 | 448.4 | 9,381.3 | 3.3 | 84.1% |
| overwrite4k v3 API | 7,638.4 | 327.8 | 7,198.6 | 1.9 | 93.8% |
| overwrite4k Compact API | 8,638.4 | 417.8 | 7,925.9 | 2.3 | 92.3% |
| overwrite128k AstraFS FUSE | 19,266.2 | 2,464.5 | 13,332.5 | 4.2 | 68.9% |
| overwrite128k v3 API | 12,282.5 | 2,032.4 | 9,273.6 | 1.4 | 75.3% |
| overwrite128k Compact API | 14,789.4 | 2,202.7 | 10,954.2 | 1.6 | 76.8% |
| rename AstraFS FUSE | 13,218.6 | 486.2 | 9,267.0 | 8.2 | 70.3% |
| rename v3 API | 8,166.9 | 400.6 | 7,400.0 | 1.6 | 91.0% |
| rename Compact API | 8,044.7 | 325.3 | 7,438.9 | 1.3 | 92.6% |

The mounted split below comes from the same runs. Outside-handler time
is the per-trial difference between elapsed and handler time for a serial
overwrite plus sync. It includes the client loop, kernel and FUSE work,
scheduling, admission, copies and replies. Handoff and copy measurements
are included in that difference. The split cannot isolate pure transport
time. Subtracting separate API and mount runs would also mix in changes
in backing latency.

| Mounted phase | Commands/trial | Handoff µs/op | Owned KiB/trial | Copy µs/op | Handler µs/op | Outside handler µs/op |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| first4k | 827.0–883.0 | 112.1 | — | — | — | — |
| overwrite4k | 256 | 244.7 | 512 | 11.6 | 9,958.7 | 1,110.0 |
| overwrite128k | 64 | 301.6 | 4,096 | 95.0 | 16,861.1 | 2,405.1 |
| rename | 512 | 649.2 | — | — | — | — |

On small writes, the measured owned copy took about 12 µs per operation.
All measured lock acquisitions together took about 3 µs. Flush time was
about 9,381 µs. This workload puts little pressure on locks. It cannot
rule out contention with concurrent writers.

**Next experiment.** Time the log payload, commit, home, checkpoint and
explicit sync barriers separately with the same workload. Preserve the
current order and compare on a native Linux host. Any proposal to combine
or defer barriers needs the existing crash and interrupted-replay tests.
The [remaining measurements](TODO.md#performance-and-storage-experiments)
include sustained pressure, device telemetry, contention and other copies.

## What ran

The [release example](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/main.rs) runs one path
and one positive trial number per process. Source is the Linux subtree
`f0f8406c837beeebb2721ca9f4594a5718fa3e6a` in the commit adding this
report, based on [HARDEN5](https://github.com/umutdenizbalkan/AstraFS/commit/15458b179b7c7f6882dba36b4c8fb8a8e19ee12b).
Rust 1.100.1, locked dependencies, default release profile and
`perf-counters` were used for every path.

| Path in the CSV | Application sees | Storage below it |
| --- | --- | --- |
| `ext4` | Regular file, also the backing-file control | Guest ext4 |
| `xfs`, `btrfs` | Same regular-file calls | Guest XFS or Btrfs |
| `api` | Core API and Linux image adapter | Incremental v3 image on ext4 |
| `compact` | Same API with compact publication | v1 image on ext4 |
| `fuse` | Regular file on an owner-only write-through AstraFS mount | FUSE daemon in the same process, v3 image on ext4 |

The comparisons use the same buffered calls and explicit sync boundaries.
AstraFS also commits and checkpoints inside each mutation. The other
filesystems choose their own internal ordering and buffering. The request
contract matches, while the stacks and possible crash states differ.
The compact control runs current code with the older format. The historical
[CORE7 reference](pre-linux1-review.md#what-one-operation-costs-today)
supplies block counts only.

### Guest and storage

- A single x86-64 guest ran Debian Linux `6.12.117+deb13-cloud-amd64`,
  four vCPUs, 1 GiB RAM, QEMU 10.0.13, `-machine accel=tcg -cpu max`.
  CPU instructions ran under software emulation. The host reported Linux
  6.18.64 and AMD EPYC 9V74. Host scheduling and physical storage were
  uncontrolled. There was no CPU, NUMA or IRQ pinning.
- Three newly formatted 1 GiB sparse raw files on the host ext4 filesystem
  backed three virtio-blk disks. QEMU used `cache=writeback`. Each guest
  device reported a write-back cache, 512-byte logical sectors, four
  hardware queues and the `none` scheduler. The virtual disks share host
  resources. The caches remained enabled throughout.
- Guest mounts used `rw,noatime`. We used e2fsprogs 1.47.2 with lazy inode
  table and journal initialization disabled, xfsprogs 6.13.0 and btrfs-progs
  6.14 with their default layouts. XFS reported eight 32 KiB log buffers.
  Btrfs reported async discard and space cache v2. No compression option
  was requested. Each AstraFS run created a 16 MiB regular-file image.
- UID 1000 ran one path at a time. After the first three trials,
  we unmounted cleanly and rebooted with the same disks. Wide variation in
  the first results prompted three more trials in reverse order. Each path
  occupied each position exactly once. Each invocation used a fresh private
  directory. Guest-wide syncs between processes fell outside measurement.

### Trace and checking

The [workload](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/workload.rs) fills a dense
4 MiB file and creates one empty file to rename. It syncs the file and
parent, closes the handles and requests `POSIX_FADV_DONTNEED` on the
native file or underlying image. API reopen and FUSE mount can read
metadata. Advice cannot guarantee eviction, and the host cache can still
serve data. The first pass therefore measures a fresh open with cache
advice. No global cache drop or claimed cold-device latency is involved.

| CSV workload | Clients | Operations per trial | Request |
| --- | ---: | ---: | --- |
| first4k | 1 | 1,024 | Random read, every block once |
| warm4k | 1, then 4 | 4,096 each | Repeat the permutation four times with staggered starts |
| warm128k | 1 | 128 | Four sequential passes |
| overwrite4k | 1 | 128 | Distinct random blocks, sync each |
| overwrite128k | 1 | 32 | Sequential full rewrite, sync each |
| rename | 1 | 64 | Alternate `a` and `b` in one directory, sync parent each time |

Each client issues one blocking operation at a time, so application queue
depth is one or at most four in the parallel row. Kernel readahead and
device queue depth can differ. All paths use the same seeded permutation
and byte patterns per trial. One untimed same-value write plus sync before
the timed changes settles the first-mutation fence. The API uses
`read_at_shared`, `write_at`, `fsync`, `rename` and filesystem `sync`.
POSIX paths use positional I/O, file `sync_all` and directory `sync_all`.
There is no multi-writer or cross-group claim here.

Read results are compared byte for byte after timing. Each overwrite
phase gets full readback outside timing. Reopen checks the final size,
contents and rename outcome. AstraFS also undergoes offline diagnosis,
checking both headers, clean journal, namespace counts and allocated blocks,
then reads back through a fresh core session. A failed check prevents CSV
output. CI tests isolation, trace order, quantiles, rate conversion and
both publication protocols. Its FUSE smoke run checks copied bytes and a
minimum number of barriers without enforcing speed thresholds.

### Reading the counters

The [CSV](perf1.csv) has one row per path, trial, workload and client count.
The [stats code](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/stats.rs) uses monotonic
wall time. Rates use completed application operations per elapsed second.
MiB/s uses logical file bytes only. Process CPU includes all client and
in-process daemon threads, including charged system time. It excludes
separate kernel workers and host QEMU costs. Timing and relaxed atomic
increments add overhead, especially on the instrumented paths.

Per-operation latency includes the explicit sync on each mutation.
`sync_p*_ns` isolates that final call. Each trial uses nearest rank on
individual latencies. The tables take the median of each trial statistic
independently. The outer read timer also includes start release and thread
joins. Data creation, open, mount, verification, sorting and cleanup are
outside the timed work. Percentiles do not add. With fewer than 1,000
operations p99.9 is the sample maximum. Even the read tails are noisy.

[Linux counters](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/perf.rs) reset between phases.
Block counts represent 4 KiB image requests. `io_ns` includes adapter
checks and block reads and writes. `flush_ns` includes barrier acquisition
and backing sync. `lock_ns` sums acquisition times for session locks and
the backing sync mutex, including uncontended cost. `handoff_ns` runs
from command boxing through dispatcher pickup. `commands` counts those
pickups. `copy_ns` and `copied_bytes` cover allocation and copying of
owned FUSE write input. They exclude kernel copies, read replies and
metadata banks. `write_sync_ns` covers write and file-sync handler work
after exclusive admission, before reply. Durations can overlap or nest.
Zeros for inapplicable probes, including all native image counters, mean
no observations at that boundary. No native write amplification or physical
flash traffic can be derived from those zeros.

## Reproduce

Use owned writable test directories on existing disposable filesystems.
The following assumes mounts at `/ext4`, `/xfs` and `/btrfs`, plus FUSE 3,
a working `fusermount3` and access to `/dev/fuse`. Verify the actual mount
types with `findmnt`. The native path labels the ext family by its shared
filesystem magic. The guest mount table confirmed ext4 here. Run the
example in a private environment with no concurrent benchmark processes.
If mount teardown fails the program leaves the directory for inspection.

```sh
set -eu
cargo build --release --locked -p astrafs-linux --features perf-counters --example perf
bench=target/release/examples/perf
run_trial() {
    trial=$1
    shift
    for path in "$@"
    do
        case "$path" in
            api|compact|fuse) mode=$path; dir=/ext4 ;;
            ext4|xfs|btrfs) mode=native; dir=/$path ;;
            *) exit 1 ;;
        esac
        sync
        "$bench" "$mode" "$dir" "$trial"
        sync
    done
}
run_trial 1 fuse ext4 xfs btrfs api compact
run_trial 2 xfs btrfs api compact fuse ext4
run_trial 3 api compact fuse ext4 xfs btrfs
# After the guest restart, restore the mounts and shell definitions.
run_trial 4 compact api btrfs xfs ext4 fuse
run_trial 5 ext4 fuse compact api btrfs xfs
run_trial 6 btrfs xfs ext4 fuse compact api
```

Capture stdout and keep only the first CSV header. For example, use
`awk 'NR == 1 || !/^path,trial,/'` on a successful log. For each
`(path, workload, clients)` group, sort the six `ops_s` values and average
the two middle values. Compute time per operation from each row before taking
the median. Compare distributions across runs on the same setup.

## Throughput and latency

Rates and percentiles below summarize the same [trial rows](perf1.csv).
The range spans individual trial rates. The three latency columns measure
the full operation. With only 128 small writes per trial, the reported
p99.9 for that row describes six trial maxima summarized by their median.

| Workload × clients and path | n/trial | ops/s | Min–max ops/s | MiB/s | CPU µs/op | p50 µs | p99 µs | p99.9 µs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| first4k ×1 AstraFS FUSE | 1024 | 1,396.2 | 1,112.4–1,690.6 | 5.45 | 679.1 | 714.4 | 4,619.5 | 9,111.9 |
| first4k ×1 ext4 | 1024 | 5,989.3 | 4,976.3–6,145.6 | 23.40 | 100.0 | 171.5 | 669.9 | 2,946.6 |
| first4k ×1 XFS | 1024 | 5,893.5 | 4,271.1–6,857.6 | 23.02 | 107.4 | 162.0 | 817.8 | 2,081.7 |
| first4k ×1 Btrfs | 1024 | 3,913.6 | 2,508.7–5,183.5 | 15.29 | 123.0 | 238.7 | 1,442.9 | 6,491.3 |
| first4k ×1 v3 API | 1024 | 4,886.5 | 4,454.4–6,210.7 | 19.09 | 130.3 | 219.1 | 764.5 | 1,432.2 |
| first4k ×1 Compact API | 1024 | 5,277.5 | 4,363.5–6,438.8 | 20.62 | 126.3 | 194.8 | 764.7 | 2,475.2 |
| warm4k ×1 AstraFS FUSE | 4096 | 55,950.7 | 46,734.8–63,937.7 | 218.56 | 17.9 | 11.0 | 118.2 | 332.1 |
| warm4k ×1 ext4 | 4096 | 63,674.6 | 54,595.6–72,973.8 | 248.73 | 15.7 | 11.0 | 129.0 | 338.1 |
| warm4k ×1 XFS | 4096 | 66,102.7 | 54,550.3–74,040.0 | 258.21 | 15.1 | 11.3 | 89.6 | 343.7 |
| warm4k ×1 Btrfs | 4096 | 66,740.7 | 49,432.2–78,199.5 | 260.71 | 15.0 | 10.9 | 120.1 | 266.1 |
| warm4k ×1 v3 API | 4096 | 37,999.4 | 30,388.6–40,554.6 | 148.44 | 26.3 | 18.6 | 155.3 | 467.4 |
| warm4k ×1 Compact API | 4096 | 35,108.5 | 25,009.3–43,468.1 | 137.14 | 28.5 | 18.8 | 185.1 | 788.9 |
| warm4k ×4 AstraFS FUSE | 4096 | 130,964.7 | 96,832.0–149,432.1 | 511.58 | 22.7 | 17.1 | 163.7 | 1,050.8 |
| warm4k ×4 ext4 | 4096 | 149,348.1 | 128,660.5–171,970.2 | 583.39 | 21.4 | 18.7 | 140.2 | 324.1 |
| warm4k ×4 XFS | 4096 | 129,285.2 | 78,501.2–154,617.2 | 505.02 | 22.7 | 14.2 | 151.8 | 1,987.1 |
| warm4k ×4 Btrfs | 4096 | 156,989.7 | 125,355.0–227,934.4 | 613.24 | 20.9 | 17.0 | 148.9 | 366.1 |
| warm4k ×4 v3 API | 4096 | 102,175.3 | 78,377.3–126,457.1 | 399.12 | 33.3 | 24.5 | 201.3 | 443.2 |
| warm4k ×4 Compact API | 4096 | 101,379.0 | 64,391.8–120,902.7 | 396.01 | 35.0 | 32.0 | 182.2 | 452.9 |
| warm128k ×1 AstraFS FUSE | 128 | 2,165.7 | 2,015.5–2,330.2 | 270.72 | 460.3 | 411.9 | 1,203.2 | 1,622.4 |
| warm128k ×1 ext4 | 128 | 2,430.0 | 2,198.0–2,716.1 | 303.75 | 410.5 | 359.9 | 839.1 | 1,053.6 |
| warm128k ×1 XFS | 128 | 2,554.3 | 1,919.4–2,843.3 | 319.29 | 390.6 | 349.4 | 727.8 | 796.9 |
| warm128k ×1 Btrfs | 128 | 2,517.3 | 2,016.4–2,953.8 | 314.67 | 396.7 | 359.5 | 943.9 | 1,048.6 |
| warm128k ×1 v3 API | 128 | 1,335.5 | 1,039.0–1,422.4 | 166.93 | 750.9 | 662.7 | 1,641.1 | 2,565.6 |
| warm128k ×1 Compact API | 128 | 1,250.1 | 898.1–1,427.0 | 156.26 | 800.1 | 714.0 | 1,814.1 | 2,762.5 |
| overwrite4k ×1 AstraFS FUSE | 128 | 89.8 | 67.9–112.2 | 0.35 | 2,950.5 | 8,713.5 | 26,653.8 | 91,267.1 |
| overwrite4k ×1 ext4 | 128 | 484.5 | 390.3–626.1 | 1.89 | 312.0 | 1,480.5 | 8,724.2 | 12,068.2 |
| overwrite4k ×1 XFS | 128 | 718.0 | 284.2–931.5 | 2.80 | 293.8 | 940.8 | 5,597.0 | 6,958.8 |
| overwrite4k ×1 Btrfs | 128 | 232.0 | 171.0–287.1 | 0.91 | 1,875.6 | 3,903.1 | 10,037.9 | 15,625.3 |
| overwrite4k ×1 v3 API | 128 | 136.4 | 53.0–209.2 | 0.53 | 1,538.6 | 6,536.0 | 25,647.9 | 37,984.8 |
| overwrite4k ×1 Compact API | 128 | 115.9 | 81.3–145.8 | 0.45 | 1,807.9 | 7,357.6 | 25,423.0 | 28,392.2 |
| overwrite128k ×1 AstraFS FUSE | 32 | 52.1 | 38.0–57.8 | 6.52 | 7,454.5 | 16,862.4 | 36,327.3 | 36,327.3 |
| overwrite128k ×1 ext4 | 32 | 299.1 | 252.0–435.5 | 37.39 | 999.3 | 2,939.7 | 7,219.3 | 7,219.3 |
| overwrite128k ×1 XFS | 32 | 430.2 | 314.9–483.1 | 53.77 | 935.3 | 2,224.7 | 4,787.8 | 4,787.8 |
| overwrite128k ×1 Btrfs | 32 | 168.3 | 124.4–222.7 | 21.04 | 3,113.9 | 5,559.2 | 11,826.3 | 11,826.3 |
| overwrite128k ×1 v3 API | 32 | 82.0 | 44.7–96.3 | 10.25 | 4,451.1 | 11,398.9 | 20,687.5 | 20,687.5 |
| overwrite128k ×1 Compact API | 32 | 67.8 | 53.9–84.6 | 8.47 | 4,693.3 | 13,326.6 | 28,610.0 | 28,610.0 |
| rename ×1 AstraFS FUSE | 64 | 75.7 | 60.5–81.0 | — | 4,490.7 | 11,984.1 | 29,905.1 | 29,905.1 |
| rename ×1 ext4 | 64 | 380.1 | 198.1–476.3 | — | 339.1 | 2,146.0 | 9,734.9 | 9,734.9 |
| rename ×1 XFS | 64 | 752.5 | 564.5–865.7 | — | 269.3 | 1,133.2 | 5,122.2 | 5,122.2 |
| rename ×1 Btrfs | 64 | 204.5 | 178.4–328.8 | — | 2,189.5 | 4,238.3 | 11,267.0 | 11,267.0 |
| rename ×1 v3 API | 64 | 123.5 | 71.5–156.7 | — | 1,806.6 | 7,464.0 | 17,193.6 | 17,193.6 |
| rename ×1 Compact API | 64 | 125.0 | 88.0–186.0 | — | 1,654.5 | 7,102.6 | 25,907.8 | 25,907.8 |

## Explicit sync latency

These columns measure only the final sync call, including the parent
directory sync for rename. Sample counts match the respective rows above.

| Final sync call | p50 µs | p99 µs | p99.9 µs |
| --- | ---: | ---: | ---: |
| overwrite4k AstraFS FUSE | 672.9 | 4,364.8 | 8,238.9 |
| overwrite4k ext4 | 1,379.7 | 8,613.0 | 11,906.4 |
| overwrite4k XFS | 890.0 | 5,542.0 | 6,784.2 |
| overwrite4k Btrfs | 3,756.9 | 9,914.4 | 15,424.0 |
| overwrite4k v3 API | 206.3 | 910.7 | 1,303.9 |
| overwrite4k Compact API | 208.7 | 712.4 | 1,708.7 |
| overwrite128k AstraFS FUSE | 757.1 | 3,203.5 | 3,203.5 |
| overwrite128k ext4 | 2,303.5 | 6,287.8 | 6,287.8 |
| overwrite128k XFS | 1,654.7 | 4,280.3 | 4,280.3 |
| overwrite128k Btrfs | 4,807.1 | 10,907.3 | 10,907.3 |
| overwrite128k v3 API | 207.2 | 573.3 | 573.3 |
| overwrite128k Compact API | 207.4 | 535.0 | 535.0 |
| rename AstraFS FUSE | 653.9 | 2,643.4 | 2,643.4 |
| rename ext4 | 1,957.5 | 8,808.3 | 8,808.3 |
| rename XFS | 1,006.3 | 4,318.2 | 4,318.2 |
| rename Btrfs | 3,533.5 | 8,582.9 | 8,582.9 |
| rename v3 API | 197.9 | 2,555.1 | 2,555.1 |
| rename Compact API | 200.3 | 859.7 | 859.7 |
