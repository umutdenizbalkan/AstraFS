# AFS-META2c.7 · The opt-in format 2 mount on Linux

**Seventh part of stage 3 of the [implementation plan](format1.md#implementation-plan),
experimental.** `astrafs` can create and mount format 2 images behind an explicit option. The
layout is not frozen. **A later version may refuse an image of today, so keep nothing in it that
you need.** Since 2026-12-30 it is [the only mount](kcore1.md#kcore1c1-format-2-alone). Version 3 and "the older mount" below are the retired one.

## Results in short

- **Two bugs found and fixed** in META2c.7, both in the new mount. [Below](#bugs-found). A later
  review found [two more](#corrections-after-the-merge): zeros in place of damaged data, and silent
  losses in recovery.
- **Durability:** every change is flushed before its reply, as on the older mount.
- **fstests:** 98 pass, against 80 on version 3, and [137 since AFS-POSIX1](posix1.md#fstests). Nothing that passed there fails here, but one test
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

Both commands print a warning first. **The option is required.** Without it, `format`, `mkfs.astrafs` and `mount` are usage errors that
touch nothing. `mount` refuses every image that is [not a volume of format 2](management.md#images-that-are-not-format-2), before a replay, a write or a mount.

| Option of `format` | Meaning |
| --- | --- |
| `--groups COUNT` | Storage groups. The default is 1 |
| `--journal BLOCKS` | Ring blocks of each group. The default is 1024 |
| `--no-integrity` | No digests, two flushes for a commit with data. This is the default, said explicitly |
| `--experimental-digests` | A digest of every data block, two flushes for a commit with data |
| `--experimental-data-check` | The same digests, one flush |

Integrity is off by default. `mkfs.astrafs` takes the same options before the image. At most one of the last three options
can be given, once, and anything else is a usage error before the image is opened. The mode cannot be changed later.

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

The [mount of the older formats](linux.md) committed and checkpointed each change before it replied.
Its `fsync`, `fdatasync` and `fsyncdir` added a barrier for the whole group.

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
| `EIO` | Damaged or unreadable metadata, a [device number](posix1.md#file-types) out of range, a data block that fails its digest, a tree too high for a [chunk](format2-mappings.md#the-largest-first-step), and everything after a failed write or flush |
| `ENOSPC` | No free space after a checkpoint and all reclamation that is due, or a full [hash bucket](format2-namespace.md) |
| `ENFILE` | The limit of open files, `--open-files`. Also a table whose [numbers are used up](#memory), for the rest of the mount |
| `ENOMEM` | The allocator refused a page for metadata. The transaction that needed it wrote nothing, and the group goes on. [Below](#a-shortage-during-an-operation) for operations of several transactions |
| `ESTALE` | A file that no longer exists, or a removed inode beyond `--inode-state` |
| `EFBIG`, `ENAMETOOLONG`, `EMLINK` | The limits of the format |
| `EXDEV` | A rename or link between groups, each of which is a mount of its own |
| `EOVERFLOW` | A time outside the signed 64-bit seconds of the format. Never replaced by another one |
| `EACCES`, `EPERM` | Linux [decides](posix1.md#who-decides-and-who-supplies-what), from the stored owners and modes |
| `EOPNOTSUPP` | A given change time, exchange rename, extended attributes, `O_TMPFILE`, and every `fallocate` but punching a hole |

### A shortage during an operation

The page is refused **before its transaction issues anything**, so no transaction is ever half done.
That is one promise. How much of an operation has happened is another:

| Operation | After `ENOMEM` |
| --- | --- |
| Create, `mkdir`, `mknod`, `symlink`, `link`, `unlink`, `rmdir`, `rename`, `chmod`, `chown`, set times, resize also together with attributes | One transaction. Nothing has happened |
| `write` | If a transaction before it is durable, the call returns the number of bytes up to there and no error. Otherwise `ENOMEM`, and nothing has happened |
| Punching a hole | `fallocate` can report no number. It returns `ENOMEM`, and **the front of the range can be a hole already**, durable and in whole blocks. The same call again ends it |

The mount first tries by itself: smaller parts, and a checkpoint, which frees the pages of older
transactions. So many refusals change nothing for the application. One request of the kernel has at
most 128 KiB, which is mostly one transaction. A single one never holds a part of a block.

**One FUSE request for reading is answered whole or with an error.** If any block of a request fails, the answer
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

**After damaged metadata** only the group with the damage takes no more changes. Its other files and `statfs`
still answer, and other groups work on. After a failure of the device `statfs` is `EIO`, too
([table](format2-fix3.md#d1-statfs-after-a-group-has-stopped)).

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

**Failed requests** have lines too. The kernel only learns `EIO`, so the server names the place on standard error:

| Cause | Message |
| --- | --- |
| Damaged contents | ``the contents of inode I, file block L, block P do not match their digest. Requests that need the block fail`` |
| A device that cannot read contents | ``the device cannot read inode I, file block L, block P: …`` |
| Damaged metadata | ``metadata is damaged: …`` with the block and the reason |
| A device that cannot read metadata | ``the device cannot read the metadata block B: …`` |

Each place has one line for each mount and group, however often it is read. After 64 places one last line says that there are
more. `failed_blocks` in `--stats` counts something else: each request that failed at such a block, also a repetition at the same place and
those that have no line any more. Work of the server itself that fails there, such as reclamation, counts too. [INTEGRITY1](integrity1.md#reports) has the tests. An image made without
digests has no such line for damaged contents, because nothing can tell.

`--stats` adds one line for each group: the newest transaction, how many were replayed with how many
images, discards, damaged blocks, where the scan stopped and why, which tail copies were repaired,
how many summary blocks were rebuilt, and the reads, writes and flushes. Repairs are not warnings,
because they lose nothing. The report names no summary block, only their number.

The report takes 4 KiB of stack and no other memory, and reads nothing from the device. A standard
error that is closed does not stop the mount. The code is
[`report.rs`](../platform/linux/src/format2/report.rs), over
[`recover_observed`](format2-journal.md#behavior) in the core.

### When a mount fails

A failure before the first request is one line: the group, the cause, what became of it, and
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
| `not enough memory for the mount: N bytes for …` | A reservation failed. With `Nothing was written.` it came before the first group. With `All groups have recovered` it came in the start |
| `All groups have recovered, and none is mounted` | The [start](#start-of-the-groups) failed before the admission: a thread, a mount, memory or a FUSE session. No request had run, and the directories were looked at afterwards |
| `All groups have recovered, and none is served. A dead mount of group N is left.` | The same, but a mount without a server is still there. The message gives the command that removes it, and names another mount if one is in the way |
| `group N: the FUSE session failed: … Every completed change is durable.` | **Not a failure of the start.** The session of one group ended with an error after the admission. The other groups went on. A dead mount is named here too |
| `group N: the FUSE connection ended without an unmount. Every completed change is durable. A dead mount …` | The same, and the library reported no error. The mount was still there afterwards |

Warnings about discards and damage in groups that did recover are printed before that line, and with
`--stats` their counts too. The library returns the same facts as
[`RecoveryFailure`](../platform/linux/src/format2/failure.rs).

### Start of the groups

The recoveries are over and durable at this point, whatever follows. No request and no reclamation
runs before **every group has a FUSE session that works**. The code is
[`start.rs`](../platform/linux/src/format2/start.rs) and
[`mount.rs`](../platform/linux/src/format2/mount.rs).

Four facts about each group are kept apart. None of them stands for another:

| Fact | What proves it | What does not |
| --- | --- | --- |
| **The session works** | Any callback. The library takes requests only in a thread of its own, and only when this thread has its buffer | That the question was asked, or has ended |
| **The path leads to the mount** | The numbers of the mount, [compared](#which-mount-is-ours) with those at the end of the path, for every group right before the admission | A callback. An application can come another way, for example through an open directory |
| **The question** of the mount: coming, asked, answered, failed or over | Its own events only, in the table below | A callback of an application |
| **The session has ended** | The library has returned, or its thread has panicked | |

**The question.** The library has no call that says that a session works, and the mount does not
wait for an application to show it. The background thread of the group, which has nothing else to
do yet, starts `astrafs` once more as a child process, for one `statfs` of the new mount. The kernel always
passes that on. The server knows the child by its number and answers with zeros at once.

**Order.** All threads of all groups first, then all mounts, then one session after the other, then the
admission of all in one step. This table has every event. The states only go forward:

| Event | During the start | After the admission | After a cancellation |
| --- | --- | --- | --- |
| A thread, a mount or a reservation is refused | **Cancels** | | |
| A callback of any request | The session works. The request then waits for the admission. It changes neither the question nor what is known of the path | The request runs | The request gets an error |
| The number of the child is known | Coming → asked | No effect | No effect |
| `statfs` while the question is coming | Waits for the number of the child. That comes without the help of any session | Cannot be: the question is over | An error |
| `statfs` of the child that asks | Asked → answered, and the session works. **Its number means nothing from here on** | No effect on the start. The first one of the child [gets zeros](format2-fix3.md#f9-exact-free-space) as long as nobody else can have its number. Every other one is an ordinary request, whoever has the number | An error |
| Any other `statfs`, also of a second child | An ordinary request that waits | The real space | An error |
| The child ends without an error, and the session has not seen it | Failed. A look at the mounts tells whether something else is in the way or the mount is gone. **Cancels** | No effect | No effect |
| The child ends with `ENOTCONN` or `ECONNABORTED` | Failed, the same look. **Cancels** | No effect | No effect |
| The child cannot be made, is killed, or ends with another error | Failed, with this error. **Cancels** | No effect | No effect |
| The child ends after the answer | No effect. An answered question cannot fail | No effect | No effect |
| The session of a group ends, with or without an error | **Cancels**, also if the group was ready long before | Ends this group only | No effect |
| Every session works, every question is asked or answered, nothing has failed | The mount compares every path. If each leads to its mount, one step under the lock checks all of this again and **admits all groups** | | |
| A path leads somewhere else, or cannot be followed | **Cancels** | Nobody looks | |

- **A failure is final.** No later callback makes up for it, in whichever order the two come. A failed
  start is over; the next try is a new mount.
- **The one question without an answer.** If an application comes first, its request holds the loop of the
  library until the admission, and the child waits behind it. The session has shown that it works, so the mount
  does not wait for the answer. That could never come. After the admission the child gets its zeros and ends.
  Until AFS-META2c-FIX3 it got the real space, which now would need a count.
- **Nobody waits in a circle.** The admission waits for sessions, for children and for the end of
  sessions, and none of these waits for the admission. Every wait of the start also ends with a
  cancellation. There is no timeout.
- **A cancelled start** ends every thread without work, every connection, and every request that waits. No request, no
  reclamation and no checkpoint has run. The image is as the recoveries left it.
- **After the admission** a failure belongs to its group, whether that ever had a request or not. Other
  groups may have changed their files by then, so nothing is said about the image but that every completed
  change is durable. The next mount can find transactions to replay.

**It has to be another process.** Once a server has taken a request, not even a kill ends the thread
that waits for the answer. If that is a thread of the server itself and a library ends the process
in this moment, the kernel waits for the thread, and the thread for the kernel. The first version of
this start asked from its own thread. **Two of 1,243 mounts with little address space hung in this way**, and only cutting the
connection by hand ended them. A child gets an error as soon as the server is gone.

**What the child needs.**

- `/proc`. The child is `/proc/self/exe`, and the table of mounts is there too.
- **One more task for each group** until the start is over. Mostly there is one child for a moment, or two. But if
  applications come first in several groups, the child of each waits behind such a request until the admission. So there are
  [up to as many as groups](#source-and-children), and never two for one group. They need nothing from each other, and nobody waits for them
  before the admission, so this cannot hold the start up. With `T` threads for each group (`--threads`, 4 by default) and `G` groups:

  | Tasks | Bound | 1, 2, 4, 8 groups, defaults |
  | --- | --- | --- |
  | Once mounted | 1 + G × (T + 3) | 8, 15, 29, 57 |
  | During a start, at most | 1 + G × (T + 4) | 9, 17, 33, 65 |

  A limit on tasks at or above the second row never refuses a start for its own tasks. Below it the start can be refused, and leaves nothing. An ordinary user needs one
  more for `fusermount3`, which comes before the children in a start and beside them in a cancellation.
- Its end. A program that ignores `SIGCHLD`, or waits for children that are not its own, can lose it, and the
  start then fails. The mount waits without giving up the number, so no other process can have
  it before the question is over.
- A program other than `astrafs` that calls [`mount`](../platform/linux/src/format2/mount.rs) has to answer the
  call `look-at-mount DIRECTORY`. The documentation of the function says all of this.

This belongs to the FUSE adapter for Linux alone. The core knows nothing of it. A kernel
module, or the file system server of YARM, takes requests by itself and must not inherit it. An
interface of the library that reports a session that is ready would replace it here.

### Which mount is ours

**The library unmounts by path**, on request and also by itself when a session ends, fails or is dropped. If the
path has come to lead somewhere else, that takes a mount of somebody else. The reviewed version did this. So the mount never asks the
library to unmount. It does that itself in [`place.rs`](../platform/linux/src/format2/place.rs), after a
look at the mounts:

- **A source of its own** identifies the mount of a session: `astrafs-9f86d081884c7d65-2` is group 2 of one run, with 64 random bits
  that are new for each `mount`. It is the first field behind the type in `/proc/self/mountinfo`, and what `findmnt`, `mount` and `df` show. The
  kernel keeps it with the mount until that is gone, also after a move and without a server. The option `fsname` of FUSE sets it, for the superuser and
  through `fusermount3`.
- **The first look**, right after the library has mounted, takes the mount with this source, wherever it is by then. If somebody has bound it to other
  directories, or the kernel has copied it to another place because the mount below is shared, it takes the one at the expected place. If that is not one, no mount is
  certain: nothing is unmounted, only the connection is ended, and the start fails.
- **Two numbers of the kernel**, of the mount and its device, pick this one from its copies later. The kernel gives them to later mounts, so they
  count only on a line with the source. Before an unmount the directory is opened, which keeps its number taken, and compared once more. The control file of a connection is opened first, and used
  only if the connection is alive then, or a mount of the session still has the number.
- **An unmount** goes through an open directory of exactly this mount, wherever that is now. An
  ordinary user needs `fusermount3`, which takes a path.
- **Something on top of the mount or below it** would go with it, even through an open directory. So the
  mount stays, and only its connection is ended. This needs the control files in
  `/sys/fs/fuse/connections`. The message names both and gives the order in which to remove them.
- **The library's own unmount.** The library calls `destroy` before it, and leaves everything alone when the
  connection has ended. So `destroy` ends the connection in one of the two ways above. If neither works
  and the path leads to something else or cannot be followed, it says why and **waits** until somebody has unmounted by hand.
- **After the end of a session**, in operation or in a failed start, the mount looks for the source of the group in the whole table. It asks only a mount
  that has it, so never one of somebody else.

| Where the path leads | What goes | What the message says |
| --- | --- | --- |
| To the mount | The mount | Nothing is left |
| Nowhere, or to another mount, because a directory above was moved | Exactly the mount, at its new place | The path does not lead to the mount. Nothing is left |
| Something is mounted over it or in it, and the control files are there | Only the connection. A dead mount stays below | Both paths, and the order |
| The same without the control files | Nothing. The command waits for an unmount by hand | The same, at once |
| The table cannot be read, or the mount is not in it | Nothing, unless the connection ends by itself | The error, and `findmnt -S SOURCE` |
| Several mounts of the session, none at the expected place | Only the connection | The error, and one that is left |

**What is known after the end of a session:**

| In the table | What it means | Message |
| --- | --- | --- |
| No mount with the source | **Certain: it is gone**, in the mount namespace of the command. Whether by an unmount, or by a cut and an unmount after it, nobody can say | None if the library had no error |
| One with the source, without a server, at the known path or any other | **Certain: it is ours and dead** | An error with its present path, which has just been opened and compared |
| The same, with another mount on top, below or in the way | Certain | An error with both paths and the order |
| Only later mounts, also with the same numbers or at the same path | Certain: ours is gone. They are left alone and not mentioned | As in the first row |
| The table cannot be read, or the mount cannot be opened or gives another answer than a dead one | **Uncertain** | An error that says so, also after a normal end of the library. It names no path, but the source to look for |

**What this guarantees, and what not.** A mount that was there when the server looked is not touched. The
kernel has no call that unmounts only under a condition, so this remains:

- Something that is mounted on top of the mount *between* the look and the unmount goes with it. Both are a few
  system calls apart. Only a process that may mount there can do it.
- For an ordinary user a path can change after the look and before `fusermount3` has followed it. This also takes a
  change by somebody who may write to a directory above, in the time that the helper needs to start. The helper refuses
  mounts of other users.
- Mounts in other mount namespaces, or outside the root directory of the process, are not seen.
- The source is no secret. A program with the right to mount can read it and give it to a mount of its own. This is against accidents, not against the
  superuser. A program between the mount and the kernel that replaces the source, like the [one for fstests](fstests1.md#harness-design), has to undo that in the table.
- **Mountpoints are for this mount alone, and nobody may move, cover or replace them or the directories above while it starts or stops.** Changes in this time are
  not supported.

The mount of the older formats unmounted by path. It is gone.

### What a start can end with

- The mount asks once, without a timeout. The question ends with an answer or with the connection.
  A session that never returns and never answers would hold the start, and with it all requests.
- A failed unmount of a session that still runs is written at once, because the command waits for it.
- After the admission each group can be unmounted without the others, as before.
- **A connection that is cut off after the admission** (`abort` in `/sys/fs/fuse/connections`, or `umount -f`
  that fails) looks like an unmount to the library: fuser 0.20.0 returns no error for either. The mount looks at the table afterwards.
  If its mount is still there, also at another path, this is an error of the group, and the message names it. If the mount is gone too, as after a
  whole `umount -f`, it cannot tell that from an unmount and reports none. If it cannot look, it reports that. In both cases its
  changes are durable and the others go on.

No thread is left over for this: the one that held a place is the one that the library uses, and the
one that asks is the background thread with its child. The mount gives up a place and 16 MiB right before the
library asks for them.

**What this cannot promise.** Requests inside libraries can end the process, and the mounts stay in
the table as `Transport endpoint is not connected` until `fusermount3 -u`:

| Request | When | How it fails |
| --- | --- | --- |
| Buffer of 16 MiB + 4 KiB, fuser 0.20.0 | Once at each mount, and once in the thread of each session | `memory allocation of 16781312 bytes failed`, abort |
| Signal stack of a new thread, Rust's standard library | Each thread | `failed to allocate an alternative stack`, abort |
| Small requests, [below](#what-a-start-allocates) | At any time | Abort |

All of the first two are before the admission. The recovered groups are complete then, and nothing
has run since. An abort later can leave transactions to replay like any crash. To let the buffer fail
in an orderly way needs a change of fuser. This is a [blocker for
production](production-readiness.md#platform-boundaries).

**With a limit on the address space, set `MALLOC_ARENA_MAX=1`.** The GNU C library otherwise takes
64 MiB of address space for each thread as long as it finds them, tries again at each request and
frees them. If that happens while the library asks for its buffer, the request fails although
there is enough. A limit on resident memory does not have this effect. This makes aborts rarer. It is
**no guarantee**, and the mount never sets it. The [measurements](#admission-and-outcomes) show both.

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
request that the allocator refuses ends the mount with a message, and nothing is written. Two things
come later. The start asks for a few short lists and once more for the 16 MiB of each FUSE session.
And the pages of waiting metadata and of an open transaction come when an operation needs them. If
one of those is refused, [its transaction](#a-shortage-during-an-operation) writes nothing.

Three promises are different, and only the first is complete:

| What | Promise |
| --- | --- |
| Memory of the recovery and of each group | Reserved before the first write. A shortage is an error, and no image is changed |
| [Start of the groups](#start-of-the-groups) | Each thread, mount, session and large reservation of this project can fail and cancels all. Requests inside libraries can end the process |
| Normal operation | The tables have their full size. Pages can be refused, with `ENOMEM`. Small requests of FUSE and its replies can end the process |

**The two tables that follow the kernel** have their full size from the start and never grow:

| Table | Policy when it is full | Default | Largest, 1,048,576 entries |
| --- | --- | ---: | ---: |
| Open files and directories, `--open-files` | `ENFILE`, before the name is looked up or created. One more place is for a truncate by name | 360,536 bytes | 92,274,776 bytes |
| Removed inodes, `--inode-state` | The oldest is forgotten, and asking for it gives `ESTALE` | 135,168 bytes | 138,412,032 bytes |

**Each open reference has a number that the kernel never sees twice** in one mount. A place in the
table counts up by the size of the table at each use. A place whose next number would not fit in 64
bits is not used again and counts as taken. When too few are left, opens return `ENFILE` until the next
mount, and a create is refused before it changes anything. The place for a truncate by name is
kept to the end. With the default table one place lasts 4.5 × 10^15 opens.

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
- **The blocks of the journal ring go past the cache.** A recovery reads each of them once, and the
  mount never again. Other blocks that a recovery reads, such as summaries, still use it.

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
| [Starts](../platform/linux/src/format2/starts.rs) | A start that fails at each thread, mount, session, reservation and unmount, early requests, and a session that ends later |
| [Running](../platform/linux/src/format2/running.rs) | Full tables, used up numbers and refused pages in a mounted group, also after a first commit. Needs no FUSE |
| [Limits](../platform/linux/tests/format2_mount/limits.rs) | A full group, 6,000 inodes in one directory, a file above 4 GiB, several groups, the limit of open files, memory |
| [Refusals](../platform/linux/tests/format2_mount/refusals.rs) | Missing and wrong options, [every image that is no volume of format 2](management.md#images-that-are-not-format-2), a refused recovery byte for byte, the image lock, unsupported calls |
| [Shared](../platform/linux/tests/format2_mount/shared.rs) | What only the suites of the older mount had tested, in the terms of this one: appends of two writers, names taken once, a change of the image from outside, a failed device under two groups, late write errors, a full device, a failed last checkpoint, reads side by side with answers in reverse order, a killed reader, a cancelled check, a long dense stream with a partial end |
| [Mapped](../platform/linux/tests/format2_mount/mapped.rs) | Shared mappings of sparse files against a byte oracle: sparse copies, truncates inside a page, punches, a full volume under dirty pages, memory pressure, remounts |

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
  advisory and lags behind plain data writes. It then took the sum of the summaries, and since
  AFS-META2c-FIX3 a [count of the bitmap](format2-fix3.md#f9-exact-free-space).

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
| 20, 24 to 28 | **Some groups served, the others not, and the command waits** | Error, nothing mounted |
| Other values below 29 | Error | Error, nothing mounted |
| 29 and more | Mounted | Mounted |

All groups now [start together](#start-of-the-groups). Since the [second
review](#admission-and-outcomes) a start needs one more task for a moment.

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

These were single runs. The tool put the signal stack of a new thread, which the standard library words
as a panic, into the last column or did not name it. The [next
section](#admission-and-outcomes) has matched runs with every end by its name. **The rise from 30 to 43
aborts with one group stays on record.** No row is a probability for an ordinary mount: nearly all
limits here are chosen to be too small.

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
thread waits a second and tries again. The [next section](#admission-and-outcomes) has writes and
punches of several transactions.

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
cache. A recovery reads as many blocks from the image as before. Two counts must not be mixed: with
`J = 4,096` one group takes **4,092 reads of the ring and 4 of the tails**. **4,104** with an empty journal
and **4,105** with these are *all* reads of the image by a mount of one group, with the headers,
summaries and trees.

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
| The library has no thread: no group is served | The steps `run` there |
| An unmount of one group leaves the others | After each step there |
| A request during the start waits, and reclamation begins only afterwards | `an_early_request_waits_for_the_start` |
| The start frees every thread, also after a panic | `a_start_never_keeps_a_thread` |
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

- The [requests outside this project](#start-of-the-groups) can end the process. Only a change
  of the FUSE library makes its buffer safe.
- Each request puts a job of a few hundred bytes on the heap, and the library allocates for a reply.
  Neither can fail, and it was so before. The copies of names and written data can. This is
  [open](TODO.md).
- An unmount through the library is lazy. A process outside that still works in a directory
  of the mount can delay the end of the command after a failed start or an unmount.
- The limits on tasks and the runs with default arenas were measured by hand on one machine with 4
  processors and glibc. The tests in CI cover one arena. All mounts ran as root.

### Admission and outcomes

The second review of AFS-META2c-FIX2, 2026-12-27, on `87e657d`. The disk format, the journal, the
order of the recoveries, the one workspace, the cache and all limits are unchanged.

| Finding | What it was |
| --- | --- |
| F4d: admission of requests | **A bug, reproduced.** Requests ran before the library had made its threads |
| F4d: failure of an idle group | **A bug, reproduced.** An error of a group without a request ended all others |
| F4e: lists that cannot fail | **A gap, by reading the code.** They were short, 72 bytes for each group or less. Now they are reserved with an error |
| F4f: numbers of open references | **A bug, reproduced with a table that was made old.** No mount can reach it in practice |
| T3: the test for the address space left out aborts | **A gap in the test**, by reading the code |
| T4: the last run was counted as a refusal | **A gap in the test, reproduced** |

#### Requests before the admission

Both cases were reproduced on the reviewed code with hooks in its tests:

- Three groups. The session of group 3 was held, then failed. Before that, a `mkdir` in group 1 had
  succeeded, and reclamation had run in all three groups. The journals held 2, 1 and 1 new
  transactions. The message was `All groups have recovered, and all are unmounted`.
- Three groups in operation. Groups 1 and 3 had completed requests, and group 2 had none. Its session
  returned an error. Both other groups were unmounted, and the message was `the FUSE library did
  not start`.

Now the first is a start that nothing has seen, and the second ends one group. The
[states](#start-of-the-groups) are above. With three groups, each case has requests of applications
that wait, a deleted file of 100,000 bytes in each group that waits for reclamation, and a comparison
of the whole image:

| Case | Requests that waited | Reclamation | Mounts left | Image |
| --- | --- | --- | --- | --- |
| Session 3 is late, then works | All 9 completed | Began after the admission | 3, served | Changed as asked |
| Session 3 fails | All 9 got an error | None | None | As recovered, byte for byte |
| The kernel cuts off group 3 | All 9 got an error | None | 1 dead, named, removed as told | The same |
| Group 1 works and fails before session 3 does | All 6 got an error | None | 1 dead, named, removed as told | The same |
| Idle group 2 fails after the admission | None there. Groups 1 and 3 complete theirs before and after | As usual | Groups 1 and 3, served | All of it in the next mount |
| Group 2 fails after a completed write | The same | As usual | Groups 1 and 3, served | The write is there in the next mount |
| The kernel cuts off group 2 after a completed write, and its session fails | The same | As usual | Groups 1 and 3, served, and 1 dead, named | The same |
| Each of the 21 steps fails, one after the other | None or an error | None | None | As recovered, byte for byte |

A new mount of the same image worked after each, and its check was clean.

#### What a start allocates

A scratch copy with a counting
allocator named the owner of every request to the Rust allocator, from the entry to the admission.
Defaults, `J = 1,024`:

| When | Owner | 1 group: requests, bytes | 4 groups | If it is refused |
| --- | --- | ---: | ---: | --- |
| Before the first recovery | AstraFS, large and lists | 74, 37,661,260 | 263, 144,304,768 | Error |
| | AstraFS, small. The largest is 136 bytes | 8, 552 | 26, 1,656 | Abort |
| | Standard library and options for FUSE | 4, 315 | 7, 483 | Abort |
| During the recoveries | Everybody | **0** | **0** | |
| After them | AstraFS: a session of 16,846,848, and lists | 3, 16,846,992 | 9, 67,387,968 | Error |
| | AstraFS and the threads that it creates, small. The largest is 640 bytes | 81, 2,993 | 325, 14,124 | Abort |
| | FUSE: **two buffers of 16,781,312 for each group** | 2, 33,562,624 | 8, 134,250,496 | **Abort** |
| | FUSE, small. The largest is 280 bytes | 28, 2,070 | 112, 8,280 | Abort |

Not in the table, because Rust does not allocate it: the stack of each thread, 2 MiB of address
space, whose refusal is an error, and its signal stack, whose refusal is an abort. Messages of an error
are strings, too. A page pool now also counts the growth of its own list.

What is left without an error in AstraFS are shared counters, channels, names of threads and paths.
Rust has no stable call that lets them fail.

The test refuses the first request of each kind, those in the scans, and **all 7 after the
recoveries**, with one, two and three mounts in place. Each gave the exact message, no mount, an image as recovered,
and a good mount afterwards. The [test of the reservations](../platform/linux/src/format2/shortages.rs)
still refuses all 183 places before.

#### Address space of a start

The reviewed and the corrected program, on the same images and limits, four
threads and default options, in random order and four at a time. A trial counts as mounted if every group listed its
directory and the command ended without an error. Every trial has one end, and each row adds up.
Two series with different orders, 3,808 trials, added up:

| Series | Program | Mounted, clean end | Refused before a write | Refused after the recoveries | Aborted | Trials |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 4 groups, 140,000 to 700,000 KiB | Reviewed | 39 | 6 | 307 | 98 | 450 |
| | Corrected | 47 | 6 | 313 | 84 | 450 |
| 1 group, 40,000 to 600,000 KiB | Reviewed | 335 | 2 | 33 | 80 | 450 |
| | Corrected | 336 | 2 | 32 | 80 | 450 |
| **One arena**, 4 groups, 140,000 to 300,000 KiB | Reviewed | 326 | 26 | 288 | 2 | 642 |
| | Corrected | 326 | 26 | 290 | 0 | 642 |
| **One arena**, 1 group, 30,000 to 120,000 KiB | Reviewed | 264 | 48 | 48 | 2 | 362 |
| | Corrected | 264 | 48 | 48 | 2 | 362 |

**None of the 3,808 panicked, had no end in time or ended in an unexpected way**, and in none that did *not* abort did some
groups list their directory and others not. **What this did not show**, corrected on 2026-12-27:

- "Mounted" says that every group listed its directory once and that the command ended without an error. **No file was
  read**, so it says nothing about the contents.
- An abort was only counted as an abort. Whether some groups had answered before it was not recorded in the result, so the 348 aborts are
  no evidence that no group was served in part of them. By the [order of a start](#start-of-the-groups) an answer comes only after the admission.
- The numbers of the table stand as measured. The [next section](#identity-and-evidence) has a series of the same size that reads
  every file and keeps both facts apart.

The causes, from the message of each end:

| End | Cause |
| --- | --- |
| Refused before a write, 164 | A reservation of AstraFS, always |
| Refused after the recoveries, 1,359 | No thread: 1,226. The room for a FUSE session: 132, only with one arena and 4 groups. No child process: 1 |
| Aborted, 348 | The receive buffer of FUSE: 337. Signal stack of a new thread: 6. A small request of 41 or 56 bytes, whose owner the message does not tell: 5 |

The difference of 98 and 84 is small beside the difference between two series of the same program, 48
and 50 or 42 and 42. **The corrections do not claim fewer aborts.** The reviewed [test](../platform/linux/tests/format2_mount/recovery.rs)
passed over an abort, so an interval of mounts could be reported with one inside. Now it ends there.

#### Changes cut short

Every request for a page in one operation, refused once, or together with all
behind it. "None" had no write, no flush and no commit. For the others the test compares the returned
bytes, the writes and flushes of the device with the counts of the group, the commits, contents,
size and blocks of the file, a second file, and a recovery from the bytes alone. Then the rest of the same
call worked.

| Operation | Shortage | Runs with a refusal | None | Durable front | Whole all the same |
| --- | --- | ---: | ---: | ---: | ---: |
| `write` of 9,000 bytes, 1 commit | One request | 106 | 104 | 0 | 2 |
| | Lasting | 106 | 106 | 0 | 0 |
| `write` of 600,000 bytes, 3 commits | One request | 76 | 6 | 0 | 70 |
| | Lasting | 76 | 70 | **1**: 524,288 bytes after 2 commits | 5 |
| Hole over 370 extents, 3 commits | One request | 16 | 6 | 0 | 10 |
| | Lasting | 16 | 6 | **2**: 1,007,616 bytes after 1 commit | 8 |

- Each row had one more run without a refusal. It is a control and no longer counted. The reviewed
  test reported it as "whole": 101 and 3, where 103 refusals had left 101 and 2.
- The two operations of several transactions start at the 99th request. Those before are pages that
  every transaction takes in advance, and the first two rows cover each of them.
- The refusals were 106, 110, 76, 876, 16 and 21 by number, because a lasting shortage refuses more than one.
- **One refused request alone never cut an operation short here.** After a commit the mount runs a
  checkpoint, uses the pages of the older transactions again and tries once more. Only a later
  transaction that is larger than all before it needs a new page then.

#### Numbers of open references

A table for two files had a place 0 with the number 2^64 - 1. The
next one was 2 and belonged to place 2, so the file could be neither found nor closed. With overflow checks this was a
panic. Now the place [is retired](#memory).

| Requirement | Test |
| --- | --- |
| Each thread, mount, session and unmount of a start | `one_group_starts_or_leaves_nothing`, `several_groups_start_together_or_not_at_all` in [Starts](../platform/linux/src/format2/starts.rs) |
| A late session, its failure, a cut connection, a group that worked and failed: with waiting requests and reclamation | `a_late_session_holds_all_work_back` |
| An error of an idle group, an acknowledged change, a cut connection, an unmount of each group | `a_later_failure_is_one_of_its_group_only` |
| The process ends between a question and its answer; the alarm of the tests ends a request that waits | `an_abort_before_an_answer_ends_the_process` |
| No child process; what the child says | `a_group_that_nobody_can_look_at_cancels_the_start`, `the_child_of_a_start_looks_once` |
| Failed cleanup: an unmount that is refused, by a hook; a real dead mount, by the kernel | `a_failed_cleanup_is_said` |
| The directory leads somewhere else: its parent was moved, or, only as root, another file system was mounted over it | `something_else_at_a_mountpoint_cancels_the_start` |
| Every order of the start without FUSE, and a panic | `a_start_never_keeps_a_thread` |
| Refused memory before, during and after the recoveries, with 0 to 3 mounts | `every_request_for_memory_of_a_start_can_be_refused` |
| Growth of the list of a pool | `a_shortage_comes_before_the_change`, 2 of its refusals for each operation |
| Numbers at the end of 64 bits, for tables of 2 to 17 places; one place and all places used up; old numbers | `a_number_never_wraps_into_another_place`, `a_table_without_numbers_is_full` in [Tables](../platform/linux/src/format2/tables.rs) |
| A create without a number is refused before the change; a truncate by name still works | `without_numbers_a_create_is_refused_before_the_change` in [Running](../platform/linux/src/format2/running.rs) |
| Refused pages, also after a commit | `a_shortage_never_hides_what_is_written`, `a_shortage_after_a_commit_ends_a_write_short`, `a_shortage_after_a_commit_leaves_part_of_a_hole` |
| Each end of a trial by its own evidence; an abort between two mounts that worked | `each_end_of_a_trial_has_its_own_name`, `an_abort_ends_an_interval_of_mounts` in [Recovery](../platform/linux/tests/format2_mount/recovery.rs) |
| The real allocator, one arena, every trial counted | `an_address_space_limit_starts_all_or_nothing` |

**Do the tests notice a mistake?** Seventeen were made on purpose, one at a time, in a scratch copy. An
eighteenth copy without one passed. Each was noticed:

| Mistake | Noticed by |
| --- | --- |
| The mount asks from a thread of its own, as in the first version | `an_abort_before_an_answer_ends_the_process` and 2 others |
| A child that cannot be started counts as an answer | Only `a_group_that_nobody_can_look_at_cancels_the_start` |
| Requests, or reclamation, run before the admission | `a_late_session_holds_all_work_back` and others |
| Admission although a session has ended | `a_start_never_keeps_a_thread` and 3 others |
| No cancellation after a failure | The tests do not end, and their alarm stops them |
| No unmount after a failure | `several_groups_start_together_or_not_at_all` and 4 others |
| No look at the directory after a failed start | `a_failed_cleanup_is_said`, `a_late_session_holds_all_work_back` |
| No look at the directory after a later failure | Only `a_later_failure_is_one_of_its_group_only`, since it cuts a connection |
| The answer of something else counts as the session | `something_else_at_a_mountpoint_cancels_the_start`, `a_start_never_keeps_a_thread` |
| A list of the start without a reservation | Only `every_request_for_memory_of_a_start_can_be_refused` |
| The list of a pool without a reservation | Only `a_shortage_comes_before_the_change` |
| Numbers of open references wrap; places without a number do not count, or are used again | The tests in [Tables](../platform/linux/src/format2/tables.rs) and `without_numbers_a_create_is_refused_before_the_change` |
| A shortage after a commit is an error; it counts as the whole write | `a_shortage_after_a_commit_ends_a_write_short` and others |

Weak places of the new tests came to light in this way and are fixed: nothing cut a connection
after the admission, a copy of an image in use was expected to be sound, and a failed test could leave a process that
nothing ends. In CI the test for the
address space also reported a mount without an end once. It was the test: it unmounted only once, and a
process that another test had just started kept the mount busy. With many such processes this
happened in 3 of 3 runs, and with a repeated unmount in none of 124 mounts.

**Costs**, both programs on the same images, release builds:

| | Reviewed | Corrected |
| --- | --- | --- |
| Reads, writes and flushes of a start and an unmount, 4 groups with pending changes | 16,396, 6,088, 16 | The same but one read |
| The same after a clean unmount | 16,396, 8, 8 | The same but one read |
| Peak memory, 1, 2, 4, 8 groups with pending changes, defaults | 10.6, 22.7, 25.1, 30.1 MiB | 10.7, 22.7, 25.2, 30.1 MiB |
| The same without a cache, one thread | 10.3, 21.7, 23.4, 26.5 MiB | 10.3, 21.8, 23.4, 26.6 MiB |
| Threads once mounted, 1, 2, 4, 8 groups, defaults | 8, 15, 29, 57 | The same |
| Time to mount, 1, 4, 8 groups, median of 15 | 13.3, 61.3, 113.4 ms | 13.2, 66.0, 126.1 ms |
| Time to unmount | 2.8, 9.5, 16.3 ms | 2.8, 9.6, 16.4 ms |
| Requests for memory by an empty file, a block written, a block read, `statfs` and `unlink` together | 20.03, 4,690 bytes | The same |
| Tables of open references and removed inodes, bytes | 360,536 and 135,168 | The same |

- The one read more is after the admission. The first `statfs` of the measuring tool and the
  reclamation want the same block and both miss the cache. The reads of the recoveries are the same.
- The mount takes about 1.5 ms longer for each group beyond the first, because the sessions start one after the other.
- Four groups need 29 tasks once mounted. The start needs a task for the child, and the kernel gives
  back that of the one before a little later: with 30 allowed 0 of 30 starts worked, with 31 18
  of 20, with 32 and 33 all 30. Every other one ended with an error and no mount.
- Speeds of the five operations with one thread were equal within the noise, median of 10.

**Decisions of the owner, 2026-12-27**, on what the FUSE library cannot promise:

- Format 2 stays experimental and opt-in, and keeps this library and the reservation for now.
- `MALLOC_ARENA_MAX=1` is a mitigation, no guarantee, and is never forced.
- Large requests of AstraFS itself must end in an orderly error wherever Rust allows it.
- Aborts from outside stay a [blocker for production](production-readiness.md#platform-boundaries). A
  change of the library, or another way to receive requests, is a piece of work of its own.
- The rise from 30 to 43 aborts stays in the record.

**Limitations**

- The library gives no direct sign that a session works. The answer to the mount's own question is one for
  its thread and its buffer. It is none for the library's thread for interrupts, which it may
  start later. If that is refused, the library goes on without it.
- A session that neither answers nor ends would hold the whole start. No case is known.
- With something else mounted over a mount and no control files of FUSE, or after a failed unmount, the command waits for an
  unmount by hand. It says so.
- The measured sweeps are from one machine, 4 processors, glibc, as root. The tests of the start ran both
  as root and as an ordinary user. CI runs as an ordinary user, so it does not mount over a directory.

### Identity and evidence

The third review of AFS-META2c-FIX2, 2026-12-27, on `fc662cf`. The disk format, the journal, the recoveries,
the workspace, the cache and all limits are unchanged. All four were established on that revision first.

| Finding | What it was |
| --- | --- |
| F4g: an unmount takes another mount | **A bug, reproduced twice.** A `tmpfs` with a file was mounted over group 1. The cancellation of a start removed it and left the mount of AstraFS, which the message then called dead. The same happened when the library unmounted by itself as a session was dropped |
| F4h: the number of the child stays valid | **A bug, reproduced.** After the admission a process with this number still got zeros for the space. The number is free then, and the kernel can give it to any program |
| F4i: one state for four facts | **A bug, reproduced.** A child that could not be started, then a callback: "works". The callback first: a failure. An answer by something else was forgotten in both orders. A dead mount changed nothing at all |
| T5: errors of reads were dropped | **A gap in the test, reproduced.** With *every* read made to fail, the test still counted 11 mounts and passed |

The corrected [order](#start-of-the-groups) and the [identity of a mount](#which-mount-is-ours) are above.

**Another mount at the path.** Group 1 of three, with a stranger that has a file and is served by another
process, or is dead, or is a `tmpfs`. After each case the stranger has the same numbers and options in the table, and its
file can be read and a new one written:

| The path of group 1 leads to | When | Groups 2 and 3 | Group 1 | Image |
| --- | --- | --- | --- | --- |
| A new directory, another FUSE mount, or a dead one, after the directory above has moved | Before the last mount fails | Gone | Gone, at its new path | As recovered |
| | Before its question, also with a callback of an application before the end of the child | Gone | The same | The same |
| | When all sessions worked, right before the admission | Gone | The same | The same |
| A file system that was mounted over it | The same three moments | Gone | Dead, below the other one. Removed as told | The same |
| The same over the directory above, with another file system in it at the very same path | The same | Gone | The same. The message names the one that hides it | The same |
| The first of these, without control files | Before the admission | Gone at once | Waits, until the test has unmounted the other one | The same |
| Each of these, after the admission, and the loop of the library fails | In operation | Served as before | Gone or dead as above | Its changes are in the next mount |

These are 18 failed starts as root, and 12 as an ordinary user, who cannot mount over a directory.

**A cut connection without a made up error.** Three groups in operation, each with an acknowledged file. The kernel cuts off
group 2 through its control file, and the library returns no error. Groups 1 and 3 go on, before and after. The command ends with an error that names
the dead mount of group 2. All three files are in the next mount. An unmount of each group by itself still ends without an error.

**Orders of a start.** The states are plain values, so a test can try every order. All sequences of up to
5 events out of 12 for one group are **271,452**, 167 of them admitted. **181,440** orders of 8 events of two groups follow, 2,458 admitted. After every event the state is
compared with rules that know only the history: what may be admitted, the reported failure, and which process is taken for the child.
That covers the state, not the kernel. Both orders of each pair with a callback, the ends of real children and real mounts have tests of their own.

| Requirement | Test |
| --- | --- |
| Another mount or directory at the path, 5 kinds at up to 4 moments | `something_else_at_a_mountpoint_cancels_the_start` in [Starts](../platform/linux/src/format2/starts.rs) |
| A mount below another one without control files: waits, says so, goes on after an unmount by hand | `a_mount_below_another_one_waits_for_an_unmount` |
| The library's own unmount after the loop has failed, also with something mounted in a directory of the mount | `the_library_never_unmounts_a_stranger` |
| Thirteen ways in which a path and a mount can part, also with reused numbers | `a_mount_is_known_by_its_source` in [Place](../platform/linux/src/format2/place.rs) |
| A mount that was never seen, a path that cannot be followed; the mount that hides another | `what_was_never_seen_is_not_unmounted`, `what_hides_a_mount_has_a_name` |
| A refused unmount; independent cleanup of the others | `a_failed_cleanup_is_said` |
| Each thread, mount, first look, session and unmount of a start refused in turn | `one_group_starts_or_leaves_nothing`, `several_groups_start_together_or_not_at_all` |
| A real cut without an error of the library | `a_connection_that_is_cut_off_is_no_unmount`. The one with a made up error stays: `a_later_failure_is_one_of_its_group_only` |
| The number of the child: before it is known, a second request, another process, after a cancellation and after the admission, also in a group that nobody has used | `a_question_waits_for_its_number_and_counts_once`, `the_number_of_the_child_means_nothing_later` |
| An application that asks first gets the real fields | `an_application_that_asks_first_gets_the_real_space` |
| Every order; pairs in both orders | `every_order_of_a_start_follows_the_rules`, `the_order_of_a_callback_and_a_failure_does_not_matter` |
| Each end of a real child, before and after a callback | `each_end_of_a_child_is_its_own_failure` |
| A read with an error, a short, empty or wrong one, a missing one, and aborts and dead mounts beside them | `a_read_that_fails_is_never_a_mount` in [Recovery](../platform/linux/tests/format2_mount/recovery.rs) |
| Mounted means: every group listed, every file read with the right bytes, status 0, no mount left, a clean check | `an_address_space_limit_starts_all_or_nothing`, `each_end_of_a_trial_has_its_own_name` |

**Do the tests notice a mistake?** Thirty were made on purpose, one at a time, in scratch copies: 25 in the mount and 5 in the test
of the address space. Copies without one passed.

| Mistake | Noticed by |
| --- | --- |
| The cleanup takes whatever is at the path, as the library does | `something_else_at_a_mountpoint_cancels_the_start`, `the_library_never_unmounts_a_stranger` |
| No guard before the library's own unmount | The tests of the start end without a result |
| A mount on top is ignored; the guard does not wait | `the_library_never_unmounts_a_stranger`; `a_mount_below_another_one_waits_for_an_unmount` |
| The number is not compared right before the unmount; the wrong mount is named | Both tests with another mount. **At first nothing noticed the first one.** The case with a file system over the directory above was added for it |
| Only one of the two numbers counts; what nobody can say is harmless; a mount that was never seen counts as gone | The tests in [Place](../platform/linux/src/format2/place.rs) |
| Numbers that the kernel has given to a later mount are taken for the old one | `the_library_never_unmounts_a_stranger`, `the_number_of_the_child_means_nothing_later` |
| The number of the child stays valid | `the_number_of_the_child_means_nothing_later` and most others |
| It counts after the admission | `every_order_of_a_start_follows_the_rules`. Two checks prevent this, and only without both does it happen |
| A `statfs` before the number is known does not wait | `a_question_waits_for_its_number_and_counts_once`, `an_application_that_asks_first_gets_the_real_space` |
| A callback makes up for a failure; a dead mount waits for the end of its session | The orders and pairs; the tests of the start do not end, and are stopped |
| No look at the paths before the admission; an unseen question always means a stranger | `something_else_at_a_mountpoint_cancels_the_start`; `a_late_session_holds_all_work_back` |
| Admission although a session has ended; requests or reclamation before it; no cancellation; no unmount | `a_late_session_holds_all_work_back` and others |
| A connection that is cut off counts as an unmount; nothing is said about what is left, at the start or later | `a_connection_that_is_cut_off_is_no_unmount`, `a_failed_cleanup_is_said` and others |
| In the test: errors of reads do not count | `a_read_that_fails_is_never_a_mount` |
| In the test: every read fails, one fails, one has a wrong byte, one is left out | `an_address_space_limit_starts_all_or_nothing` |

The work on this also found, and fixed, three things in the new code and its tests:

- The first version read the table of mounts while the memory of a session was free for the library. That took a piece out of it, and
  with little address space a start could mount at one limit and refuse at the next higher one. The limits are as before now.
- A session that ended by itself just before the question of the mount was reported as something else at the path, in 7 of 18 starts on a busy
  machine. The mount now looks which of the two it was. 0 of 30 since.
- One test expected an answer from a start that could be over already.

**Address space, matched again.** `fc662cf` and the corrected program, the same limits as [before](#address-space-of-a-start), two random orders, four at a time.
New images: 40 files of 0 to 150,000 bytes in each group, whose bytes are known, and 20 to 23 transactions to replay. **Mounted** now means that every file of every
group was read with the right bytes, the command ended without an error, no mount was left and the check was clean:

| Series | Program | Mounted, all files right | Refused before a write | Refused after the recoveries | Aborted | Trials |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 4 groups, 140,000 to 700,000 KiB | Reviewed | 53 | 6 | 305 | 86 | 450 |
| | Corrected | 51 | 6 | 308 | 85 | 450 |
| 1 group, 40,000 to 600,000 KiB | Reviewed | 339 | 2 | 32 | 77 | 450 |
| | Corrected | 334 | 2 | 33 | 81 | 450 |
| **One arena**, 4 groups, 140,000 to 300,000 KiB | Reviewed | 326 | 26 | 290 | 0 | 642 |
| | Corrected | 326 | 26 | 288 | 2 | 642 |
| **One arena**, 1 group, 30,000 to 120,000 KiB | Reviewed | 264 | 48 | 48 | 2 | 362 |
| | Corrected | 264 | 48 | 50 | 0 | 362 |

- In none of the 3,808 trials did a file have wrong bytes, or a read fail for another reason than an abort, and none had some groups that were read
  whole and others not, no end in time, or another end than these.
- All 333 aborts: the receive buffer of FUSE 324, the signal stack of a new thread 6, a small request of 41 or 56 bytes 3.
  In 154 of them a reader had been waiting and got `ENOTCONN` or `ECONNABORTED`, and in none had any group been read whole. The image was sound after
  each. **An abort is still an abort**, and no row says how likely one is for an ordinary mount.
- All 1,354 refusals after the recoveries left a sound image, and all 164 before a write left the image unchanged.
- The two programs differ by less than two series of one program did. This is no evidence for fewer aborts, nor for more.
- With one arena, 2 of 642 mounts aborted here with the corrected program, and 2 of 642 with the reviewed one the time before. `MALLOC_ARENA_MAX=1`
  stays a mitigation without a guarantee. The older observation of 30 and 43 aborts [stays on record](#start-and-dynamic-tables).

**Costs**, `fc662cf` and the corrected program on the same images, release builds, measured one after the other:

| | Reviewed | Corrected |
| --- | --- | --- |
| Reads, writes and flushes of a start and an unmount, 4 groups with pending changes | 16,396 or 16,397, 6,088, 16 | 16,397, 6,088, 16 |
| The same after a clean unmount | 16,397, 8, 8 | The same |
| Time to mount, 1, 4, 8 groups, two medians of 15 | 13.2 and 13.3, 63.6 and 65.0, 121 and 128 ms | 13.4 and 13.6, 65.5 and 66.8, 121 and 130 ms |
| Time to unmount | 2.8 and 2.7, 9.7 and 9.4, 16.4 and 16.5 ms | 2.9 and 2.8, 9.5 and 9.6, 16.8 and 16.5 ms |
| Peak memory, 1, 2, 4, 8 groups with pending changes, defaults | 10.7, 22.8, 25.3, 30.2 MiB | 10.8, 22.8, 25.3, 30.2 MiB |
| Memory once mounted | 5.6, 22.8, 25.3, 30.2 MiB | The same |
| Address space, the same mounts | 513,224, 1,004,836, 1,988,060, 2,316,108 KiB | 48 KiB more each, from the larger program |
| Tasks once mounted, 1, 2, 4, 8 groups | 8, 15, 29, 57 | The same |
| Tasks of a start of 4 groups | 31, all of 10 mounts. With 30 none | 31, 9 of 10. With 32 all, with 30 none |
| Requests for memory by a whole mount and unmount, 1 and 4 groups | 285, 1,017 | 557, 2,141 |
| Their bytes | 88,118,039, 346,122,776 | 54,513 and 219,833 more |
| Requests for memory by a create, a block written, a block read, `statfs` and `unlink` together | 20.03, 4,690 bytes | The same |
| Time of these five | 1,793, 1,184, 10.1, 65.6, 1,422 µs | 1,806, 1,197, 10.0, 65.7, 1,409 µs |
| Tables of open references and removed inodes, bytes | 360,536 and 135,168 | The same |

- The requests for memory that are new belong to the looks at the table of mounts, one small one for each line of it: this machine had 46.
  All but a few bytes are given back at once. None comes with a request of an application.
- **After the admission a request takes no new lock and no new memory.** Only a `statfs` reads the flag of its group once more, an atomic
  one that every request has read before. The first one of an idle group also takes the lock of the start, as every first request does. Each
  group keeps one more open file, the copy of its connection, until its end.
- **Corrected by the [fourth review](#source-and-children):** this said that there is one child at a time. There can be one for each group. Without early
  requests a second one is there while the kernel still ends the first, which is why the limit of 31 is not safe.
- **Stacks.** The [memory test](../platform/linux/tests/format2_mount/recovery.rs) now measures what each thread has ever used, after recoveries, creates of
  700,000 bytes, renames and removals: **at most 32 KiB of 2 MiB** on x86-64, 1,160 KiB for all 56 threads of 8 groups. On AArch64 in CI it is
  at most 32 KiB too, and 1,312 KiB for the 56 threads.
  These are whole pages of what ran, no bound. The reviewed revision has no such measurement. The limits for the core are [tests of
  their own](format2-namespace.md) and unchanged.

**Decisions of the owner, 2026-12-27**

- **The child and `/proc` are accepted for this experimental adapter**, with the cost of the last review: 13.3, 61.3 and
  113.4 ms before, and 13.2, 66.0 and 126.1 ms with it for 1, 4 and 8 groups. They stay inside the Linux adapter, their
  [needs](#start-of-the-groups) are documented, and a failure of the child is reported as what it is. An interface of the library that
  reports readiness is a possible improvement. The kernel implementation and the file system server of YARM must not inherit this.
- **A connection that is cut off after the admission is provisionally accepted**, as long as completed changes are durable, the
  other groups go on, a recovery from the bytes is right, a dead mount is reported where it can be seen, and an ordinary
  unmount of one group works. The library treats `ENODEV` and `ECONNABORTED` as a normal end. No change of the library is forced for it.
- **Aborts from outside**: the [decision above](#admission-and-outcomes) is unchanged. Format 2 stays experimental and opt-in,
  `MALLOC_ARENA_MAX=1` is a mitigation and never forced, and this blocks production use.

**Limitations**

- The time between a look and an unmount, [above](#which-mount-is-ours). To close it needs a call of the kernel or a library that
  leaves the unmount to the caller *and* a mount that nobody else can reach. `fsopen` and `move_mount` would give a mount as an open file, but not
  an unmount under a condition, and an ordinary user may not call them. A private mount namespace would hide the mount from those who should use it.
- A connection that ends together with its mount looks like an unmount.
- The look at the table takes memory in the start, 1 to 2 reads of `/proc/self/mountinfo` for each group. A refused request there is an abort, like
  the other [small ones](#what-a-start-allocates).
- `statfs` showed a free count that nothing had verified. [Corrected](format2-fix3.md#f9-exact-free-space) in FIX3.
- Tests over a covered directory need root, so CI runs the 12 other starts.

### Source and children

The fourth review of AFS-META2c-FIX2, 2026-12-27, on `1e59f4d`. The disk format, the journal, the recoveries, the workspace, the
cache, the states of a start and all limits are unchanged. All three were established on that revision first.

| Finding | What it was |
| --- | --- |
| F4j: the first look takes another session | **A bug, reproduced twice with real mounts.** The numbers of a mount were compared well later, but the first look took any mount called `astrafs` at the path. Another AstraFS session that had come there between the mount and the look was unmounted while it worked, and the mount of the group stayed. If the start went on instead, its cancellation did the same and then did not end |
| F4k: a moved, dead mount counts as unmounted | **A bug, reproduced.** After the admission the directory above group 2 was moved, then its connection was cut. The command ended without an error and left a dead mount at the new path. The same numbers at another path counted as "nothing is left" |
| D2: how many children | **The documents were wrong.** One child at a time was claimed. With early requests there are as many as groups: 1, 2, 4 and 8 of 1, 2, 4 and 8 were seen at once. Even without them, 2 were seen in one start of 4 groups |

**The choice.** A [source for each session](#which-mount-is-ours) needs one option that was already in use, no new dependency and no memory that grows.
It stays with the mount to its end, so it settles F4k as well. Recent kernels also name the connection of an open `/dev/fuse` in `/proc/self/fdinfo`. That
would be a direct proof, but older ones do not have it, and it says nothing once the connection is gone.

- **For users:** `findmnt -t fuse`, `mount` and `df` show `astrafs-RANDOM-GROUP` instead of `astrafs`. A script that looks for the source `astrafs` does not find
  a format 2 mount any more. The type is `fuse` as before, and the older formats keep their source.
- **For fstests:** its [helper library](fstests1.md#harness-design) replaces the source, so it now gives the daemon a table with the original one. With the unchanged library a
  format 2 mount fails to start, and leaves nothing. Checked are a mount, a file and an unmount through the helper, for both formats. The tests of fstests were not run again.
- **A few milliseconds after a start** an unmount without `-z` can be refused as busy, if a child is still ending at the mount. That was so before: in 3 of 20 starts with an early
  request with the reviewed program and 1 of 20 with the corrected one, for 7 ms at most. The next try works.

**Another mount at the path.** The [table above](#identity-and-evidence) has two more moments now: right after the mount of group 1 and before the first look at it, where the start goes on, or fails at once.
With the 5 kinds of other mounts these are **28 failed starts as root and 18 as an ordinary user**. The other mount kept its numbers, its files and its use in each, and the image was as recovered.

**Tasks of a start**, the release program under a limit of the kernel on tasks (`pids`), 6 starts for each limit. "Early" means that an application asks each group before its session runs:

| Groups | Tasks once mounted | [Bound](#start-of-the-groups) for a start | Most seen, early | Early requests: one below the bound; at it | No early requests: refused in all 6, in some, in none |
| ---: | ---: | ---: | ---: | --- | --- |
| 1 | 8 | 9 | 9 | 6 of 6 refused; 6 of 6 mounted | 8; –; 9 and more |
| 2 | 15 | 17 | 17 | 6 refused; 6 mounted | 15 and 16; –; 17 and more |
| 4 | 29 | 33 | 33 | 6 refused; 6 mounted | 29 and 30; 31; 32 and more |
| 8 | 57 | 65 | 65 | 6 refused; 6 mounted | 58; 59 and 60; 64 and more |

- The bound is calculated: each group makes one child in its life. The limits show that it is exact with early requests. Without them the kernel can still count a child that
  has ended, so more than one is needed there too.
- Every refusal named the group, mounted nothing and left a sound image, and the next start without a limit worked. The reviewed program gave the same results in the 12 cases tried with it: one
  below the bound and at it for 1, 2 and 4 groups, except that with 4 groups and no early requests both worked in all 6.
- [The test](../platform/linux/src/format2/starts.rs) holds an early request in each group, counts the children that live and those that have ended but still have a number right before the admission, and checks
  that all are gone after it, or after a cancellation at this moment. All of them lived: 1, 2, 4 and 8, none waiting to be collected.

| Requirement | Test |
| --- | --- |
| The first look, 13 tables in both orders: alone, moved, another session at the path, another group, copies, none, several without a certain one | `a_new_mount_is_found_by_its_source` in [Place](../platform/linux/src/format2/place.rs) |
| The same with real mounts, in a cancellation and in a start that goes on | `something_else_at_a_mountpoint_cancels_the_start` in [Starts](../platform/linux/src/format2/starts.rs) |
| Each call has other sources, and each group | `each_session_has_its_own_source` |
| A mount of ours bound to another directory: the first goes, the copy is dead and named. With another file system at the path too, no mount is unmounted | `a_copy_of_a_mount_is_left_and_said` |
| Somebody still uses the mount | `a_mount_in_use_ends_with_its_start` |
| A: an ordinary unmount is quiet | `an_end_that_nobody_can_check_is_said`, and every test that mounts |
| B: dead at its path | `a_connection_that_is_cut_off_is_no_unmount`, `a_failed_cleanup_is_said` |
| C: the same numbers at another path, ours or not | `what_is_left_is_known_by_its_source`, `a_moved_mount_without_a_server_is_no_unmount` |
| D: no table | `without_the_table_nothing_is_certain`, `an_end_that_nobody_can_check_is_said` |
| E: later mounts with the same numbers or path | `what_is_left_is_known_by_its_source`, `the_library_never_unmounts_a_stranger` |
| F: moved and alive | `something_else_at_a_mountpoint_cancels_the_start`, `the_library_never_unmounts_a_stranger` |
| G: the message of a cancelled start and of a normal end | `an_end_that_nobody_can_check_is_said`, both |
| Children: 1, 2, 4, 8 groups, with and without early requests, admitted and cancelled | `each_group_has_one_child_at_most` |

**Do the tests notice a mistake?** Fifteen were made on purpose in scratch copies. An unchanged copy passed.

| Mistake | Noticed by |
| --- | --- |
| **The first look of the reviewed version** | `a_new_mount_is_found_by_its_source`, `something_else_at_a_mountpoint_cancels_the_start` |
| One source for all sessions; one without the random number; only its beginning is compared | The same, `each_session_has_its_own_source` and up to 8 others |
| Of several mounts the first one counts | `a_new_mount_is_found_by_its_source`, `a_copy_of_a_mount_is_left_and_said` |
| Numbers without the source, at the end or for the path | `what_is_left_is_known_by_its_source`, `a_mount_is_known_by_its_source` and others |
| **Only the known path counts at the end, as in the reviewed version**; only the known number | `a_moved_mount_without_a_server_is_no_unmount`, `a_copy_of_a_mount_is_left_and_said` |
| No table means nothing is left; a doubt after a normal end is not said; the message names a path | `an_end_that_nobody_can_check_is_said` and others |
| The connection does not end when no mount is certain, or when the mount is gone and still in use | **At first nothing.** `a_copy_of_a_mount_is_left_and_said` was made stricter and `a_mount_in_use_ends_with_its_start` added |
| After a panic of a worker the message does not say what is left | **Nothing.** No test makes a worker panic |

Two checks have no mistake of their own, because only a change within microseconds would show it: the second look at a directory that is open, and at a control file that is open.

**Costs**, `1e59f4d` and the corrected program on the same images, release builds, one after the other:

| | Reviewed | Corrected |
| --- | --- | --- |
| Reads, writes and flushes of a start and an unmount, 4 groups with pending changes | 16,397, 6,088, 16 | The same |
| The same after a clean unmount | 16,397, 8, 8 | The same |
| Time to mount, 1, 4, 8 groups, median of 15 | 13.8, 68.7, 131.5 ms | 14.0, 66.6, 132.2 ms |
| Time to unmount | 3.0, 9.9, 17.5 ms | 3.0, 10.1, 17.3 ms |
| Peak memory, 1, 2, 4, 8 groups with pending changes, defaults | 10.7, 22.8, 25.3, 30.1 MiB | 10.6, 22.7, 25.3, 30.1 MiB |
| Address space, the same mounts | 513,272, 1,004,884, 1,988,108, 2,316,156 KiB | 4 KiB more each |
| Tasks once mounted | 8, 15, 29, 57 | The same |
| Open files once mounted, 1, 4, 8 groups; most seen | 6, 12, 20; 9, 15, 23 | The same |
| Requests for memory by a whole mount and unmount on this machine, 1 and 4 groups | 462 to 465, 1,767 to 1,771 | 466 to 467, 1,775 to 1,777 |
| Their bytes, most | 88,146,163, 346,236,749 | 88,146,568, 346,237,254 |
| Requests for memory by a create, a block written, a block read, `statfs` and `unlink` together | 20.03, 4,690 bytes | The same |
| Time of these five, median of 10 | 1,882, 1,234, 10.4, 64.0, 1,451 µs | 1,806, 1,284, 10.1, 63.7, 1,478 µs |

The counts of requests for memory depend on how many mounts the machine has, so they differ from those of the third review.

**Address space.** The start asks for a few more bytes and nothing larger, and still never while the memory of a session is free for the library. So the full series was not repeated. A matched selection with the same
rules, 174 limits spread over [the same four series](#identity-and-evidence), gave:

| Series | Program | Mounted, all files right | Refused before a write | Refused after the recoveries | Aborted |
| --- | --- | ---: | ---: | ---: | ---: |
| 4 groups | Reviewed; corrected | 6; 5 | 1; 1 | 27; 28 | 6; 6 |
| 1 group | Reviewed; corrected | 29; 29 | 1; 1 | 2; 2 | 8; 8 |
| **One arena**, 4 groups | Reviewed; corrected | 20; 20 | 2; 2 | 18; 18 | 0; 0 |
| **One arena**, 1 group | Reviewed; corrected | 29; 29 | 6; 6 | 5; 5 | 0; 0 |

26 of the 28 aborts were the receive buffer of FUSE, and 2 a request of 41 bytes. No wrong byte, no partial start and no hang. The [mounted
test](../platform/linux/tests/format2_mount/recovery.rs) with its 36 limits runs in CI as before. The production blockers are unchanged.

**Decisions of the owner, 2026-12-27**

- **The time between the last look and the unmount is provisionally accepted for experimental use of format 2**, with mountpoints for this mount alone and directories that nobody changes during a start or an end.
  Changes of mounts at the same time stay unsupported. This [blocks production use](production-readiness.md#platform-boundaries). It does not cover the first look of F4j.
- No private version of fuser in this milestone. The child, its use of `/proc`, and connections that are cut and gone like an unmount stay as accepted before.
- Several children at once are accepted if they are safe and bounded, as shown here.
- **Approved: format 2 mounts may show `astrafs-RANDOM-GROUP` as their source** in `findmnt`, `mount` and `df`, instead of `astrafs`.

## fstests

These are the results of 2026-12-26, before owners, modes and times. [AFS-POSIX1](posix1.md#fstests) ran the same tests again.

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
machine with 4 processors and Linux 6.18. The order rotated, but gave each path
only [every second place](integrity1.md#order-of-the-runs). A trial creates a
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

### The reference v3

The registered [limits](format1.md#timed-limits) are ratios to version 3, whose engine is [no longer in the source](kcore1.md#kcore1c1-format-2-alone).
A comparison needs a build of the last revision that has it, `f8af307d37038dbf377583c4e2ee0487c0fe2b6a`:

```sh
git worktree add --detach DIR f8af307d37038dbf377583c4e2ee0487c0fe2b6a
(cd DIR && cargo build --release --locked -p astrafs-linux --bins)
ASTRAFS_V3_BIN=DIR/target/release/astrafs bash platform/linux/examples/matched/run.sh --v3 WORK 12
```

- **Without `--v3`** the script runs format 2, ext4 and XFS alone, and needs no old program.
- **With `--v3`** every call for v3 goes to `ASTRAFS_V3_BIN`, and no other call does. `ASTRAFS_BASE` still names an older build of format 2 and never v3.
- Before it writes anything, the script requires that the program is set and runs, lies in a checkout of exactly that revision without changes, is not the program
  under test, and makes an image with the incremental catalog. Each failure has its own message, and a command that fails confirms nothing, whatever it printed. `WORK/v3.txt` records the revision and the SHA-256.
- **`WORK` has to be an existing empty directory**, and `TRIALS` a number from 1 to 9999, or nothing for 6. Everything else is refused before a change, hidden files and dangling links in `WORK` too. Of two runs that start in one directory,
  one goes on: it holds a lock on `WORK` until it ends (`flock` of util-linux), because the `mkdir` of uutils in Ubuntu 26.04 can report success to both. So a second run needs a new directory. The rows are in `WORK` as before, and the images of the trials in `WORK/scratch`.
- During the runs, the pinned program has to recognize each v3 image as one, after its creation and before the mount that is measured, and the process that serves the mount has to be that program. Otherwise the script stops before it measures.
- It cannot prove that the program was built from the checkout that it lies in. The last test is what a build of the present source cannot pass, because it has no such format.
- The rows, the thresholds and the pairs of trials are as before. v3 lost its `v3@base` pair, since it no longer changes. The commands in [METAPERF1](metaperf1.md) and
  [INTEGRITY1](integrity1.md) need `--v3` to give all of their rows.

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
commit.

**These timings are older than [AFS-METAPERF1](metaperf1.md).** It repeated the profile before its changes, made the
checksum and the bitmap faster, and measured both builds in pairs.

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
- **A killed process can stay until the device answers.** The kernel closes its files, each close is a request, and that needs a free thread. The mount has no way to give up a read, while the older mount answered an interrupted
  read at once. `a_killed_reader_leaves_its_neighbors_alone` shows this much: with four reads held back and five threads, the process ends while all four still wait. With four threads
  it ends after the device has answered all four. Whether one answer is enough was not tested.

These are entries of the [work checklist](TODO.md). Owners, permissions, times and special files came with [AFS-POSIX1](posix1.md).
Kernel code and io_uring are out of scope. Migration is [cancelled](format1.md#o6-legacy-cutover).
