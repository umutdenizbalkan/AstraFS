# AFS-PERF6 · fdatasync baseline

> **Retired on 2026-12-30.** [AFS-KCORE1c.1](kcore1.md#kcore1c1-format-2-alone) removed the engine that this page
> describes. The page is kept as a record, and what it says in the present tense was true at the [last revision that
> has this engine](https://github.com/umutdenizbalkan/AstraFS/tree/f8af307d37038dbf377583c4e2ee0487c0fe2b6a). Source links go there, and its commands and examples work only there.
> Its figures stay as evidence, and so do the [thresholds](format1.md#timed-limits) that refer to version 3.

**On the AstraFS FUSE mount, `fdatasync` did the same image work as
`fsync` and ran at about the same rate.** A 4 KiB random overwrite
followed by `fdatasync` reached 446.7 operations per second. With `fsync`
it reached 420.0. Both wrote the same blocks and issued five flushes per
operation in every trial. XFS was 17.0 times faster with `fdatasync` and
17.4 times faster with `fsync`.

This guest syncs much faster than the PERF1 guest. Its ratios are a new
baseline and cannot be compared with PERF1's 8.00×. See
[storage](#storage-and-cache-settings).

## Results

All values are medians of six matched trials, taken as the mean of the
middle two. Each row is one client. The [162 CSV rows](perf6.csv) use the
[PERF1 columns](perf1.md#what-ran). All 18 invocations passed their
readback and namespace checks, and all six AstraFS images passed the
example's offline check.

| Path | 4 KiB + `fsync` ops/s | 4 KiB + `fdatasync` ops/s | 128 KiB + `fsync` MiB/s | 128 KiB + `fdatasync` MiB/s |
| --- | ---: | ---: | ---: | ---: |
| AstraFS FUSE | 420.0 | 446.7 | 31.07 | 32.43 |
| ext4 | 5,412.4 | 6,866.5 | 322.44 | 309.70 |
| XFS | 7,289.4 | 7,588.9 | 265.58 | 374.27 |
| XFS ÷ AstraFS | 17.4× | 17.0× | 8.5× | 11.5× |
| ext4 ÷ AstraFS | 12.9× | 15.4× | 10.4× | 9.5× |

The ratios divide the medians. Trials varied widely, so read them with
the ranges:

| Path | 4 KiB + `fsync` | 4 KiB + `fdatasync` | 128 KiB + `fsync` | 128 KiB + `fdatasync` |
| --- | ---: | ---: | ---: | ---: |
| AstraFS FUSE | 265.6–525.6 | 316.6–607.6 | 22.65–34.71 | 25.44–40.41 |
| ext4 | 3,991.3–6,429.2 | 5,765.5–8,544.8 | 166.05–366.73 | 194.56–425.40 |
| XFS | 5,242.4–7,589.1 | 6,709.1–10,152.8 | 224.87–369.34 | 264.06–526.47 |

Within each trial, XFS was 13.2 to 23.6 times faster than AstraFS with
4 KiB `fsync`, and 13.0 to 32.1 times faster with 4 KiB `fdatasync`.

The example's other workloads ran unchanged in the same processes:

| Path | First 4 KiB IOPS | Warm 4 KiB IOPS | Warm 4 KiB, 4 clients IOPS | Warm 128 KiB MiB/s | Renames + sync/s |
| --- | ---: | ---: | ---: | ---: | ---: |
| AstraFS FUSE | 12,518.6 | 774,535.2 | 1,773,041.9 | 5,285.81 | 382.3 |
| ext4 | 51,624.1 | 845,260.6 | 1,949,246.6 | 6,132.58 | 2,291.7 |
| XFS | 48,023.6 | 766,681.3 | 1,447,904.5 | 6,114.91 | 6,666.3 |

ext4 renames ranged from 263.4 to 4,969.6 per second, so its median says
little.

## AstraFS `fdatasync` is `fsync`

The mount ignores the `datasync` flag of the FUSE `fsync` request
([callbacks.rs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/src/mount/callbacks.rs)), and the core
has no data-only sync. The counters confirm that both calls did the same
work. These per-operation values were identical in all six trials:

| Operation | Log payload | Commit | Data home | Checkpoint | Total KiB | Flushes | FUSE requests |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 KiB overwrite + `fsync` | 4 | 4 | 4 | 4 | 16 | 5 | 2 |
| 4 KiB overwrite + `fdatasync` | 4 | 4 | 4 | 4 | 16 | 5 | 2 |
| 128 KiB overwrite + `fsync` | 128 | 4 | 128 | 4 | 264 | 5 | 2 |
| 128 KiB overwrite + `fdatasync` | 128 | 4 | 128 | 4 | 264 | 5 | 2 |

This is the same traffic [PERF1](perf1.md#what-reached-the-image)
counted. [Linux CI](../.github/workflows/linux.yml) now fails if the two
rows of either size differ in any counted block, flush or request. Flushes took 86.4% of the 4 KiB `fsync` wall time and 87.1% of
the `fdatasync` wall time. The median operation took 2,141 µs with `fsync`
and 2,032 µs with `fdatasync`.

The `fdatasync` rate was higher in four of six trials for 4 KiB and in
five of six for 128 KiB. The same order effect appears on the other paths.
Each process runs the `fdatasync` rows last, after the `fsync` rows and
the renames:

| Path | 4 KiB: median `fdatasync` ÷ `fsync` | Trials faster | Range | 128 KiB: median | Trials faster | Range |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| AstraFS FUSE | 1.12 | 4 of 6 | 0.84–1.94 | 1.10 | 5 of 6 | 0.94–1.29 |
| ext4 | 1.24 | 5 of 6 | 0.90–1.76 | 1.08 | 3 of 6 | 0.90–1.29 |
| XFS | 1.19 | 4 of 6 | 0.96–1.62 | 1.38 | 5 of 6 | 0.99–1.99 |

With identical work, the AstraFS difference comes from run order and
noise, not from a cheaper sync. For ext4 and XFS this run cannot separate
a cheaper `fdatasync` from the same order effect. Keeping the PERF1 rows
first preserved their offsets and the state before them.

## What ran

The [perf example](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/main.rs) gained two
rows after the PERF1 rows in [workload.rs](https://github.com/umutdenizbalkan/AstraFS/blob/f8af307d37038dbf377583c4e2ee0487c0fe2b6a/platform/linux/examples/perf/workload.rs).
`overwrite4k_fdatasync` repeats `overwrite4k`: 128 random 4 KiB writes,
each followed by `fdatasync`. `overwrite128k_fdatasync` repeats
`overwrite128k`: 32 sequential 128 KiB writes, each followed by
`fdatasync`. They use the same offsets with new byte patterns, and the
final readback checks the last pattern. Regular files call
`File::sync_data`. The core API has no data-only sync and keeps `fsync`.
The PERF1 rows keep their order, offsets and patterns.

- Source: `main` at `65b5bbb` with the perf example of this change.
  Built with Rust 1.97.0 and
  `cargo build --release --locked -p astrafs-linux --features perf-counters --example perf`.
  SHA-256 of the binary:
  `b196a8bbbf08e2ed1c32972037277c233cad392ce395bbac6941aa2fb33e2213`.
- Counters were on for every path, as in PERF1.
- One process per path and trial. Trial order rotated so that each path
  ran first, second and third twice:

  | Trial | Order |
  | ---: | --- |
  | 1 | AstraFS, ext4, XFS |
  | 2 | ext4, XFS, AstraFS |
  | 3 | XFS, AstraFS, ext4 |
  | 4 | XFS, ext4, AstraFS |
  | 5 | AstraFS, XFS, ext4 |
  | 6 | ext4, AstraFS, XFS |

- `sync` ran before and after every process. The whole run took
  11 seconds on 2026-12-18, from 11:35:46 UTC.

| Path in the CSV | Application sees | Storage below it |
| --- | --- | --- |
| `ext4` | Regular file | ext4 on a 1 GiB loop device |
| `xfs` | Same regular-file calls | XFS on a 1 GiB loop device |
| `fuse` | Regular file on the write-through AstraFS mount | Daemon in the same process; version 3 incremental image of 4,096 blocks on the ext4 loop mount |

## Environment

- Firecracker microVM: Linux `6.18.44-fc-v2836`, x86-64, four vCPUs of
  an `Intel(R) Xeon(R) Processor @ 2.10GHz`, 15.7 GiB RAM, Ubuntu 24.04.5.
  This is the [FSTESTS1](fstests1.md#environment) machine. It restarted
  before this run and kept its disk. The guest exposes no CPU frequency
  control.
- The run was as root. util-linux 2.39.3, e2fsprogs 1.47.0 and
  xfsprogs 6.6.0.

### Storage and cache settings

- One 256 GiB virtio disk, `/dev/vda`, reports a write-back cache, the
  `mq-deadline` scheduler and 512-byte logical sectors.
- The root ext4 that holds the loop files is mounted
  `rw,relatime,discard,nobarrier`. A flush from a loop device or from
  AstraFS becomes an `fsync` on that filesystem. With `nobarrier`, it
  writes data and journal but never asks the virtual disk to empty its
  cache.
- Loop devices: 1 GiB sparse files on that root ext4, buffered
  (`DIO 0`), 512-byte logical sectors.
- ext4: `mkfs.ext4 -q -E lazy_itable_init=0,lazy_journal_init=0`,
  mounted `rw,noatime`.
- XFS: `mkfs.xfs -q -f`, mounted `rw,noatime`, which the kernel listed as
  `rw,noatime,inode64,logbufs=8,logbsize=32k,noquota`.
- AstraFS: the example formats a fresh image per trial, fills it, drops
  its cached pages with `POSIX_FADV_DONTNEED` and mounts it with its fixed
  options in write-through mode. Writeback mode was not measured.
- The page cache was on for every path. No other caches were changed.

Compared with [PERF1](perf1.md#six-trials-per-path), 4 KiB overwrites
with `fsync` ran 4.7 times faster on AstraFS, at 420.0 against 89.8 per
second, and 10.2 times faster on XFS, at 7,289.4 against 718.0. The XFS
ratio therefore grew from 8.00× to 17.4×. This run did not measure why.

## Reproduce

As root, from the repository root, with XFS tools and loop devices:

```sh
CARGO_TARGET_DIR=/var/tmp/perf6-target cargo build --release --locked \
	-p astrafs-linux --features perf-counters --example perf
bench=/var/tmp/perf6-target/release/examples/perf
mkdir -p /var/tmp/perf6 /mnt/perf6/ext4 /mnt/perf6/xfs
truncate -s 1G /var/tmp/perf6/ext4.loop /var/tmp/perf6/xfs.loop
ext4=$(losetup -f --show /var/tmp/perf6/ext4.loop)
xfs=$(losetup -f --show /var/tmp/perf6/xfs.loop)
mkfs.ext4 -q -E lazy_itable_init=0,lazy_journal_init=0 "$ext4"
mkfs.xfs -q -f "$xfs"
mount -o rw,noatime "$ext4" /mnt/perf6/ext4
mount -o rw,noatime "$xfs" /mnt/perf6/xfs
run() {
	trial=$1
	shift
	for path in "$@"; do
		case $path in
		fuse) mode=fuse dir=/mnt/perf6/ext4 ;;
		*) mode=native dir=/mnt/perf6/$path ;;
		esac
		sync
		"$bench" "$mode" "$dir" "$trial"
		sync
	done
}
run 1 fuse ext4 xfs
run 2 ext4 xfs fuse
run 3 xfs fuse ext4
run 4 xfs ext4 fuse
run 5 fuse xfs ext4
run 6 ext4 fuse xfs
umount /mnt/perf6/ext4 /mnt/perf6/xfs
losetup -d "$ext4" "$xfs"
```

Each process prints a CSV header and its nine rows.

## Limits

- One run on one virtual machine whose flushes never reach a device
  cache. The ratios describe this stack and are not comparable with PERF1
  or with real hardware.
- The `fdatasync` rows always run after the `fsync` rows. The run cannot
  separate a cheaper `fdatasync` on ext4 or XFS from that order.
- One client, small files and counters on. Writeback mode, contention and
  format 2 were not measured.
- XFS and ext4 can skip their log when an overwrite changes no metadata
  that `fdatasync` must keep. AstraFS cannot until a format has a
  data-only sync path. [FORMAT1](format1.md#performance-guardrails)
  registers its limits for that work.
