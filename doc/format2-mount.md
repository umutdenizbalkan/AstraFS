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
- **Mount.** The options, the header and the directories are checked first, and all
  [memory](#memory) is reserved. Then the chosen groups recover **one after the other, in the order
  of the command line**. The first failure ends the mount. Groups before it have recovered and stay
  so, and later ones are neither read nor written. No group appears before all have recovered. The
  message says [which group is in which state](#when-a-mount-fails). To recover a doubtful group
  without touching another, mount it alone or check it first.
- **Start.** After the last recovery all groups [start together or not at all](#start-of-the-groups).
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
| `ENFILE` | The limit of open files, `--open-files` |
| `ENOMEM` | The allocator refused a page for metadata. Nothing of the operation was written, the group goes on, and the same call can succeed later |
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
| Recovery refuses a group | The reason and its evidence. Nothing is written to the group |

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

The report takes 4 KiB of stack and no other memory, and reads nothing from the device. A standard
error that is closed does not stop the mount. The code is
[`report.rs`](../platform/linux/src/format2/report.rs), over
[`recover_observed`](format2-journal.md#behavior) in the core.

### When a mount fails

A failure before the groups are served is one line: the group, the cause, what became of it, and
the state of every other chosen group. For example:

> `group 2: recovery refuses: no journal tail is valid (…). Nothing was written to this group.
> Recovered before and complete: group 1. Not examined: group 3. No group is mounted. Run
> astrafs check IMAGE for a report.`

| What it says | When |
| --- | --- |
| `Nothing was written.` | No group had recovered, and the failure came before the first write. Only then |
| `Nothing was written to this group.` | The same, but groups before it have recovered |
| `This group may have changed, and its next recovery starts over.` | A write or a later flush of its recovery failed |
| `The I/O error stops the whole image until the next mount.` | In addition, after any failed read, write or flush |
| `not enough memory for the mount: N bytes for …` | A reservation failed. It comes before the first group, so nothing was written |
| `All groups have recovered, and none is mounted` | A thread, a mount or the memory for a FUSE session was refused |
| `the FUSE library did not start: … all are unmounted` | The library could not create its own thread. No request had run |

Warnings about discards and damage in groups that did recover are printed before that line, and with
`--stats` their counts too. The library returns the same facts as
[`RecoveryFailure`](../platform/linux/src/format2/failure.rs).

### Start of the groups

The recoveries are over and durable at this point, whatever follows. The mount then goes on in this
order, and the code is [`start.rs`](../platform/linux/src/format2/start.rs) and
[`mount.rs`](../platform/linux/src/format2/mount.rs):

1. **All threads of all groups**: for each group one for the background work, one for each worker of
   `--threads`, one that only holds a place, and one that serves the session. Each is created with a
   call that can fail. It then waits at one gate and does nothing. The mount waits for each to arrive
   before it creates the next.
2. **All mounts**, with the exchange of FUSE with the kernel. The kernel queues requests from
   then on, but nobody takes them.
3. **The gate opens.** Requests and reclamation can begin.
4. In each group the thread that held a place ends, and its room of 16 MiB is freed. The FUSE library
   takes both for its own thread and buffer.

**A failure in step 1 or 2** cancels the gate. Every thread ends without having worked, and the
mounts that were there go. The command ends with an error by itself. Nothing has to be unmounted from
outside. **If the library cannot create its thread** in step 4, all groups are unmounted in the same
way. Another group may already have answered requests then, because the library gives no sign that it
is ready. After a start, each group can be unmounted without the others, as before.

No thread is left over for this: the one that held a place is the one that the library uses.

**What this cannot promise.** Three requests are outside its reach. They end the process, and the
mounts stay in the table as `Transport endpoint is not connected` until `fusermount3 -u`:

| Request | When | How it fails |
| --- | --- | --- |
| Buffer of 16 MiB + 4 KiB, fuser 0.20.0 | Once in step 2, and once in step 4 in the thread of the library | `memory allocation of … bytes failed`, abort |
| Signal stack of a new thread, Rust's standard library | Step 1, and in the thread of the library in step 4 | `failed to allocate an alternative stack`, abort |
| Small requests of fuser, the standard library and messages | At any time | Abort |

The recovered groups are complete in each case, and the next mount finds nothing to replay. To let
the buffer fail in an orderly way needs a change of fuser.

**With a limit on the address space, set `MALLOC_ARENA_MAX=1`.** The GNU C library otherwise takes
64 MiB of address space for each thread as long as it finds them, tries again at each request and
frees them. If that happens while the library asks for its buffer, the request fails although
there is enough. A limit on resident memory does not have this effect. The
[measurements](#start-and-dynamic-tables) show both.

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

**All of it is reserved before the first group recovers**, and so is the memory of recovery. A
request that the allocator refuses ends the mount with a message, and nothing is written. Only the
pages of waiting metadata and of an open transaction come later. If one of those is refused, the
operation returns `ENOMEM` before it writes anything.

Three promises are different, and only the first is complete:

| What | Promise |
| --- | --- |
| Memory of the recovery and of each group | Reserved before the first write. A shortage is an error, and no image is changed |
| [Start of the groups](#start-of-the-groups) | Each thread and mount of this project can fail and cancels all. Requests inside libraries can end the process |
| Normal operation | The tables have their full size. Pages can be refused, with `ENOMEM`. Small requests of FUSE and its replies can end the process |

**The two tables that follow the kernel** have their full size from the start and never grow:

| Table | Policy when it is full | Default | Largest, 1,048,576 entries |
| --- | --- | ---: | ---: |
| Open files and directories, `--open-files` | `ENFILE`, before the name is looked up or created. One more place is for a truncate by name | 360,536 bytes | 92,274,776 bytes |
| Removed inodes, `--inode-state` | The oldest is forgotten, and asking for it gives `ESTALE` | 135,168 bytes | 138,412,032 bytes |

So a close, a forget and the entry of an unlinked file need no memory and cannot fail for lack of
it. The pages of a table are resident only once they are used.

**Recovery needs one workspace for the whole mount**, sized for the largest chosen group. It is one
block of memory for the images and three small tables. It goes from group to group, and it is freed
before the first request. Real capacities, equal to the [fixed
reservation](format2-journal.md#fixed-reservation):

| Journal of each group | Workspace, for 1 group or for many | Limit of Q8 |
| ---: | ---: | ---: |
| 512 | 2,113,424 bytes | 2,113,568 |
| 1,024 | 4,222,864 bytes | 4,223,104 |
| 65,536 | 269,991,824 bytes | 270,004,400 |

- Linux backs a page of it only when a scan stores an image there. So an ordinary mount does not use
  that much, but it must be allowed to: a mount with a limit on its address space needs all of it.
- Each mounted group keeps 16 bytes for each ring block, 24 KiB of buffers and the tables above.
  None of this is left from recovery. Its waiting metadata starts at zero.
- With the default options a group reserves 1.8 MiB for tables and 16.1 MiB for its cache, which
  fills as it is used. Until its FUSE session starts, it also holds the 16 MiB that the library will
  ask for.
- The cache takes no block of the journal ring. A recovery reads each of them once, and the mount
  never again.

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
| [Recovery](../platform/linux/tests/format2_mount/recovery.rs) | Mounts of 1 to 8 groups: the reads of each, refusals and failures at every write and flush, no early mount, exact messages, memory |
| [Shortages](../platform/linux/src/format2/shortages.rs) | Each request for memory refused in turn, with the traffic and the bytes of each group, and the real capacities. Needs no FUSE |
| [Starts](../platform/linux/src/format2/starts.rs) | A start that fails at each thread and each mount, and an early request |
| [Running](../platform/linux/src/format2/running.rs) | Full tables and refused pages in a mounted group. Needs no FUSE |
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

### Recovery limits

AFS-META2c-FIX2, 2026-12-26, on `69608bb`. Two more findings of the review were reproduced there and
fixed. The disk format, the journal rules, the order of writes and flushes in a group and all limits
are unchanged.

**1. A mount of several groups scanned each ring twice**: once to see whether any group refuses, and
once to recover it. [Q8](format1.md#recovery-bounds) allows one scan. The first pass also skipped
the check of the counters. A group with a spent counter then failed after two others had been
recovered with 92 writes and 8 flushes, and the message was `Nothing was written`. The owner
[decided](format1.md#groups-of-a-mount-recover-one-after-the-other) that groups recover one after
the other.

Reads that reached the image, summed over the groups, before and after:

| Mount | Tails | Ring | Data, only with `DATA_CHECK` | Summaries | Writes | Flushes |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `J = 512`, one group with 12 files (control) | 4 → 4 | 508 → 508 | 12 → 12 | 1 | 66 | 4 |
| 512, two clean groups | 16 → 8 | 2,032 → 1,016 | 0 | 0 | 4 | 4 |
| 512, two groups | 16 → 8 | 2,032 → 1,016 | 34 → 17 | 2 | 97 | 8 |
| 512, four groups, one clean and one that wraps | 32 → 16 | 4,064 → 2,032 | 128 → 64 | 3 | 388 | 14 |
| 1,024, two groups, one that wraps | 16 → 8 | 4,080 → 2,040 | 152 → 76 | 2 | 474 | 8 |
| 4,096, three groups, two clean | 24 → 12 | 24,552 → 12,276 | 400 → 200 | 1 | 1,224 | 8 |

The last three columns did not change. No ring block is read after the first write, and no block
twice except the two headers: once to find the format, once to open the volume. That makes 4
reads for each mount, before and after. A group with the largest ring, 65,536, takes 65,532 ring
reads.

**2. A shortage of memory could end the process.** The page pool reserved its pointers so that it
could fail, but not the pages, and the other tables could not fail at all. With a limit on the
address space, a mount of a group with `J = 65,536` and 11,032 images to replay did this:

| Address space | Before | After |
| ---: | --- | --- |
| 24,000 KiB | Aborted, image unchanged | Error message, image unchanged |
| 33,000 to 60,000 KiB | Aborted, image unchanged | The same |
| 69,000 to 87,000 KiB | **Aborted after recovery had written** | The same |
| from 96,000 KiB | Mounted | The same, up to 302,000 KiB |
| from 310,000 KiB | Mounted | Mounted, but see [the arenas](#start-of-the-groups) |

So a mount may now refuse where it worked by luck before: it asks for what the largest ring content
needs, not for what this one holds. Before, each group also kept its own recovery pages until its
writer had started, and the freed ones stayed with the process. Resident memory with eight groups of
`J = 4,096`, each with 1,518 images to replay, **without a cache and with one thread**:

| Groups | Before | After, at the peak | After, once mounted |
| ---: | ---: | ---: | ---: |
| 1 | 10.7 MiB | 10.4 MiB | 4.9 MiB |
| 2 | 17.7 MiB | 21.6 MiB | 21.6 MiB |
| 4 | 47.5 MiB | 23.2 MiB | 23.2 MiB |
| 8 | 75.0 MiB | 26.3 MiB | 26.3 MiB |

About 16 MiB of the last three rows are one buffer of the FUSE library, which the C library clears
when it is used again. It is there once and also in the old numbers for 4 and 8 groups. The rest
grows by 0.8 MiB for each group.

**These numbers are for `--cache-mib 0 --threads 1`.** With the default options, eight groups still took
158 MiB, because each recovery filled the cache of its group with the ring. That was within Q8,
which bounds what a recovery needs, but it was of no use to anyone. [Below](#start-and-dynamic-tables).

**What the memory consists of**, in bytes. All numbers are capacities that a test or a counting
allocator saw. The formula was evaluated for every journal length.

| Kind | `J` = 512 | 1,024 | 65,536 | How many |
| --- | ---: | ---: | ---: | --- |
| Recovery only: images | 2,068,480 | 4,157,440 | 267,345,920 | Once |
| Recovery only: records, damage and fixed buffers | 44,944 | 65,424 | 2,645,904 | Once |
| Writer: records and fixed buffers | 32,704 | 40,896 | 1,073,088 | Each group |
| Writer: held blocks, ledger, open files | 343,104 | the same | the same | Each group, from the options |
| Work of one transaction, and 4 threads | 950,360 | the same | the same | Each group |
| Metadata cache with its table | 16,876,544 | the same | the same | Each group, from the options |
| Waiting metadata | 0 at the start, then 4,096 a page and its pointer | the same | the same | As it grows, up to `R - K` or `--pinned-blocks` |
| Table of open references | 360,536 | the same | the same | Each group, from the options |
| Table of removed inodes | 135,168 | the same | the same | Each group, from the options |
| Room for the FUSE session | 16,846,848 | the same | the same | Each group, until it starts |

- The images are one block of memory. Separate pages would cost a pointer each and would have to be
  allocated one by one. The price is that the block has its full size from the start.
- A scratch copy with a counting allocator mounted 1 to 64 groups. Recovery made no allocation at
  all after the reservations. What was free afterwards was exactly the workspace. Five rounds of
  mount, refusal and retry left nothing behind. Two shared objects of each group, 72 bytes together,
  are allocated without a way to fail, before the first group recovers.
- The project supports [64-bit targets only](format1.md#64-bit-targets-only), and the core does not
  compile for others.

| Requirement | Test |
| --- | --- |
| One scan for each group, no ring read later, contents and check afterwards, in all modes | `each_group_is_scanned_once`, `the_largest_ring_is_scanned_once` |
| A refusal of the first, second or last group, also one that only the counters refuse; four orders; whole images compared | `a_refusal_stops_the_groups_behind_it`, `a_refused_recovery_writes_nothing` |
| A failed write or flush at every place, and a power cut there; the next mount recovers everything | `a_recovery_can_stop_anywhere` |
| A failed read | `a_failed_scan_stops_the_image` |
| No request before the last group has recovered | `no_group_is_there_before_the_last_has_recovered` |
| Warnings and counts of one group with the failure of another | `losses_of_one_group_and_the_failure_of_another` |
| Every request for memory refused: typed error, 0 reads, writes and flushes in each group, every byte of each group compared, no report, then a good mount; also in the scan of a later group | `every_request_for_memory_can_be_refused` |
| A pool that is half grown | `a_partial_pool_is_a_pool` |
| Capacities at `J` = 512, 1,024 and 65,536, with 1 and with 64 groups; the formula for every length | `recovery_memory_follows_the_largest_group`, [`the_reservation_fits_at_every_ring_length`](../platform/simulator/tests/format2/reservation.rs) |
| Nothing of the recovery stays with a writer | `a_writer_keeps_no_image_of_the_recovery`, `recovery_memory_is_not_multiplied` |
| The real allocator refuses | `a_server_without_memory_says_so` |

**Do the tests notice a mistake?** On the old code nine mounted tests fail:
`a_refused_recovery_writes_nothing` with its new expectations, and all of the recovery suite but
`the_largest_ring_is_scanned_once`, which is a control for one group. The old mount did not serve a
group too early: that test fails there only because nothing had recovered yet. The tests of the
requests need the new code and cannot run on the old one.

Fifteen mistakes were made on purpose, one at a time, in a scratch copy. Each was noticed:

| Mistake | Noticed by |
| --- | --- |
| A second scan before the recovery; one more ring read after the fence | `each_group_is_scanned_once` and others |
| No check of the counters | `a_refusal_stops_the_groups_behind_it` and two simulator tests |
| The evidence is shown before the last check | Only `a_refusal_is_never_observed` in the simulator |
| `Nothing was written` after a group had recovered; the next group starts after a failure | `a_refusal_stops_the_groups_behind_it` and others |
| A directory is mounted during the recoveries | `no_group_is_there_before_the_last_has_recovered` |
| Records or images allocated without a way to fail; a refused request ignored | `every_request_for_memory_can_be_refused` |
| The workspace is kept | Only `recovery_memory_is_not_multiplied` |
| A workspace for each group that nobody uses | Only `every_request_for_memory_can_be_refused` |
| Twice the images; the size of pointers missing in the count; writer pages from the start | `recovery_memory_follows_the_largest_group` |

The first version of the test for the early mount waited for ever with that mistake. It now fails.

**Limitation:** Linux may promise more memory than it has and end a process later. For recovery this
can only happen while it stores images, which is before the first write of the group. The limits
of the start and of normal operation are [below](#start-and-dynamic-tables).

### Start and dynamic tables

The first review of AFS-META2c-FIX2, 2026-12-26, on `d3988ef`. The order of the recoveries, the one
workspace, all limits and the disk format are unchanged.

| Finding | What it was |
| --- | --- |
| F4a: threads of the start | **A bug, reproduced.** A refused thread ended the process, or left some groups served and the command waiting for an unmount from outside |
| F4b: buffer of FUSE | **A limit of the library, reproduced.** The room that the mount kept was given to the wrong one of two requests, and the text promised too much |
| F4c: growing tables | **A bug, by reading the code.** An open reference or a removed inode was added after the commit, in a table that could then abort. No run reached it |
| T1: memory with the defaults | **A gap in the text**, and memory that nobody used. The published numbers did not say that they were for no cache and one thread |
| T2: other groups at a shortage | **A gap in the tests.** The stronger test also passes on the old code |
| A normal start and unmount of 1 to 8 groups | Controls, sound before and after |

**1. Threads.** Four groups with the default options and a limit on the number of tasks:

| Tasks allowed | Before | After |
| ---: | --- | --- |
| 1 to 4, 6 | Panic | Error, nothing mounted |
| 20, 24 to 28 | **Some groups served, the others not, and the command waits** | The same |
| Other values below 29 | Error | The same |
| 29 and more | Mounted | Mounted |

All groups now [start together](#start-of-the-groups).

**2. Address space.** Each row is one mount for each limit. The columns add up to the number of
mounts.

| Mounts | Version | Mounted | Refused before a write | Refused after the recoveries | Abort | Some groups only, or no end |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 4 groups, 140,000 to 700,000 KiB, 225 mounts | Before | 2 | 2 | 19 | 131 | **71** |
| | After | 20 | 2 | 151 | 52 | 0 |
| 1 group, 40,000 to 600,000 KiB, 225 mounts | Before | 189 | 1 | 5 | 30 | 0 |
| | After | 165 | 1 | 16 | 43 | 0 |
| **One arena**, 4 groups, 140,000 to 300,000 KiB, 321 mounts | After | 163 | 13 | 145 | 0 | 0 |
| **One arena**, 1 group, 30,000 to 120,000 KiB, 181 mounts | Before | 133 | 23 | 25 | 0 | 0 |
| | After | 132 | 24 | 24 | 1 | 0 |

- **Without `MALLOC_ARENA_MAX=1` aborts remain**, and with one group they are not rarer than before.
  They come and go up to the highest limits tried, because the C library takes and returns
  64 MiB for its threads whenever they fit. A trace shows other threads doing so while FUSE asks for
  its 16 MiB.
- With one arena there is a clear order: refused before a write, refused after the recoveries,
  mounted. The old version with 4 groups had 94 aborts, 2 panics, 9 partial starts and 6 without an
  end there. The last abort of the new one is the signal stack of a new thread. Another run
  with 4 groups had one, too.
- One group with `J = 65,536`: with one arena it refuses up to 304,000 KiB and mounts from
  306,000 to 340,000 KiB, the end of the test. With the default arenas it mounts from
  308,000 KiB, but 5 of 35 mounts up to 420,000 KiB aborted and 380,000 KiB was refused.

**3. Tables.** Both have their full size from the mount on and [fixed policies](#memory). In a scratch
copy with a counting allocator, these made **no allocation**: 8 opens and closes, a refused
create, the last close of an unlinked file, a forget, open and close of a removed directory, and a
checkpoint. The first create after a mount asks for its pages, 57 requests in the test. Later ones
found them there.

Every such request was refused once, for create, mkdir, symlink, unlink, rename and resize. All
returned `ENOMEM`, with no write, no commit, and names and bytes as before, and no place in the table
was lost. A `write` goes on in smaller parts, or returns what is durable already. The background
thread waits a second and tries again.

**4. Resident memory**, before and after, in MiB. `J = 4,096` with 1,518 images to replay in each
group. "Peak" is the highest value and "then" the value once mounted:

| Groups | No cache, 1 thread: peak, then | Defaults, before: peak, then | Defaults, after: peak, then |
| ---: | --- | --- | --- |
| 1 | 10.2, 5.1 | 26.5, 21.3 | 10.5, 5.5 |
| 2 | 21.7, 21.7 | 54.5, 54.5 | 22.6, 22.6 |
| 4 | 23.3, 23.3 | 88.9, 88.9 | 25.1, 25.1 |
| 8 | 26.5, 26.5 | 157.7, 157.7 | 30.0, 30.0 |

The first column is the same before and after within 0.3 MiB. With empty journals only the first
row differs: 5.1, 21.4 and 5.5 at the peak. Fewer groups with larger journals, and the defaults:

| Mount | Before: peak, then | After: peak, then |
| --- | --- | --- |
| 1 group, `J = 65,536` | 59.9, 22.1 | 44.2, 6.3 |
| The same, no cache, 1 thread | 43.6, 5.7 | 43.7, 5.9 |
| 2 groups, 32,768 | 75.6, 55.1 | 43.8, 23.4 |
| 8 groups, 8,192 | 158.2, 158.2 | 30.6, 30.6 |
| 1 group, 4,096, `--open-files 1048576` | 90.3, 85.1 | 74.4, 69.3 |
| 1 group, 4,096, `--inode-state 1048576` | 26.6, 21.4 | 14.6, 9.6 |

The cache was the difference, not the recovery: Q8 was kept throughout. The ring now goes past the
cache. A recovery reads as many blocks from the image as before, 4,104 with an empty journal
and 4,105 with these.

**What one group consists of**, `J = 4,096`, defaults:

| Part | Address space | Resident |
| --- | --- | --- |
| Recovery workspace, once for the mount | 16.1 MiB, until the last recovery | The images that a scan stored, 5.9 MiB here. Then 0 |
| Cache | 16.1 MiB | Up to that, as it is used. 0 from the recovery |
| Tables, buffers and transaction of the writer | 1.8 MiB | What is used |
| Buffer of the FUSE session | 16.0 MiB | The part of a request. All of it once from the second group on, because the C library clears memory that it uses again |
| Stacks | 2 MiB for each thread, 7 threads for each group | A few pages each |
| Arenas of the C library | 64 MiB for each thread, up to 8 for each processor | A few pages each |

The mount takes 501, 981, 1,942 and 2,262 MiB of address space for 1, 2, 4 and 8 groups with the
defaults. Most of it are arenas. The largest tables add 151 MiB for open files, of which
64 MiB are a table of the core that was there before, and 132 MiB for removed inodes.

| Requirement | Test |
| --- | --- |
| A refusal of each thread and each mount in turn, for 1 group with 1 thread and 3 groups with 2: the exact error, only the steps up to it, no mount, no request answered, no byte changed after the recoveries, and a new mount of everything after each | `one_group_starts_or_leaves_nothing`, `several_groups_start_together_or_not_at_all` in [Starts](../platform/linux/src/format2/starts.rs) |
| The library has no thread: all groups are unmounted | The steps `run` there |
| An unmount of one group leaves the others | After each step there |
| A request during the start waits, and reclamation begins only afterwards | `an_early_request_waits_for_the_start` |
| The gate frees every thread, also after a panic | `a_gate_never_keeps_a_thread` |
| The real allocator: refused, not started, mounted, never a part and never without an end | `an_address_space_limit_starts_all_or_nothing` in [Recovery](../platform/linux/tests/format2_mount/recovery.rs) |
| Each table is reserved at the mount | `every_request_for_memory_can_be_refused` |
| A full table refuses before the change; the exact places of open references | `a_full_table_refuses_before_the_change` in [Running](../platform/linux/src/format2/running.rs), `references_have_unique_numbers_and_a_fixed_store` in [Tables](../platform/linux/src/format2/tables.rs) |
| Removed inodes up to the limit, the oldest goes first, against a model | `what_is_removed_stays_known_up_to_the_limit`, `the_oldest_removed_inode_goes_first` |
| Each page refused in six kinds of change and in a write; the background thread | `a_shortage_comes_before_the_change`, `a_shortage_never_hides_what_is_written`, `the_background_thread_outlives_a_shortage` |
| Reads, writes, flushes and bytes of each group by itself at each shortage | `every_request_for_memory_can_be_refused` |
| Memory for 1, 2, 4 and 8 groups with both settings, and proof of the settings: the threads of the server, and what 500 lookups read, 28.8 MB without a cache and 0.24 MB with it | `recovery_memory_is_not_multiplied` |
| The ring stays out of the cache | `the_ring_leaves_the_cache_alone` in [Disk](../platform/linux/src/format2/disk.rs) |

**Requests in the test of the shortages.** With three groups and 4 threads there are 183 places:
**177 real requests** to the allocator, 6 for the mount and 57 for each group, and **6 made up ones**.
A scan takes its pages from memory that it has, so the test pretends a refusal there, once in
each of the groups. None of the 183 is taken from the machine: the refusal comes before the
allocator is asked. In 177 cases no group was read, written or flushed. In the other 6 the
groups before had exactly their recovery, the failing one only reads, and the ones behind nothing.

**Do the tests notice a mistake?** Nineteen were made on purpose, one at a time, in scratch copies.
Each was noticed:

| Mistake | Noticed by |
| --- | --- |
| A thread created without a way to fail; no cancellation; the background thread starts early; the gate opens before the mounts; no unmount after the library failed | The tests of the start |
| No reservation for open references, or for removed inodes | `every_request_for_memory_can_be_refused` and the tests of the tables |
| No look for a free place before a create; no extra place; a closed reference keeps its place | `a_full_table_refuses_before_the_change` and others |
| Twice as many removed inodes | `what_is_removed_stays_known_up_to_the_limit` and the model |
| A refused page is `EIO`; the background thread gives up | The tests with refused pages |
| A write to the group that refused; a read of the next one | Only `every_request_for_memory_can_be_refused` |
| The workspace is kept; the ring in the cache; no cache, or one thread, in the row called defaults | `recovery_memory_is_not_multiplied` |

With the gate open too early, a test waited in the kernel for a mount that nobody serves. The tests
of the start now end their process after 5 minutes.

**Limitations**

- The [three requests outside this project](#start-of-the-groups) can end the process. Only a change
  of the FUSE library makes its buffer safe.
- Each request puts a job of a few hundred bytes on the heap, and the library allocates for a reply.
  Neither can fail, and it was so before. The copies of names and written data can. This is
  [open](TODO.md).
- An unmount through the library is lazy. A process outside that still works in a directory
  of the mount can delay the end of the command after a failed start.
- The limits on tasks and the runs with default arenas were measured by hand on one machine with 4
  processors and glibc. The tests in CI cover one arena. All mounts ran as root.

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
