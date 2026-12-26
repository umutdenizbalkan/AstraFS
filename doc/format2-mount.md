# AFS-META2c.7 · The opt-in format 2 mount on Linux

**Seventh part of stage 3 of the [implementation plan](format1.md#implementation-plan),
experimental.** `astrafs` can create and mount format 2 images behind an explicit option. The
layout is not frozen. **A later version may refuse an image of today, so keep nothing in it that
you need.** The mount of the older formats has not changed.

## Results in short

- **Two bugs found and fixed** in META2c.7, both in the new mount. [Below](#bugs-found). A later
  review found [two more](#corrections-after-the-merge): zeros in place of damaged data, and silent
  losses in recovery.
- **Durability:** every change is flushed before its reply, as on the older mount.
- **fstests:** 98 pass, against 80 on version 3. Nothing that passed there fails here, but one test
  passed there and ran out of time here. No crash and no FSCK damage.
- **Timings: every timed guardrail is missed** on the test machine, at 0.36 to 0.87 of version 3.
  The time goes into checksums and bitmaps, not into flushes. [Below](#timings).
- **Memory:** 23.0 MiB at the peak with 1,000 files and 22.6 MiB with 1,000,000. This guardrail is
  met.
- **Not run:** power loss of a virtual machine or a device.

## Use

```sh
astrafs format demo.afs 262144 --experimental-format2
mkdir mnt
astrafs mount demo.afs mnt --experimental-format2    # runs until the unmount
fusermount3 -u mnt                                   # in another terminal
astrafs check demo.afs
```

Both commands print a warning first. Without the option, `format` writes the older formats as
before, and `mount` refuses a format 2 image and names the option. With it, `mount` refuses the
older formats. The version in the header decides, never a guess.

| Option of `format` | Meaning |
| --- | --- |
| `--groups COUNT` | Storage groups. The default is 1 |
| `--journal BLOCKS` | Ring blocks of each group. The default is 1024 |
| `--experimental-digests` | A digest of every data block, two flushes for a commit with data |
| `--experimental-data-check` | The same digests, one flush |

Integrity is off by default. `mkfs.astrafs` takes the same options before the image.

| Option of `mount` | Default | Meaning |
| --- | ---: | --- |
| `--group ID` | the only group | One group. It comes before the opt-in |
| `--groups ID DIR...` | | Several groups, each at its own directory. Before the opt-in |
| `--cache-mib N` | 16 | Cached metadata blocks. 0 turns the cache off |
| `--open-files N` | 4096 | Open files and directories |
| `--inode-state N` | 1024 | Removed inodes that the kernel still refers to |
| `--pinned-blocks N` | whole ring | Metadata that waits in memory for a checkpoint, at least 250 |
| `--held-extents N` | 4096 | Freed extents that wait for a commit or a checkpoint |
| `--threads N` | 4 | Threads that serve requests |
| `--idle-checkpoint SECONDS` | 5 | Fractions work. 0 turns it off |
| `--stats` | off | Print the counts of each group at the unmount |

Each limit holds for each mounted group. The [image tool](management.md) keeps its other rules:
private regular files only, one writer, and no path is ever overwritten.

## How it works

- **No inode table.** An inode number is the FUSE node number. Each request walks the trees on
  disk, through the cache. The code is
  [`engine.rs`](../platform/linux/src/format2/engine.rs), with [memory and
  limits](../platform/linux/src/format2/memory.rs), the [cached
  image](../platform/linux/src/format2/disk.rs), the [FUSE
  calls](../platform/linux/src/format2/server.rs) and the [start and
  end](../platform/linux/src/format2/mount.rs) of a mount.
- **Requests.** Lookup, getattr, readlink, read, readdir, statfs, open files and the sync calls
  share one lock per group, so they **run in parallel with each other**. Every change holds the
  lock alone. A waiting change goes before later readers. Groups never wait for each other. The
  image I/O blocks, as before.
- **Retries.** `Pending` and `CheckpointRequired` stay inside. The mount ends the older truncate
  or runs the checkpoint and repeats the operation.
- **Free space.** Before `ENOSPC` the mount runs a checkpoint, which releases held blocks, and
  finishes the reclamation that is due. Only if neither frees anything does the application see
  the error.
- **Removed files.** An open file lives until its last close. A background thread then frees it in
  bounded transactions. It also goes on with what an earlier mount or a crash has left. While
  requests come in, each step waits up to 5 ms for a pause, and requests run between any two
  steps.
- **Idle checkpoint.** The same thread runs one checkpoint in a group without a commit for 5
  seconds, and only if it has live transactions.
- **Mount.** All chosen groups are examined before the first write. A refusal in any of them fails
  the mount, writes nothing, names the group and the reason and points to `astrafs check`.
- **Recovery** [reports](#recovery-reports) what it discards or installs damaged.
- **Unmount** runs a checkpoint in each group. An orphan that is left goes to the next mount.

## Durability

The [mount of the older formats](linux.md) commits and checkpoints each change before it replies.
Its `fsync`, `fdatasync` and `fsyncdir` add a barrier for the whole group.

**The format 2 mount promises no less.** Each change is at least one transaction, and its commit
is flushed before the reply. A large write or punch can take several. So a completed `write`,
`rename` or `unlink` survives a power cut without any sync call. `fsync`, `fdatasync`, `fsyncdir`
and `close` have nothing left to write. They only report an earlier failure and issue no flush.

Three differences:

- A change rests in the journal, not at its home. The newest one can be lost if one of its journal
  blocks is damaged **after** the acknowledgement. This is the [accepted
  window](q6-q7-outcome.md#policy). The next commit or the idle checkpoint closes it.
- A write that is cut off can leave a prefix that ends at a block boundary, as with several
  requests on the older mount.
- `sync` and `syncfs` flush the host's file systems but do not reach the server: Linux sends
  `FUSE_SYNCFS` only to `fuseblk` mounts and virtiofs. The handler exists and runs a checkpoint.
  Nothing acknowledged depends on it.

The mount turns on no writeback cache. Stores through a shared mapping reach the server with
`msync` or `fsync`.

### Several operations in one commit

The mount does **not** batch. One commit for several operations could save flushes, and
there are two ways:

| Option | Promise | Best case for 4 KiB and `fsync` |
| --- | --- | --- |
| Now: a commit for each operation | A completed call is durable | 1.37 ms |
| Group commit: replies wait for a shared flush | The same | Not below 0.99 ms, and only with parallel callers |
| Delayed commit: reply first, flush at `fsync` or after a time | **Weaker than version 3** | A write followed by its own `fsync` gains nothing |

0.99 ms is measured with [flushes that do nothing](#where-the-time-goes). Version 3 takes 0.54 ms
with all its flushes. So no batching reaches the guardrail on this machine before the processor
time shrinks. The choice is open and belongs to the owner.

## Errors

| Error | When |
| --- | --- |
| `EIO` | Damaged or unreadable metadata, a data block that fails its digest, a tree too high for a [chunk](format2-mappings.md#the-largest-first-step), and everything after a failed write or flush |
| `ENOSPC` | No free space after a checkpoint and all reclamation that is due, or a full [hash bucket](format2-namespace.md) |
| `ENFILE` | The limit of open files |
| `ESTALE` | A file that no longer exists, or a removed inode beyond `--inode-state` |
| `EFBIG`, `ENAMETOOLONG`, `EMLINK` | The limits of the format |
| `EXDEV` | A rename or link between groups, each of which is a mount of its own |
| `EOPNOTSUPP` | `chmod`, `chown`, set times, `mknod`, exchange rename, extended attributes, `O_TMPFILE`, and every `fallocate` but punching a hole |

**One FUSE request is answered whole or with an error.** If any block of a request fails, the answer
is `EIO`, also when earlier blocks were good. Linux takes a short answer for the end of the file, so
the server gives one only there.

**That is no promise for one `read` of an application.** Linux may turn it into several requests, ask
again, and put the answers together. An application can get the good bytes before a damaged block as
a short `read` without an error, and `EIO` from its next `read` there. As always with a short `read`,
only a result of 0 is the end of the file. This is what Linux 6.18 does:

- A normal read asks again page by page after a failed readahead. The good blocks arrive, and only
  the damaged one returns `EIO`.
- A read with `O_DIRECT` that fits into one request fails as a whole.
- A longer one is split into requests of up to 128 KiB. If the first one fails, so does the call. If
  a later one fails, the call returns a prefix. Linux then even goes on through the page cache, so
  with 100 blocks and block 70 damaged the call returned 70 blocks, although the third request
  covers blocks 64 to 95. Another kernel may stop at block 64. A read that starts at 64 or at
  70 returned `EIO`, one of blocks 64 to 69 or from 71 on succeeded.

The server repeats nothing by itself. A digest that does not match stops nothing else. A read that
the image itself refuses counts as a failure of the image, and every later request returns `EIO`,
as below.

One request has at most 128 KiB. The mount asks the kernel for no longer readahead, and refuses a
longer request with `EINVAL` instead of cutting it.

`lseek` for holes takes a whole file for data, because a shared mapping can have filled a hole that
the mount has not seen yet.

**After a failed write or flush** the mount accepts no more changes. The call that met the error
returns `EIO`, and so does each later write, `fsync` and `close`. The failure is known for the
whole image, so all groups of one mount stop. An error in the background shows on the next call.
Mount again to recover. Nothing is retried, because Linux may have dropped the pages.

## Recovery reports

A mount writes these to standard error, with or without `--stats`:

| Event | Message |
| --- | --- |
| The newest transaction is discarded | Group, transaction, the block of its descriptor, and the journal image or the data block that is not valid, with inode and file block. It ends with the transaction after which the group goes on |
| A transaction is installed although data that it wrote is damaged | One line for each such block, with transaction, inode, file block and block. Reads of it return `EIO` |
| Recovery refuses a group | The reason and its evidence, as before. Nothing is written |

A **discard has two possible causes**, and the message names both: a commit that was cut off before
its acknowledgement, which is normal after a crash, or damage to a transaction that was
acknowledged. The journal cannot tell them apart.

The report comes **before the first write of recovery**. Afterwards the evidence is gone: the final
tail starts a new epoch, and `astrafs check` finds nothing to report. So it is also there if
recovery fails later or the machine stops. Keep the output of the mount if you need it.

A clean start and an ordinary replay print nothing. **No message is no proof that nothing is
missing.** If the descriptor of the newest transaction is lost, or its place in the ring holds
something else, the journal ends one transaction earlier and looks complete. This is the [accepted
window](q6-q7-outcome.md#policy), and the mount says nothing about it.

`--stats` adds one line for each group: the newest transaction, how many were replayed with how many
images, discards, damaged blocks, where the scan stopped and why, which tail copies were repaired,
how many summary blocks were rebuilt, and the reads, writes and flushes. Repairs are not warnings,
because they lose nothing. The report names no summary block, only their number.

The report takes a buffer of 4 KiB, keeps nothing and reads nothing from the device. A standard error
that is closed does not stop the mount. The code is
[`report.rs`](../platform/linux/src/format2/report.rs), over
[`recover_observed`](format2-journal.md#behavior) in the core.

## Memory

Peak resident memory of the server with the default limits, one group on a 4 GiB image:

| Files | After creating them | A new mount that reads the attributes of all |
| ---: | ---: | ---: |
| 1,000 | 23,548 KiB | 21,636 KiB |
| 1,000,000 | 23,172 KiB | 21,632 KiB |

The [guardrail](format1.md#timed-limits) allows a difference of the cache budget, 16 MiB. It is
**met**. The older mount needs 5.1 MiB in the [timed runs](#timings) and has fixed tables for 512
inodes.

What the mount holds has a fixed size for each group:

| Part | Default | Grows with |
| --- | ---: | --- |
| Metadata cache | 16 MiB | `--cache-mib` |
| Metadata waiting for a checkpoint | up to 4 MiB | the ring or `--pinned-blocks` |
| Open files, removed inodes, held extents | below 1 MiB | their options |
| One open transaction | up to 1.3 MiB | nothing |
| Buffers of each thread | a reply of up to 128 KiB and a few blocks | `--threads` |

The kernel keeps its own inode and page caches and drops them under pressure. With a very small
`--inode-state`, `fstat` of an open but removed directory can return `ESTALE`.

## Tests

[`format2_mount`](../platform/linux/tests/format2_mount.rs) starts the real command. Every orderly
unmount is followed by a check of the image that must be clean, and so is every restart after a
crash.

| Suite | What it does |
| --- | --- |
| [Sessions](../platform/linux/tests/format2_mount/sessions.rs) | Random operations against a [model](../platform/linux/tests/format2_mount/model.rs) in all three modes and with tight limits: parallel readers, handles kept across rename and unlink, remounts. Also reclamation after a mount while files are written |
| [Kills](../platform/linux/tests/format2_mount/kill.rs) | `SIGKILL` at random points under load, then a mount and a comparison with everything acknowledged |
| [Power cuts](../platform/linux/tests/format2_mount/power.rs) | A [file system below the image](../platform/linux/tests/format2_mount/recorder.rs) records each write and flush of the server. A cut is any place in that log: what was flushed is there, and of the later writes any subset |
| [Faults](../platform/linux/tests/format2_mount/faults.rs) | One failed write or flush in a commit and in an idle checkpoint, and a block that cannot be read |
| [Reads](../platform/linux/src/format2/tests.rs) | A damaged or unreadable block at each place in one request, in all modes, with the reply of the server to each request. Also one direct read of several requests |
| [Reports](../platform/linux/tests/format2_mount/reports.rs) | Discards, installed damage, repairs and refusals in the output of the mount, and the check before and after |
| [Chunk](../platform/linux/tests/format2_chunk.rs) | A write that a mapping tree of 8 levels cannot take, in one of two groups, with every write and flush of the server counted |
| [Limits](../platform/linux/tests/format2_mount/limits.rs) | A full group, 6,000 inodes in one directory, a file above 4 GiB, several groups, the limit of open files, memory |
| [Refusals](../platform/linux/tests/format2_mount/refusals.rs) | Missing and wrong options, a refused recovery byte for byte, the image lock, unsupported calls |

One run on 2026-12-26: 72 kills with about 4,400 acknowledged steps, and 432 restarts from cuts in
logs of 2,000 to 2,300 events each. `ASTRAFS_MOUNT_SEED` and `ASTRAFS_MOUNT_ROUNDS` give other and
longer runs.

A kill alone does not test lost caches, because the host keeps the pages. The recorded log does.
It cuts below the server and above a device: **no real device or virtual machine lost power**, and
a lost block is whole. Torn blocks are tested in the [simulator](format2-crash.md).

### Bugs found

- **`ESTALE` for a removed directory that was still open.** The mount forgot it with its
  name. It now remembers removed directories as it does files.
- **`statfs` reported too much free space.** It took the count of the group anchor, which is
  advisory and lags behind plain data writes. It now takes the count of the allocator.

Both were in the new mount and fixed before the first commit of it. The tests above cover them.

### Corrections after the merge

AFS-META2c-FIX1, 2026-12-26, on `93e90e7`. Two findings of a review were reproduced there and fixed.
The layout, the recovery decisions, the order of writes and flushes and all limits are unchanged.

**1. Damaged data could read as zeros.** The core ends a read before the first bad block and returns
the good bytes, and the mount sent them as a short reply. Linux takes that for the end of the file,
fills the rest of its pages with zeros and corrects the size that it knows. While another process
called `stat` on the file, the size was corrected back and the zeros stayed: **496 of 500 reads of a
damaged block returned zeros and no error.** Now none does.

| One request for blocks 0 to 2 | Reply before | Reply now |
| --- | --- | --- |
| Block 0 is bad | `EIO` | `EIO` |
| Block 1 is bad | 4,096 bytes | `EIO` |
| Block 2 is bad | 8,192 bytes | `EIO` |
| All are good, or the file ends there | Everything up to the end | The same |

The first and the last row are controls. The same held for a failed device read in all three modes,
and for a hole before the bad block. Version 3 returns such errors already. The mount now calls
[`read_whole`](format2-mappings.md#operations). The older `read` keeps its contract.

**2. Recovery lost its findings.** The mount used the result of recovery to go on and dropped the
rest. A discard or damage to installed data was printed nowhere, and a later check cannot find a
discard. Now both are [reported](#recovery-reports). Refusals were reported in full already.

| Requirement | Test |
| --- | --- |
| Each place of a bad block, in one request; the retries of the kernel | `a_damaged_block_fails_the_whole_request`, `an_unreadable_block_fails_the_whole_request` in [Reads](../platform/linux/src/format2/tests.rs) |
| No zeros while the attributes are refreshed: 500 times all healthy bytes, then `EIO` | `a_damaged_block_never_reads_as_zeros` |
| A direct read of several requests, and new reads at the damaged block | `a_direct_read_of_several_requests_ends_before_the_damaged_one` |
| Short only at the end of the file; at most 128 KiB for a request | `sound_reads_end_only_at_the_end` |
| Holes, unwritten blocks, the end of the file, unaligned ranges, mapping trees, across 4 GiB, after a commit, a checkpoint and a recovery; the same device reads for both calls | [whole](../platform/simulator/tests/format2_files/whole.rs), 69 bad blocks for each mode and kind of failure |
| A discard after a bad image or bad data; one with two flushes is none | `a_discard_after_a_bad_image_is_reported`, `a_discard_after_bad_data_is_reported`, `bad_data_with_two_flushes_is_not_a_discard` in [Reports](../platform/linux/tests/format2_mount/reports.rs) |
| Damage in an installed transaction, then `EIO` for its reads | `installed_damage_is_reported` |
| Several damaged blocks, each with its transaction, inode, file block and block | `each_damaged_block_names_its_transaction`; every set of ten blocks of three transactions in `damage_belongs_to_its_transaction` in the [simulator](../platform/simulator/tests/format2/observer.rs) |
| The report comes before the evidence goes | `a_discard_is_reported_before_the_evidence_goes` |
| Tail and summary repairs, refusals, quiet starts, silence | `repairs_are_in_the_counts`, `a_refusal_names_its_evidence`, `a_sound_journal_is_quiet`, `silence_is_no_proof` |
| The evidence is shown once, before any write, with the same operations | `the_evidence_comes_before_the_first_flush` in the [simulator](../platform/simulator/tests/format2/observer.rs), over crashes at each barrier |
| It is never shown at a refusal: missing covered history, gap evidence, a failed image before a valid successor, contradictory tails, spent counters, a device that failed elsewhere, a failed read | `a_refusal_is_never_observed`, there |
| `Chunk` is `EIO`, writes nothing and stops no group | [Chunk](../platform/linux/tests/format2_chunk.rs), in all modes, below. It passed before the corrections too |

**The volume of the `Chunk` test** needs a group that is full but for one block in each of 53 bitmap
blocks and the end. A [second file](../platform/simulator/tests/format2_files/graft.rs) owns
everything else, about 1.9 million blocks, as reserved space that nobody has written. So the check
finds nothing at all in it, and the image stays sparse. The refused calls come in a fresh mount, after
changes and after a recovery. Each time the [file system
below](../platform/linux/tests/format2_mount/recorder.rs) counts 0 writes and 0 flushes, and
contents and attributes are the same. The check is clean after a checkpoint, a recovery and each
remount. The only entry is the free count of an anchor, which may lag.

**Cost.** A healthy read has the same device reads in the same order, and a recovery the same reads,
writes and flushes. The release stack ceilings and measured stacks have not changed. A report needs
4 KiB for as long as it is written.

**Not tested:** a kernel that offers more than 128 KiB of readahead. The one here never did, so the
new limit and its `EINVAL` are by review. Damage was made in the image file, not by a real device.

## fstests

The [harness](fstests1.md#harness-design) has a third mode, `format2`. The run used the
pinned suite, the same 801 tests, four at a time, the limit of 900 seconds and 8 GiB
images. The [results](format2-fstests.csv) have one row for each test. The ext4 control
was run again and gave the same outcome as in the [baseline](fstests1.md) for every
test.

| Outcome | Version 3 | Format 2 | ext4 control |
| --- | ---: | ---: | ---: |
| pass | 80 | 98 | 382 |
| fail | 57 | 50 | 8 |
| timeout | 4 | 6 | 0 |
| not run | 660 | 647 | 409 |
| crash | 0 | 0 | 0 |
| FSCK damage | 0 | 0 | 2 |

773 tests have the same outcome in both. These 28 differ
(`summarize.py compare` prints the list):

| Before | After | Tests | Why |
| --- | --- | --- | --- |
| fail | pass | 001, 006, 013, 100, 241, 464, 471, 604, 676, 707, 736, 795 | The fixed capacity of version 3 is gone |
| fail | pass | 313 | Changing the size now updates the times |
| not run | pass | 360, 754 | Symlinks exist |
| not run | pass | 420, 439, 539, 567 | Holes can be punched |
| not run | fail | 005, 023, 024, 025, 078, 109 | They now start, and `touch` cannot set times (POSIX1). 025 also needs exchange rename |
| not run | fail | 446 | It now starts, and `mmap` with `PROT_EXEC` is refused on a `noexec` mount |
| fail | timeout | 074 | Version 3 stopped early without space. Now up to 9.2 million writes of 512 bytes run in each of two steps |
| **pass** | **timeout** | 750 | Slower, below |

- **750** runs 100,000 random operations. On version 3 most of them fail early, because its tables
  are full. Here they build directories dozens of levels deep, and each lookup of a path reads and
  checks every level again. With a limit of one hour it **passed after 1,755 seconds**, with both
  images clean. This is a cost to reduce, not a hang.
- 069, 551, 694 and 701 ran out of time on both. In the repeat with one hour, 069, 551 and 074 were
  stopped by hand after 25 to 35 minutes, with clean images. They have no verdict.
- For 089, 310, 426 and 756 the old cause was the fixed capacity. They now fail at the
  next gap: mode and times (POSIX1), and files opened by handle.
- Of the 50 failures, 43 wait for POSIX1, five need files opened by handle, one a second
  mount of one image, and one fails on ext4 too.

The memory test with 1,000,000 files ran at the same time for most of the run, so the machine was
busier than for the baseline. The times in the file are therefore not a comparison of speed.

## Timings

[`matched`](../platform/linux/examples/matched/run.sh) mounts each file system in turn on the same
disk and gives each the same calls, without counters. 12 trials on 2026-12-26, on a quiet virtual
machine with 4 processors and Linux 6.18. Each path had each place in the order. A trial creates a
new 1 GiB image. ext4 and XFS run in the kernel on a loop device. The rows are in
[format2-matched.csv](format2-matched.csv) and [format2-mounts.csv](format2-mounts.csv).

Operations in a second, median:

| Workload | Version 3 | Format 2 | Digests | `DATA_CHECK` | ext4 | XFS |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| First random 4 KiB read | 8,688 | 6,314 | 5,781 | 6,264 | 16,905 | 18,215 |
| 4 KiB overwrite, `fsync` | 1,783 | 804 | 801 | 831 | 7,636 | 8,491 |
| 4 KiB overwrite, `fdatasync` | 1,753 | 793 | 818 | 846 | 9,034 | 8,746 |
| 128 KiB overwrite, `fsync` | 663 | 250 | 252 | 265 | 2,424 | 2,733 |
| 128 KiB overwrite, `fdatasync` | 683 | 588 | 564 | 592 | 2,959 | 2,864 |
| Rename, directory `fsync` | 1,130 | 672 | 686 | 664 | 1,995 | 7,913 |

Against the [guardrails](format1.md#timed-limits), as the median of the ratios to
version 3 in the same trial:

| Workload | Limit | Format 2 | Digests | `DATA_CHECK` | XFS / format 2 | Verdict |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| First random 4 KiB read | 0.95, digests 0.90 | 0.74 | 0.65 | 0.72 | 2.8 | **missed** |
| 4 KiB overwrite, `fsync` | 1.00 | 0.47 | 0.47 | 0.48 | 10.5 | **missed** |
| 4 KiB overwrite, `fdatasync` | 1.00 | 0.46 | 0.47 | 0.49 | 10.3 | **missed** |
| 128 KiB overwrite, `fsync` | 1.00 | 0.37 | 0.36 | 0.39 | 10.3 | **missed** |
| 128 KiB overwrite, `fdatasync` | 1.00 | 0.80 | 0.81 | 0.87 | 4.9 | **missed** |
| Rename, directory `fsync` | 1.00 | 0.58 | 0.60 | 0.61 | 11.5 | **missed** |

- **All timed limits are missed in every mode.** No threshold was changed, and nothing was tuned.
- This machine is neither the PERF1 guest nor PERF5 hardware, for which the limits are
  registered. Its flush is cheap, 0.06 to 0.32 ms. Format 2 saves flushes and pays with
  processor time, so it does better where a flush costs more. By calculation from the
  table below, 4 KiB and rename break even near 0.25 ms for each flush. That was not
  measured.
- `DATA_CHECK` was faster than two flushes with digests in 10 of 12 trials for `fsync`
  and 9 of 12 for `fdatasync`, by a few percent. It misses the limits too. The default
  order belongs to INTEGRITY1.
- The two 128 KiB rows use the same path in the server. The `fsync` row usually follows random 4 KiB
  writes, which leave one mapping for each block, and has to replace them. The `fdatasync` row
  follows it and finds long extents.
- The reads vary most: from 0.62 to 1.01 of version 3 between trials.

### Where the time goes

The two slowest against version 3 are 128 KiB and 4 KiB overwrites with a sync. A preloaded library
timed the calls of the server and could make its flushes do nothing. One run each, in
another order than above. The flushes of the fragmented row come from a repeat, which took 1.57 and
8.95 ms:

| Workload | Version 3 | Its flushes | Format 2 | Its flushes | Its user time | Format 2 with free flushes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 4 KiB, `fsync` | 0.54 ms | 5, 0.31 ms | 1.37 ms | 2, 0.38 ms | 0.72 ms | 0.99 ms |
| 128 KiB, `fsync`, fragmented file | 1.58 ms | 5, 0.76 ms | 9.76 ms | 2, 0.67 ms | 8.59 ms | 8.95 ms |
| 128 KiB, `fsync`, long extents | 1.55 ms | 5, 0.77 ms | 3.14 ms | 2, 0.64 ms | 2.07 ms | 2.53 ms |
| Rename, directory `fsync` | 0.94 ms | 5, 0.44 ms | 1.59 ms | 1, 0.23 ms | 0.75 ms | 1.35 ms |

A profile of the server, as shares of all its samples:

| Function | 4 KiB, `fsync` | 128 KiB, fragmented |
| --- | ---: | ---: |
| CRC32C of metadata blocks (`envelope`), a byte at a time | 42% | 38% |
| Free-space bitmaps (`Bitmap::summary`, `decode`) | 17% | 31% |
| Final check of each image (`check_metadata_image`), without its CRC | 3% | 2% |

A metadata block is checked at each use, also from the cache, and once more before its
commit. INTEGRITY1 already has an entry for a faster CRC32C.

### Checkpoints, mounts and recovery

| Event | Cost |
| --- | --- |
| Idle checkpoint after one 4 KiB overwrite | 8 blocks (32 KiB) and 3 flushes. 20 overwrites with a pause after each: 20 checkpoints and 160 blocks, against one checkpoint and 10 blocks without it |
| Mount after a clean unmount | 14.0 ms, version 3 5.5 ms, ext4 11.3 ms, XFS 14.9 ms |
| Unmount after the timed run | 5.5 ms, version 3 3.6 ms, ext4 7.4 ms, XFS 6.9 ms |
| Unmount after 0, 1, 10 and 60 overwrites | 4.2, 5.1, 5.4 and 6.8 ms |
| Mount after a kill with 0, 1, 10 and 60 live overwrites | 12.8, 14.9, 15.6 and 22.8 ms. It writes 8, 32, 140 and 748 KiB |
| Bytes written by one timed run | 60.1 MiB, version 3 88.2 MiB, ext4 40.4 MiB, XFS 38.4 MiB |
| Peak memory in it | 23.4 MiB, version 3 5.1 MiB |

The last two mount rows are medians of three. `syncfs` cannot reach the server on this mount, so its
cost is that of a checkpoint.

4 KiB overwrite and `fdatasync` writes 20 KiB if the file has a mapping leaf, as [measured
before](format2-crash.md#deterministic-limits). The limit is 16 KiB.

## Open

- **A read-only rescue tool** that copies files out of a group whose recovery refuses. It must warn
  that the state may be old or inconsistent, and never write to the image. Required before format
  2 is offered to users.
- **`fdatasync` without the inode block.** With these timings it saves one of five
  blocks and no flush. The write calls take about 0.015 ms of 1.37 ms, so the gain on
  this machine is mostly the checks of that block. It would meet the limit on written
  bytes. The decision is open.
- **Recovery that writes only the newest version** of each block, as a checkpoint does.

These are entries of the [work checklist](TODO.md). Owners, permissions and times wait for POSIX1.
Migration, kernel code and io_uring are out of scope.
