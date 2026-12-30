# Metadata CPU time and the first statfs

AFS-METAPERF1, on `c732d38`. The older [profile of the mount](format2-mount.md#where-the-time-goes) gave most of the server's processor
time to CRC32C and to free-space bitmaps. This work repeats that profile, makes both faster in safe portable Rust, and measures what
requests wait for beside the first `statfs` of a mount (P1).

| | Before | Now |
| --- | ---: | ---: |
| CRC32C of a metadata block, C2 / C3 | 11.5 / 11.4 µs | 1.1 / 1.3 µs |
| Decode a bitmap block, then sum it up | 61 to 194 µs | 1.4 to 4.6 µs |
| 4 KiB overwrite with `fsync`, processor time of the server | 976 µs | 351 µs |
| 128 KiB overwrite of a fragmented file with `fsync`, the same | 10.9 ms | 1.5 ms |
| First `statfs` of a 1 TiB group, one thread | 547 ms | 35 ms |

**Nothing else changed**: the bytes on disk, the journal order, durability, the default commit order, reserves, limits of work and
memory, which failure is reported, and Q8. Every checksum, validation and comparison with a summary still happens, equally often
([counts](#calls-and-device-requests)). No dependency, no `unsafe`, no heap. How a mount schedules a count is as it was.

All times are observations on one machine. None is a bound.

## Machine and method

A virtual machine with 4 processors (Intel Xeon, 2.1 GHz, 48 KiB L1 data and 2 MiB L2 cache for each core), 15 GiB of memory, Linux 6.18.44,
rustc 1.97.0, the release profile of the workspace, no other flags. Images are new files on ext4. Every flush reaches the kernel's disk, which is
mounted without barriers, so flushes are cheap. It is neither the PERF1 guest nor PERF5 hardware, so **no [registered
limit](format1.md#timed-limits) is met or missed by these numbers**.

| Build | Revision |
| --- | --- |
| Baseline | `4407c9e`, the measuring tools on the code of `c732d38` |
| CRC only | `cd8e73a` |
| Bitmap only | `4407c9e` with `391594b` picked onto it. The two changes touch different files |
| Both, the candidate | `391594b`. Later commits change tests, tools and documents |

The harness for the mounts is that of `312564b`, and so is the study of P1. Its baseline is that file on the code of `4407c9e`.

Timing, profiles, counts and correctness checks ran apart from each other. Timed builds have no counter and no profiler.

| What | Command | Rows |
| --- | --- | --- |
| Functions | `cargo run --release -p astrafs-simulator --example metaperf crc`, and `library`. 31 rounds, the cases in rotating order | [micro](metaperf1-micro.csv) |
| Short inputs, and C2 and C3 again | The same example with `short`, then `library`, 5 times each. Added in the review | [short](metaperf1-short.csv) |
| Mounts, two builds in pairs | `ASTRAFS_BASE=OLD MATCHED_MORE=1 bash platform/linux/examples/matched/run.sh WORK 12`, at that time with [v3 built in](format2-mount.md#the-reference-v3) | [matched](metaperf1-matched.csv), [mounts](metaperf1-mounts.csv) |
| Four builds and one variant | The same workloads on format 2, 5 trials, rotating and in every second trial reversed | [variants](metaperf1-variants.csv) |
| More pairs of version 3 | Its six workloads, 40 pairs | [v3](metaperf1-v3.csv) |
| Reclamation in the simulator | `format2_orphans costs::processor_time --exact --nocapture`, 5 times each, alternating | [reclaim](metaperf1-reclaim.csv) |
| P1 | `METAPERF1=DIR GIB=1024 TRIALS=5 cargo test --release -p astrafs-linux --lib study:: -- --ignored --nocapture --test-threads=1` | [counts](metaperf1-p1-counts.csv), [requests](metaperf1-p1-requests.csv), [mounts](metaperf1-p1-mounts.csv) |

Inputs are fixed by the code and the number of the trial. The two builds of a path run right after each other, each first in six of the 12
trials, and the paths rotate and reverse. Both builds get their calls from the same program. Processor time is `schedstat` of all threads
of the server. The tables show medians over trials of each build, and as ratio the median of the ratios inside the pairs.

## The baseline, again

A new profile of `c732d38`, 2,999 samples a second with call chains. The time of a checksum inside another function counts only as checksum.
Shares are of all samples of the server:

| Workload | Processor time of one operation | CRC32C | `Bitmap::summary` | Check of the bitmap's body |
| --- | ---: | ---: | ---: | ---: |
| 4 KiB overwrite, `fsync` | 1.02 ms | 44% | 10% | 10% |
| 128 KiB overwrite, `fsync`, fragmented | 10.65 ms | 41% | 28% | 21% |
| 128 KiB overwrite, `fsync`, long extents | 1.22 ms | 35% | 6% | 10% |
| Truncate of 4 MiB in one-block extents | 43.3 ms | 35% | 34% | 26% |
| Unlink of a 4 KiB file | 2.98 ms | 58% | 4% | 5% |
| Rename, directory `fsync` | 1.35 ms | 46% | 0 | 0 |
| First random 4 KiB read | 0.11 ms | 36% | 0 | 0 |

The 42% and 38% of the older profile are confirmed for the checksum. Its 17% and 31% for bitmaps are 20% and 49% here. The fragmented file has one
extent for each block in every round, which the older workload did not ensure. The [80% of the
reclamation](format2-orphans.md#costs) was a count of instructions in the simulator and is not a share of time. In this profile the three functions
together are 96% of the fragmented truncate.

## CRC32C

[`checksum.rs`](../core/src/checksum.rs) takes 16 bytes for each step with 16 tables, then words of 4 bytes, then single bytes. The interface
in pieces is the same, so is every caller, and with it the [coverage](format1.md#checksum-coverage) of each checksum. C3 still
leaves out the 15 record fields, and the records keep their own checks.

The first table chose the design. **Its rows are prototypes** of the [example](../platform/simulator/examples/metaperf.rs), which all end with
single bytes. The core has the loop of the last one, and then takes a rest of four bytes or more in words. So it differs at 4, 15, 60, 252 and
4,092 bytes, and its own numbers follow below. Median time in ns. *Cold* means that the L1 data cache was full of other data, and has the 2,135
ns of filling it taken off:

| Design | Tables | 4 bytes | 15 | 60 | 252 | 4,092 | 4,092, cold |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| A byte at a time, before | 1 KiB | 4.2 | 15.4 | 107 | 647 | 11,501 | 11,584 |
| Half a byte | 128 bytes | 5.9 | 29.6 | 183 | 862 | 14,414 | 14,501 |
| 4 bytes | 4 KiB | 3.3 | 7.4 | 32 | 224 | 4,287 | 4,401 |
| 8 bytes | 8 KiB | 4.2 | 9.8 | 27 | 146 | 2,857 | 2,954 |
| 8 bytes, in two words | 8 KiB | 4.6 | 9.1 | 22 | 105 | 2,156 | 2,242 |
| 16 bytes | 16 KiB | 5.2 | 16.0 | 30 | 89 | 1,153 | 1,341 |
| **16 bytes, in words**, the loop of the core | 16 KiB | 5.7 | 16.2 | 30 | 88 | 1,119 | 1,267 |

**The function that ships**, called as `envelope::checksum` on a real block, in two runs of each build:

| Checksum of 4,092 bytes | Before | Now |
| --- | ---: | ---: |
| C2 | 11.46 and 11.49 µs | 1.10 µs |
| C3, with its 15 masked fields | 11.42 and 11.48 µs | 1.33 µs |

In the five later runs C2 took 1.10 to 1.55 µs and C3 1.33 to 1.71. The machine is shared, and two of the runs were slow.

**Short inputs.** The core's own function is private. `metaperf short` times a copy of its steps, which has the same result, at every length from
0 to 47. Medians of 5 runs in ns:

| | 0 bytes | 1 | 4 | 7 | 8 | 15 | 24 | 60 | 252 | 4,092 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| A byte at a time, before | 3.5 | 4.0 | 5.2 | 7.0 | 8.5 | 18.6 | 30.5 | 114 | 657 | 11,700 |
| 16 bytes in words, the prototype | 4.2 | 4.9 | 6.5 | 7.9 | 8.4 | 19.9 | 15.9 | 32.9 | 93.7 | 1,203 |
| **Copy of the core's steps** | 6.3 | 6.6 | 5.7 | 6.5 | 7.0 | 9.5 | 8.8 | 22.1 | 68.4 | 1,137 |

- **What short inputs cost.** Below 8 bytes the copy took up to 3.6 ns more than the old loop in a run, most of it at 0 to 3 bytes. At 8 and 9
  bytes it was not slower in any run, and from 10 on it was faster in each. These are observations of a copy, and no worst case. The short inputs
  in use are masked fields of 4 bytes inside a block and records of 60 to 252 bytes.
- **Why 16 bytes.** Only the first word of a step waits for the step before it. In whole mounts the candidate used about 4% to 26% less processor
  time than the variant with 8 bytes, by the medians of the 11 workloads. In the other direction the variant used about 4% to 34% more.
- **The smaller tables** lose. Half a byte for each step is slower than before.
- **Size.** 16 KiB of read-only tables instead of 1. The text of the server's binary grew by 18.0 KiB to 2,230,720 bytes, 0.8%. The bitmap change
  is 2.0 KiB of it. The tables are a third of the L1 data cache here, and that is the price that the cold column shows.
- **Stack.** The [measured use](format2-orphans.md#costs) of the cases for names, files, orphans and FSCK is the same in both builds, 15 KiB at
  most.

## Bitmap blocks

[`free.rs`](../core/src/format2/free.rs) reads the 4,028 bytes as 503 words of 64 bits and one of 32. The missing 32 bits count as allocated.

- **The body** has to have set bits in the fixed blocks at the front and past the end of the group. Before, each of the 32,224 bits was compared with
  both limits. Now only the words are read where this page meets one of them, which in most pages is none. The first wrong
  bit is found in the same order, with the same item, address and error.
- **The summary** adds the clear bits of each word, and carries the run at its end into the next. A word of one kind takes a
  short way. A run inside a word is looked for only if the word has enough clear bits to beat the longest so far.

Median time in µs. *Decode* is the checksum, the envelope and the body:

| Page | Decode, before | CRC only | Bitmap only | Both | Summary, before | Now |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Free | 38.1 | 26.8 | 11.5 | 1.13 | 28.9 | 0.29 |
| Full | 38.3 | 27.1 | 11.5 | 1.13 | 27.8 | 0.56 |
| Alternating bits | 37.6 | 26.8 | 11.5 | 1.13 | 23.0 | 2.09 |
| Random bits | 37.3 | 26.6 | 11.5 | 1.12 | 156.6 | 3.47 |
| One of 64 blocks used | 38.2 | 27.5 | 11.5 | 1.13 | 31.4 | 1.31 |
| One of 64 blocks free | 37.9 | 27.0 | 11.5 | 1.13 | 30.5 | 1.27 |
| One long extent | 38.0 | 26.6 | 11.5 | 1.13 | 27.4 | 0.48 |
| First of the group | 34.6 | 25.2 | 11.6 | 1.14 | 28.4 | 0.33 |
| Last of the group, partial | 47.1 | 37.5 | 12.6 | 2.21 | 23.6 | 0.55 |

A first run of the baseline had 31 µs instead of 38 for the decode, with the same binary. The gain is far above that.

## End to end

12 trials, format 2, medians. The first six rows are the [documented workloads](format2-mount.md#timings) in their original order. The
others begin with an equal layout for `fsync` and `fdatasync`: each round lays the file out again outside of the timed part.

| Workload | Operations a second | Ratio (range) | Processor time, µs | Ratio | Median latency, ms | 99th percentile, ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| First random 4 KiB read | 5,317 → 7,949 | 1.55 (0.61–2.11) | 110 → 71 | 0.62 | 0.16 → 0.11 | 0.48 → 0.41 |
| 4 KiB overwrite, `fsync` | 651 → 1,345 | 2.09 (1.62–2.52) | 976 → 351 | 0.36 | 1.44 → 0.68 | 2.62 → 1.73 |
| 4 KiB overwrite, `fdatasync` | 696 → 1,377 | 2.06 (1.19–2.38) | 955 → 365 | 0.37 | 1.38 → 0.66 | 2.35 → 1.62 |
| 128 KiB overwrite, `fsync` | 222 → 655 | 2.86 (1.54–3.54) | 3,693 → 844 | 0.24 | 2.79 → 1.25 | 12.11 → 3.07 |
| 128 KiB overwrite, `fdatasync` | 513 → 871 | 1.67 (1.41–1.95) | 1,270 → 572 | 0.46 | 1.90 → 1.11 | 2.98 → 2.26 |
| Rename, directory `fsync` | 621 → 994 | 1.66 (1.31–2.02) | 1,147 → 610 | 0.51 | 1.56 → 0.95 | 2.89 → 1.82 |
| 128 KiB, fragmented, `fsync` | 85 → 440 | 5.50 (4.39–6.02) | 10,898 → 1,489 | 0.13 | 11.62 → 2.15 | 15.06 → 3.96 |
| 128 KiB, fragmented, `fdatasync` | 80 → 415 | 5.41 (4.30–5.80) | 11,529 → 1,586 | 0.13 | 12.14 → 2.26 | 16.02 → 3.67 |
| 128 KiB, long extents, `fsync` | 523 → 819 | 1.61 (1.04–1.81) | 1,184 → 608 | 0.49 | 1.87 → 1.19 | 3.14 → 2.08 |
| 128 KiB, long extents, `fdatasync` | 515 → 818 | 1.56 (1.39–1.93) | 1,197 → 597 | 0.50 | 1.89 → 1.18 | 2.69 → 1.99 |
| Unlink of a 4 KiB file | 283 → 743 | 2.60 (2.18–3.04) | 2,745 → 895 | 0.33 | 3.45 → 1.30 | 5.50 → 2.32 |
| Truncate of 4 MiB, fragmented | 20 → 200 | 10.70 (9.30–11.39) | 48,114 → 3,797 | 0.07 | 48.84 → 4.60 | 52.87 → 5.48 |
| Truncate of 4 MiB, long extents | 203 → 646 | 3.16 (2.61–4.24) | 3,824 → 672 | 0.18 | 4.52 → 1.40 | 5.78 → 1.87 |

A trial has four truncates of each kind, so their 99th percentile is the slowest of four. The reads vary most. In one of 12 pairs the candidate was slower.

**The fragmented truncate is timed until its calls return.** They free 400 to 630 of the 1,024 extents, usually 498 in both builds, and the
background frees the rest afterwards. The [simulator's truncate](#reclamation) counts all of the work.

The other modes and version 3, as operations a second with the ratio, and the ratio of the processor time:

| Workload | Version 3 | Processor | Digests | Processor | `DATA_CHECK` | Processor |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| First random 4 KiB read | 8,350 → 7,797, 0.95 | 1.03 | 3,886 → 7,459, 1.77 | 0.56 | 5,214 → 8,011, 1.52 | 0.59 |
| 4 KiB overwrite, `fsync` | 1,399 → 1,552, 1.00 | 0.86 | 699 → 1,529, 2.16 | 0.36 | 760 → 1,717, 2.20 | 0.33 |
| 4 KiB overwrite, `fdatasync` | 1,505 → 1,597, 1.03 | 0.87 | 681 → 1,468, 2.14 | 0.36 | 750 → 1,615, 2.17 | 0.34 |
| 128 KiB overwrite, `fsync` | 609 → 775, 1.27 | 0.58 | 231 → 629, 2.83 | 0.25 | 238 → 664, 2.82 | 0.26 |
| 128 KiB overwrite, `fdatasync` | 601 → 896, 1.44 | 0.53 | 478 → 833, 1.76 | 0.44 | 556 → 850, 1.62 | 0.48 |
| Rename, directory `fsync` | 956 → 986, 1.01 | 0.85 | 605 → 1,157, 1.77 | 0.48 | 630 → 1,074, 1.75 | 0.50 |
| 128 KiB, fragmented, `fsync` | | | 83 → 392, 5.15 | 0.13 | 80 → 372, 4.72 | 0.17 |
| 128 KiB, fragmented, `fdatasync` | | | 84 → 404, 5.35 | 0.13 | 79 → 372, 4.79 | 0.17 |
| 128 KiB, long extents, `fsync` | 588 → 812, 1.40 | 0.56 | 538 → 786, 1.51 | 0.54 | 527 → 960, 1.78 | 0.44 |
| 128 KiB, long extents, `fdatasync` | 616 → 790, 1.29 | 0.56 | 559 → 881, 1.56 | 0.49 | 566 → 962, 1.69 | 0.48 |
| Unlink of a 4 KiB file | | | 276 → 773, 2.79 | 0.31 | 298 → 806, 2.68 | 0.32 |
| Truncate of 4 MiB, fragmented | | | 20 → 207, 10.58 | 0.08 | 20 → 205, 10.39 | 0.08 |
| Truncate of 4 MiB, long extents | | | 176 → 631, 3.49 | 0.18 | 186 → 575, 3.25 | 0.17 |

The fixed catalog of version 3 holds neither a file with an extent for each block nor the small files, so these rows are empty.

**The first read of version 3** was slower with the candidate in 10 of the 12 pairs. That path computes no checksum. 40 more pairs did not
repeat it: ratio 1.00, faster in 20 of 40, processor time 78.6 and 79.3 µs. In the same 40 pairs the other five workloads used less
processor time every time, with ratios of 0.54 to 0.87.

Against the other file systems, as the median of the ratios inside a trial, before → now:

| Workload | Format 2 / version 3 | Digests | `DATA_CHECK` | ext4, op/s | XFS, op/s | XFS / format 2 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| First random 4 KiB read | 0.67 → 1.11 | 0.58 → 1.01 | 0.67 → 1.04 | 15,971 | 16,864 | 3.3 → 2.0 |
| 4 KiB overwrite, `fsync` | 0.47 → 0.95 | 0.49 → 0.97 | 0.52 → 1.09 | 6,276 | 7,725 | 11.9 → 5.8 |
| 4 KiB overwrite, `fdatasync` | 0.45 → 0.85 | 0.45 → 0.94 | 0.50 → 1.00 | 8,603 | 8,033 | 11.8 → 5.6 |
| 128 KiB overwrite, `fsync` | 0.36 → 0.81 | 0.37 → 0.81 | 0.39 → 0.89 | 1,892 | 2,280 | 10.5 → 3.5 |
| 128 KiB overwrite, `fdatasync` | 0.84 → 0.96 | 0.80 → 0.97 | 0.89 → 1.03 | 2,364 | 2,397 | 5.1 → 2.9 |
| Rename, directory `fsync` | 0.62 → 1.01 | 0.65 → 1.15 | 0.62 → 1.09 | 1,761 | 6,830 | 11.4 → 6.8 |

Version 3 is the same build as format 2 in each ratio, so it became faster too. ext4 and XFS run in the kernel. Peak memory in the timed run is
7.9 MiB in both builds, and 6.0 for version 3.

### What each change gives

5 trials on format 2, elapsed / processor time of one operation in µs, medians:

| Workload | Baseline | Bitmap only | CRC only | Both | Both, with 8 bytes a step |
| --- | ---: | ---: | ---: | ---: | ---: |
| First random 4 KiB read | 99 / 84 | 99 / 83 | 60 / 49 | 61 / 49 | 64 / 52 |
| 4 KiB overwrite, `fsync` | 1,339 / 892 | 1,088 / 684 | 834 / 492 | 593 / 300 | 643 / 342 |
| 128 KiB, fragmented, `fsync` | 11,320 / 10,457 | 5,784 / 4,976 | 7,042 / 6,242 | 1,994 / 1,322 | 2,338 / 1,657 |
| 128 KiB, long extents, `fsync` | 1,627 / 1,034 | 1,507 / 891 | 1,315 / 687 | 1,064 / 522 | 1,133 / 545 |
| Rename, directory `fsync` | 1,482 / 1,068 | 1,392 / 1,053 | 766 / 502 | 775 / 511 | 830 / 548 |
| Unlink of a 4 KiB file | 3,137 / 2,570 | 2,881 / 2,291 | 1,496 / 1,066 | 1,124 / 759 | 1,254 / 888 |
| Truncate of 4 MiB, fragmented | 45,534 / 44,296 | 17,880 / 16,660 | 31,540 / 30,237 | 4,167 / 3,352 | 5,462 / 4,506 |
| Truncate of 4 MiB, long extents | 4,338 / 3,500 | 2,369 / 1,518 | 3,323 / 2,393 | 1,276 / 548 | 1,376 / 668 |

Reads and renames do not look at bitmaps, so only the checksum helps them. Each change can be reverted alone.

### Calls and device requests

A copy of each build with counters, one run of its own, for one operation:

| Workload | CRC32C calls | Bytes | Bitmap checks | Summaries | Reads | Writes | Bytes written | Flushes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| First random 4 KiB read | 6.0 | 13,032 | 0 | 0 | 1.0 | 0 | 0 | 0 |
| 4 KiB overwrite, `fsync` | 52.4 | 141,470 | 4.1 | 3.1 | 0.02 | 5.2 | 21,152 | 2.0 |
| 128 KiB, fragmented, `fsync` | 357.8 | 1,414,057 | 97.1 | 96.1 | 0.02 | 36.8 | 150,528 | 2.0 |
| 128 KiB, long extents, `fsync` | 45.0 | 134,220 | 4.0 | 3.0 | 0 | 36.0 | 147,456 | 2.0 |
| Rename, directory `fsync` | 101.1 | 209,964 | 0 | 0 | 0 | 3.0 | 12,432 | 1.0 |
| Unlink of a 4 KiB file | 312 | 558,000 | 6.1 | 4.1 | 0.05 | 10.5 | 43,000 | 2.1 |
| Truncate of 4 MiB, fragmented, until it returns | 1,316 | 5,170,032 | 503.8 | 499.8 | 0 | 25.5 | 104,448 | 4.0 |
| Truncate of 4 MiB, long extents | 112.5 | 345,150 | 36.0 | 34.0 | 0 | 6.0 | 24,576 | 2.0 |

**Both builds have the same numbers in 10 of the 11 workloads**, at the two decimals of the [rows](metaperf1-counts.csv). In the unlinks the
calls and bytes of checksums and the writes and bytes written differ by at most 0.4%. The bitmap checks, summaries and flushes are equal. Two
other counters differ more: bytes read for one unlink, 224 to 208 or 7.1% less, and cache lookups, 2.97 to 2.69 or about 9.4% less. The first is
a single read of 4 KiB in 256 operations. This is one run of each build with counters, so it shows no lasting change of either. Runs of one build
differ as well, because the background reclamation meets the unlinks at different points. For the same reason a repeat of the fragmented truncate
can have another share of the work, in either build. In the 12 trials the bytes that the server wrote were equal in 41 of 48 pairs, and 120 bytes
apart in the others. That count includes the replies to the kernel, and 120 bytes is one reply with attributes. The deterministic costs, prices,
limits and traces that the simulator suites print are the same line for line.

### What is left

The candidate under the same profiler. Shares of all samples of the server:

| Workload | CRC32C | Bitmap check and summary | Bit loops of the allocator | Other user code | Copies | Kernel, flush | Kernel, other |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 KiB overwrite, `fsync` | 12% | 1% | 1% | 20% | 2% | 27% | 37% |
| 128 KiB, fragmented, `fsync` | 26% | 4% | 9% | 32% | 3% | 11% | 16% |
| 128 KiB, original order, `fsync` | 14% | 2% | 17% | 22% | 5% | 14% | 26% |
| Rename, directory `fsync` | 8% | 0 | 0 | 21% | 1% | 9% | 61% |
| Unlink of a 4 KiB file | 18% | 1% | 0 | 25% | 3% | 13% | 40% |
| Truncate of 4 MiB, fragmented | 45% | 6% | 0 | 22% | 4% | 7% | 16% |

In absolute terms the checksums of a 4 KiB overwrite went from 0.45 to 0.08 ms, and those of the fragmented overwrite from 4.33 to 0.57 ms. Next come:

1. The kernel's part, which is requests through FUSE, wakeups and flushes.
2. Blocks that are checked again at each use, also from the cache. 52 checksums for a 4 KiB overwrite is a matter of design, not of the loop.
3. The loops that still go bit by bit in the allocator, to choose, cover and assign blocks. They were 1% before.

## Reclamation

The simulator's [truncate of one-block extents](format2-orphans.md#costs), by the slots for released extents. Medians of 5 runs:

| Slots | Steps | Step, before | Now | Its commit, before | Now |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 16 | 195 | 1.77 ms | 0.18 ms | 0.46 ms | 0.06 ms |
| 32 | 74 | 3.65 ms | 0.25 ms | 0.64 ms | 0.07 ms |
| 64 | 34 | 6.60 ms | 0.49 ms | 1.02 ms | 0.12 ms |
| 128 | 16 | 12.71 ms | 0.86 ms | 1.74 ms | 0.19 ms |
| 256 | 7 | 24.87 ms | 1.75 ms | 3.37 ms | 0.35 ms |

Steps and freed blocks are the same. **Each released extent still costs a full decode and a sum, also beside the one before in the same bitmap
block**: 504 and 500 of them for 498 releases in the mounted truncate. Each release also computes about 2.6 checksums. By the profile, checksums,
checks and sums are now about half of the 3.8 ms of this truncate, or roughly 2 ms. An overwrite of a fragmented file does it three times for
each extent that it replaces. That is the most that keeping the decoded page between two releases could save. It would change how long a
validation counts, so it is [open](TODO.md#performance-and-storage-experiments) and not part of this work.

## P1: the first question for the space

The first `statfs` counts the committed bitmap, in portions of 1,024 blocks. The group's lock is free between two portions, for a pause of
0.2 ms, but the worker is not. [FIX3](format2-fix3.md#what-it-costs) could not tell the two waits apart.

[`study.rs`](../platform/linux/src/format2/engine/study.rs) asks the engine of a mount through copies of the server's queue and workers. Beside
the questions run three clients: random 4 KiB reads, single durable 4 KiB writes, and new files with create, write, sync and close. It is
compiled only for tests, and what measures times runs only by hand. A second test measures the real mount from outside.

**Files.** `METAPERF1` names a directory that exists and may hold other files. Each test makes a new directory `metaperf1-PROCESS-NUMBER` in it,
takes the next number if a name is in use, and keeps its image and its mountpoint there. At its end it removes these by name and nothing
recursively. If the unmount is not certain, or if the directory holds something else, it stays and the test prints its path. A killed test leaves
it too. Then unmount `root` in it if it is still mounted, look inside, and remove it by hand. The revisions that measured the numbers here did
not do this: they replaced `DIR/1024g.img` or `DIR/GIBg.img` and used `DIR/root`.

- **The size of a portion** is set and put back under one lock, because `set_budget` stays in the ledger. A test shows that later calls stop
  after 1,024 blocks again. In the core, searches and reservations between two small portions keep their results.
- **Overlap.** With four callers all four questions had begun before the first got its answer, in every trial of 1 TiB and 15 TiB with `Keep` and
  `Return`.
- **Controls.** No question at all, and a count that is there already.
- **Cold** means that the host has dropped the pages of the image. Each other run has a new ledger and warm pages.

**What was checked, and what was only timed:**

| Where | The free count of the answers |
| --- | --- |
| Timed runs of the study | Each answer had to be positive. After the clients had removed their files, a later question was compared with a new ledger on the image, in the first trial and up to 1 TiB. That says nothing about the earlier answers |
| Control of the study, added in the review | Every answer is equal to the clear bits of the bitmap homes, counted from the image without the core. `Keep`, `Return` and `Own`, one and four questions with one worker, four with four. Nobody writes, no portion begins before all questions are asked, and the bitmap is the same after each run |
| Timed runs of the real mount | Not checked. The result of `statvfs` was thrown away |
| Real mount in the [mounted suite](../platform/linux/src/format2/tests/space.rs) | One question with changes between its portions is equal to the bitmap after them, in a group of four bitmap blocks and in all three modes |

The control runs in CI with 5 bitmap blocks and portions of 1 and 2. `first_question` repeats it before its timed part with portions of 64 and
1,024. At 1 TiB all 54 answers were right. It has no changes between portions. Those are covered in the core and on the mount with the production
schedule, and not with `Return` and `Own`.

### The count itself

One worker, portions of 1,024, medians:

| Group | Bitmap blocks | Before | Now | Processor time for a block, before | Now | Now, cold pages |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 16 GiB | 131 | 10.1 ms | 1.3 ms | 64 µs | 3.7 µs | 1.6 ms |
| 1 TiB | 8,331 | 547 ms | 31 ms | 65 µs | 3.2 µs | 38 ms |
| 15 TiB | 124,955 | | 460 ms | | 3.4 µs | 549 ms |

Each block is read once, in 1, 9 and 123 portions. One portion holds the lock for 3.3 ms, before 66 ms. The images are sparse files, and their
disk is fast. On a slow disk the cold reads would dominate: 33 MiB for 1 TiB.

### On a real mount

Two runs of 10 trials at 1 TiB, and 3 trials at 15 TiB, 1 of them before. *Median / maximum* in ms:

| 1 TiB | `statfs` | Read | Durable write | Create, write, sync, close |
| --- | ---: | ---: | ---: | ---: |
| 1 thread, 1 question, before | 547 / 556 | 542 / 557 | 542 / 557 | 552 / 562 |
| **now** | 35 / 42 | 34 / 42 | 35 / 42 | 38 / 45 |
| 4 threads, 1 question, before | 567 / 607 | 69 / 172 | 69 / 177 | 154 and 278 / 519 |
| **now** | 40 / 45 | 4.5 / 10 | 4.6 / 9.7 | 16 / 34 |
| 4 threads, 4 questions, before | 556 / 600 | 548 / 600 | 3 and 416 / 611 | 560 / 615 |
| **now** | 34 / 37 | 24 / 35 | 29 / 35 | 36 / 38 |
| 4 threads, counted already, now | 0.4 / 1.3 | 0.5 / 1.3 | 0.7 / 1.3 | 2.4 / 4.3 |
| 4 threads, no question, now | | 0.5 / 4.0 | 0.6 / 4.0 | 2.4 / 7.9 |

At 15 TiB one question took 8.7 s before and 0.54 s now, with one thread. Other requests waited that long too. At 16 GiB it is 1 ms.

The medians are the middle of the two runs' medians, or both where they are far apart: a request waits for whole portions, or for the whole count
if no worker is left. Most runs beside a question have 10 to 20 samples of a kind, too few for a tail. The [rows](metaperf1-p1-mounts.csv) have
the number of samples, and a 95th percentile from 40 on.

### Portions and schedules

The candidate at 1 TiB, 5 trials. **Keep** is the mount as it is: the worker sleeps and goes on. **Return** gives the worker back between two
portions, and one worker at a time counts for
all questions. **Own** counts on a thread beside the workers. Reads and the four calls for a new file in ms, median / 95th percentile / maximum:

| Workers, questions | Schedule | Portion | Whole count | Lock held at most | Read | New file, four calls |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1, 1 | Keep | 16 | 194 | 0.19 | 191 / – / 197 | 195 / – / 198 |
| | | 32 | 109 | 0.22 | 104 / – / 112 | 111 / – / 115 |
| | | 64 | 68 | 0.34 | 67 / – / 74 | 70 / – / 77 |
| | | **1,024** | 31 | 5.0 | 30 / – / 33 | 32 / – / 36 |
| | Return | 16 | 163 | 0.20 | 0.7 / 1.4 / 3.5 | 2.9 / 4.7 / 7.5 |
| | | 32 | 99 | 0.28 | 0.9 / 1.6 / 6.4 | 3.4 / 5.4 / 9.7 |
| | | 64 | 62 | 0.44 | 1.2 / 2.0 / 5.0 | 4.7 / 7.3 / 9.3 |
| | | 1,024 | 31 | 4.6 | 10 / – / 13 | 21 / – / 28 |
| | Own | 64 | 119 | 1.0 | 1.1 / 2.1 / 3.5 | 4.5 / 7.1 / 9.7 |
| | | 1,024 | 35 | 4.9 | 7.3 / – / 9.4 | 13 / – / 29 |
| 4, 4 | Keep | 16 | 59 | 0.19 | 1.3 / – / 64 | 58 / – / 67 |
| | | 64 | 46 | 0.58 | 1.8 / – / 46 | 47 / – / 48 |
| | | **1,024** | 32 | 4.8 | 9.5 / – / 32 | 33 / – / 36 |
| | Return | 16 | 488 | 0.14 | 0.7 / 1.4 / 5.0 | 2.7 / 4.0 / 8.7 |
| | | 32 | 262 | 0.91 | 0.7 / 1.6 / 4.9 | 2.8 / 4.6 / 8.8 |
| | | 64 | 166 | 0.39 | 0.9 / 1.8 / 3.8 | 3.7 / 5.7 / 8.1 |
| | | 1,024 | 41 | 4.9 | 4.4 / 6.6 / 8.3 | 13 / – / 19 |
| | Own | 64 | 159 | 0.40 | 0.8 / 1.7 / 4.1 | 3.4 / 5.1 / 7.0 |
| | | 1,024 | 39 | 4.8 | 4.1 / 5.0 / 6.0 | 10 / – / 19 |
| 4, 1 | Keep | 64 | 179 | 0.68 | 1.0 / 2.0 / 4.2 | 4.0 / 6.0 / 7.0 |
| | | **1,024** | 41 | 4.7 | 4.6 / 6.2 / 9.0 | 13 / – / 19 |

Single durable writes are close to the reads in every row. The rows for all sizes, for 16 GiB and 15 TiB, for cold pages, for the
baseline and with the waits apart are in the files.

- **The wait is for a worker.** With one worker and the schedule of the mount, a read waited all of its 30 ms for the worker and nothing for the
  lock. With four workers and one question it is the other way round: 0.09 ms for a worker and 4.4 ms for the lock.
- **A smaller portion alone makes it worse** when every worker counts. The lock is held for less time, but the pauses make the count longer, and
  the worker is occupied for all of it: 194 ms instead of 31. Only with a free worker do small portions help.
- **Returning the worker** ends that. With portions of 64 blocks a read took 5.0 ms at most instead of 33. The count takes twice as long with one
  worker, and five times as long beside this load on four.
- **A thread of its own** gives about the same and costs a thread for each group.

### Recommendation

**The schedule of a mount stays as it is.** The longest wait of another request at 1 TiB fell from 0.6 s to under 0.05 s without touching it.
Returning the worker is a [separate item](TODO.md#performance-and-storage-experiments) before groups of many TiB are qualified. The reply would
then wait outside of any worker, so unmount, shutdown and the [lifetime of replies](harden4.md) need a review of their own.

At 15 TiB, with four workers and four questions, both trials:

| Schedule, portion | Longest read | Whole count |
| --- | ---: | ---: |
| `Keep`, 1,024, as in a mount | 484 ms | 437 and 495 ms |
| `Return`, 1,024 | 9.2 ms | 590 and 619 ms |
| `Return`, 64 | 5.5 ms | 2,842 and 3,122 ms |

**`Return` with 1,024 blocks merits further study.** It takes away nearly all of the wait and the count takes 25% to 35% longer. The smaller
portion saves 4 ms more and makes the count about six times as long as `Keep`. No size is decided. Both rows of `Return` were measured only in
the experiment, with two trials.

The study is not that implementation. It has no unmount or shutdown while a question waits.

## Requirements and tests

| Requirement | Test |
| --- | --- |
| CRC32C against a bitwise reference and the old loop: known values, empty and short input, lengths up to a block, every remainder and offset | [checksum.rs](../core/src/checksum.rs): `castagnoli_check_values`, `all_lengths_and_offsets_match_the_references` |
| One update against every split | `all_splits_match_one_update`, `pieces_match_one_slice` |
| C2 and C3 of real blocks. Each of the 4,096 bytes changes a checksum or belongs to the 60 masked ones | [blocks.rs](../core/tests/format2/blocks.rs): `both_coverages_match_the_reference_byte_by_byte` |
| Records keep their own checks, vectors are byte-identical | [Codec tests](format2-codecs.md) and golden vectors, unchanged |
| Version 3 and older callers | Their suites, unchanged, and [golden images](format2-fsck.md) with a check in Python |
| Summaries against a model that goes bit by bit: all patterns of 12 bits at the borders of bytes, words and the body, single runs of 1 to 200 blocks, whole pages of many kinds | [free/tests.rs](../core/src/format2/free/tests.rs): `summaries_of_all_small_patterns`, `summaries_of_single_runs`, `summaries_of_whole_pages` |
| The first wrong bit, also with several, in every part of groups of one and several bitmap blocks, with borders off a word | `bodies_match_the_model_in_every_part_of_a_group` |
| The same choices, refusals and stale-summary reports of the allocator | Reference allocators of [format2_trees](format2-trees.md) and the FSCK suites, unchanged |
| Small portions leave the limits of searches and reservations | [search.rs](../platform/simulator/tests/format2_trees/search.rs): `small_portions_of_a_count_leave_other_limits_alone` |
| Changes on both sides of the count, commits, checkpoints, dropped plans, retries | [space.rs](../platform/simulator/tests/format2_orphans/space.rs): `changes_on_both_sides_of_the_frontier`, `a_count_follows_every_change` |
| Exact answer or error, pins before homes, no answer in parts | The [F9 and D1 tests](format2-fix3.md#tests), unchanged |
| Every answer of each experimental schedule against the bitmap | [study.rs](../platform/linux/src/format2/engine/study.rs): `every_reply_is_the_count_of_the_bitmap` |
| The study leaves files of others alone | `files_of_others_stay_as_they_are` |
| The limit of a portion, overlap, reads of the count, the state at the end | `the_limit_of_a_portion_stays_in_it` and `first_question`, by hand |

The [native RISC-V job](README.md#risc-v) runs all core tests, with those of the checksum and bitmaps, and `format2_orphans`. No timing runs in CI.

## Limits

- One virtual machine and one kind of processor. A core with a smaller L1 cache gains less from 16 KiB of tables. AArch64 and RISC-V were tested
  and not timed.
- Its flushes are cheap. Where a flush costs more, the ratio of the elapsed time is smaller, and the saved processor time is the same.
- 15 TiB has 2 or 3 trials, and one of the baseline, on the real mount only.
- No other load on the machine, no NUMA, no hardware CRC instructions. Those would need `unsafe` or a dependency.
- `Return` and `Own` were measured in the study only.
