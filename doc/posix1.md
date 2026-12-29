# AFS-POSIX1 — Owners, modes, times and file types

Format 2 has had a place for owners, permissions, four times, a device number and a generation in each
[inode record](format1.md#inodes) from the start. Since this milestone the [opt-in mount](format2-mount.md)
stores them, shows them and changes them. The layout is the same, and the format stays **experimental and not
frozen**. The mount of the older formats has not changed.

- [Before and after](#before-and-after)
- [Who decides, and who supplies what](#who-decides-and-who-supplies-what)
- [Roots and older images](#roots-and-older-images)
- [Changes of attributes](#changes-of-attributes)
- [Times and set-ID bits of each operation](#times-and-set-id-bits-of-each-operation)
- [File types](#file-types)
- [Requirements and tests](#requirements-and-tests)
- [fstests](#fstests)
- [Costs](#costs)
- [Limits](#limits)
- [For the owner](#for-the-owner)

## Before and after

Base: `11d3a55`, the merge of PR #59. No commit came between it and this work. A
[small script](../tools/posix1_probe.py) does the same on the base, on this version and on ext4, as the superuser
and as an ordinary user who formats and mounts. Linux 6.18, `umask` 0022, mount options `rw,nosuid,nodev,noexec,noatime,default_permissions`.

| Case, ordinary user 1000:1000 | Base | Now | ext4 |
| --- | --- | --- | --- |
| Root of a new image | Stored `0755 0:0`, shown `0700 1000:1000` | `0755 1000:1000`, stored and shown | - |
| Create with umask 0022, 0027, 0077 | Always `0600`, directories `0700` | `0644`, `0640`, `0600`, directories `0755`, `0750`, `0700` | The same |
| Create with mode 0000 or 0777 | `0600` | `0000`, and `0755` with 0022 | The same |
| `chmod`, `fchmod`, `chown` to oneself | `ENOTSUP` | Done | The same |
| `chown` to somebody else | `EPERM` | `EPERM` | The same |
| `utimensat`: nanoseconds, epoch, -0.5 s, 2100 | `ENOTSUP` | Exact | The same |
| `ftruncate` to the same size | `mtime` stays | `mtime` moves | The same |
| `write`, `truncate`, `chown` on mode 6755 | `ENOTSUP` at the `chmod` | `0755` | The same |
| New inodes in a set-group-ID directory | `ENOTSUP` at the `chmod` | Its group, and the bit for directories | The same |
| `chmod` through another hard link, `fchmod` after unlink | `ENOTSUP` | Done | The same |
| `mkfifo`, `mknod` of a file, `bind` of a socket | `ENOTSUP` | Done | The same |
| `mknod` of a device | `EPERM` | `EPERM`. Done for the superuser, with minor 1,048,575 | The same |
| Birth time in `statx` | Not there | There | There |

Hard links, long and short symlinks and `d_type` worked before. The two remaining differences to ext4: an empty
directory has size 0 (4,096 there), and `chown(-1, -1)` leaves `ctime` ([below](#changes-of-attributes)).

## Who decides, and who supplies what

| Question | Who |
| --- | --- |
| Who may reach the mount at all | The kernel, by the real, effective and saved IDs of a process, and then fuser, by the user in each request: only the user who mounted. Others, also the superuser unless they mounted it, get `EACCES`. There is no `allow_other` |
| Whether an operation is allowed: traversal, mode bits, sticky directories, ownership | The kernel, from the attributes of the server (`default_permissions`). The server checks **no** permission |
| Owner of a new inode | The kernel sends the IDs of the caller with each request. The server never uses its own |
| Mode of a new inode | The kernel applies the umask, once. The server gets the result and does not ask for `FUSE_DONT_MASK`. It ignores the umask that comes along |
| Group of a new inode in a set-group-ID directory, and the bit of a new directory | The server ([`Creator`](../platform/linux/src/format2/attributes.rs)). The kernel leaves this to it |
| Which set-ID bits go after `write`, `truncate`, `chown` | The kernel. The server does not take `FUSE_HANDLE_KILLPRIV` or `_V2`, so the kernel sends the mode that is left: before a write in a request of its own, with a truncate or `chown` in the same request |
| Explicit times | The caller. `UTIME_NOW` is the clock of the server, once for each request |
| Change time, change counter, birth time, generation | The core. A request to set the change time is `EOPNOTSUPP` |

The core knows none of this. It takes numbers, a time and a list of fields.

**The generation of an inode** is the sequence of the transaction that made it. It stays through every change, link,
rename and recovery, and goes to the kernel with each entry instead of a constant. It is neither the change counter, which moves
with each change, nor the generation of an open handle, which exists in memory only. A number is never used
again, so number and generation together name one inode for good.

**A removed inode** goes on as long as a file is open: `fstat`, `fchmod`, `futimens` and `ftruncate` work, with 0 links.
After the last close its number is `ESTALE`. The mount remembers a removed directory, FIFO or socket for `fstat` only. It
never changes such a memory or writes it back, so a change of it is `ESTALE`, too.

## Roots and older images

`astrafs format --experimental-format2` gives the root of every group to the effective user and group of the caller, mode 0755.
The formatter of the core takes both IDs from its caller, so the same input still gives the same bytes. Golden images and vectors are as before.

**An image from before this change has roots of 0:0 with mode 0755.** The mount shows that now. It neither
takes such a root over nor says anything different. So an ordinary user can mount such an image and read it, and the first
change in the root is `EACCES`. Before this change the same mount allowed it, because it showed the root as the mounter's. Files that a
former version made for them have stored owner and modes 0600 and 0700, which were right all along.

The way that works, tested by `an_old_image_keeps_its_owner`:

```sh
sudo astrafs mount IMAGE ROOT --experimental-format2 &
sudo chown USER:GROUP ROOT
sudo fusermount3 -u ROOT
```

After that the image file must belong to the user again, if the superuser created it. **Without the superuser there is no supported
way.** The owner of an image file could be given a command that hands over the roots offline. This is
[left for a decision](#for-the-owner).

## Changes of attributes

[`AttributeUpdate`](../core/src/format2/attributes.rs) names the fields to change: permissions, user, group, access and
modification time. Two operations take one:

- `Namespace::set_attributes` for an inode of any type. It logs **one block** and takes no new one, at any height of the tree.
- `Files::truncate_with` for a new size with attributes. The **first** transaction has the new size and all attributes.
  If blocks remain to be freed, later ones free them. No moment has one without the other.

Everything is checked before anything changes: permission bits, nanoseconds, the inode, the size. A refusal changes nothing, and
earlier operations of the plan stay as they are. Type, links, contents, digests, blocks and generation are never touched.

The mount turns one `setattr` request into one transaction. One **system call** can be several requests. A `write` to a file with
set-ID bits is two: the mode goes first, then the bytes. A crash between them leaves the bits cleared and the file as it was.

| Request | Result |
| --- | --- |
| Values equal to the old ones | A change: `ctime` and the counter move |
| Both times `UTIME_OMIT` | Linux sends nothing |
| `chown(-1, -1)`: a request without any field | Nothing changes. ext4 moves `ctime` here. POSIX leaves it open |
| User or group 4,294,967,295 | `EINVAL`. Linux never sends it |
| Change time, backup time, BSD flags | `EOPNOTSUPP` |
| Any permission bit above 07777 or 10^9 nanoseconds in the core | `Attributes`, `EINVAL` |
| A full group | Works: no block is needed. Tested down to the last free block |

**Times** are signed 64-bit seconds and nanoseconds. All that `utimensat` can say is kept: the epoch, times before 1970 with a fraction, after 2038,
and going backwards. The conversions refuse with `EOVERFLOW` what does not fit, and never put the epoch or a wrapped value in its place.
At both ends of the seconds Linux itself sets the nanoseconds to 0 before the server sees them.

**The change counter** wraps from 2^64 - 1 to 0. It tells one state from the next and is no order over the whole range.

## Times and set-ID bits of each operation

Checked by `times_of_each_operation` on the mount, and with given times by `times_of_changes_to_contents` and the crash model in the simulator.
"All" at a new inode means access, modification, change and birth time, all equal. `+` means that the change counter of an inode moves,
which it does together with its `ctime`, once for each transaction.

| Operation | Inode | Parent | Set-ID bits | No-op |
| --- | --- | --- | --- | --- |
| Create, `mkdir`, `mknod`, `symlink` | All | `mtime`, `ctime` + | As asked for. Group and bit of a set-group-ID parent | - |
| `link` | `ctime` + | `mtime`, `ctime` + | Stay | - |
| `unlink`, `rmdir` | `ctime` + while it is open | `mtime`, `ctime` + | Stay | - |
| `rename` | `ctime` + | Both: `mtime`, `ctime` + | Stay | Two names of one inode: nothing |
| The replaced target of a `rename` | As `unlink` | As above | Stay | - |
| `write`, also a short one, and `msync` of a mapping | `mtime`, `ctime` + for each transaction that changes bytes | - | Cleared by Linux as above. Not by stores through a mapping | Length 0: nothing |
| Punching a hole | `mtime`, `ctime` + | - | Cleared by Linux | Nothing there to punch: nothing |
| `ftruncate`, `open` with `O_TRUNC` | `mtime`, `ctime` +, also with the same size | - | Cleared by Linux | - |
| `truncate(path)` | `mtime`, `ctime` + if the size changes | - | Cleared by Linux | The same size: nothing, but for size 0, below |
| `chmod`, `chown` | `ctime` + | - | `chown` clears them for a file | [Above](#changes-of-attributes) |
| `utimensat`, `futimens` | The given times, `ctime` + | - | Stay | Both omitted: nothing |
| `read`, `readdir`, `readlink` | Nothing. The mount is `noatime` | - | - | - |
| Reclaiming a long truncate or a removed file | `ctime` and `mtime` stay | - | - | - |

- `truncate(path, 0)` on an empty file moves the times. Linux sends the same request for it as for `O_TRUNC`, which has to move them.
- Birth time never changes.
- Errors are those of the [mount](format2-mount.md#errors). An operation that fails changes no time.

## File types

| Type | How | Notes |
| --- | --- | --- |
| Regular file | `open`, and `mknod` | `mknod` without a type is a file |
| FIFO, socket | `mknod`, `mkfifo`, `bind` | Empty fork and size 0. The bytes go through the kernel, not the image |
| Character and block device | `mknod` by the superuser | Only a record. The mount is `nodev`, so nobody can open it here. No test opens a real device |
| Symlink | `symlink` | Owner and times can change without following it. Linux offers no `chmod` of a symlink |

The core's `create` takes a [`NewInode`](../core/src/format2/namespace.rs), which has only valid kinds. Before, it made a regular file of
any kind but a directory, although nothing asked for one. `readdir`, unlink, replacement, reclamation and FSCK treat every
kind but files, directories and long symlinks as an inode without blocks, which was right.

A device number has 12 bits of major and 20 of minor, as in Linux. A larger one is refused before it is stored. If a **stored** one is
larger, only this inode fails, with `EIO`. The others in its leaf stay readable, and `astrafs check` reports
[`device_number`](format2-fsck.md). Through the mount such an inode cannot be removed, because Linux looks it up first. The core can remove it.

## Requirements and tests

The mounted tests are in [`format2_mount/attributes.rs`](../platform/linux/tests/format2_mount/attributes.rs) (M), the
simulator tests in [`format2_names/attributes.rs`](../platform/simulator/tests/format2_names/attributes.rs) (N),
[`format2_orphans/attributes.rs`](../platform/simulator/tests/format2_orphans/attributes.rs) (O) and
[`format2_crash`](format2-crash.md#attributes) (C), and the unit tests of the adapter in
[`attributes.rs`](../platform/linux/src/format2/attributes.rs) and [`running.rs`](../platform/linux/src/format2/running.rs) (U).
The mounted tests ran here as the superuser and as an ordinary user. CI does both too. Device nodes, files of others,
another group in a request and the remedy for older images need the superuser, and as an ordinary user these parts are skipped.

| Requirement | Test |
| --- | --- |
| Formatter, mount, a file at each root, unmount, kill and recovery, three times | M `a_new_image_belongs_to_its_maker` |
| Older images keep their owner, and the remedy | M `an_old_image_keeps_its_owner` |
| Umask 0022, 0027, 0077, modes 0000 and with execute bits, stored and shown | M `modes_of_new_inodes` |
| Set-group-ID directories | M `a_directory_with_a_group_of_its_own`, U `a_directory_hands_its_group_on` |
| Traversal, read-only files, open descriptors against new opens, another hard link, refused owners, exact errors, unchanged state | M `permissions_decide` |
| A refusal by the owner-only mount although the mode allows it, and a file handed to another owner | M `nobody_else_reaches_the_mount`, superuser only |
| The owner comes from the request and not from the server | M `the_request_names_the_owner`: another group, superuser only. Another user cannot get to the server, so U `a_directory_hands_its_group_on` |
| Set-ID bits after write, truncate and `chown` | M `set_id_bits_go_with_changes` |
| Stored against shown: every field, with a decoder that has no code of the core, after a checkpoint, a kill and a remount | [`raw.rs`](../platform/linux/tests/format2_mount/raw.rs), used by most of M |
| Nanoseconds, `NOW`, `OMIT`, epoch, before 1970, after 2038, backwards, both ends | M `times_as_they_were_given`, N `every_time_of_the_record`, U `times_keep_every_nanosecond` |
| The table of times | M `times_of_each_operation`, O `times_of_changes_to_contents` |
| Equal values, empty updates, the end of the counter | N `an_equal_value_is_a_change_and_an_empty_update_is_not`, `the_change_counter_wraps` |
| One block for a change, at heights 2, 4 and 8, counted in the commit | N `an_attribute_change_logs_one_block` |
| A full group, without a data block | O `a_full_group_changes_attributes` |
| Refusal before any change, and the plan goes on | N `a_refusal_changes_nothing_and_keeps_the_plan`, U `a_wish_is_whole_or_an_error` |
| Size and attributes together, also in a long truncate | O `a_size_and_attributes_are_one_change` |
| Failing reads, writes and flushes: no write before a refusal, one of two states after | N `a_failing_device`, O `a_combined_request_on_a_failing_device`, M `a_failed_commit_of_attributes` |
| A healthy group beside a damaged one | M `a_damaged_group_and_a_healthy_one` |
| Generation through changes, links, names and recovery, and to the kernel | N `the_generation_stays`, U `an_entry_has_the_generation_of_its_inode` |
| Open files without a name, removed inodes | M `a_file_without_a_name`, O `an_inode_without_a_name`, U `a_removed_inode_cannot_change` |
| FIFO, socket, devices: use, type, `d_type`, numbers at the limits | M `special_files`, U `device_numbers_keep_every_bit` |
| Budgets of special files | N `special_files_cost_what_a_file_costs` |
| A bad stored device number, its neighbours and FSCK | N `a_bad_device_number_is_the_problem_of_one_inode`, U `a_bad_device_number_fails_one_inode` |
| Symlinks: targets, loops, own attributes, replacement | M `symlinks_have_attributes_of_their_own` |
| Names that differ in case only | M `case_matters` |
| Equal and new sizes, partial writes, `msync`, a file across 4 GiB, with digests | M `contents_and_attributes_together`, in all modes |
| Crashes between commit, checkpoint and recovery | C, all modes |
| Kills and power cuts below the mount | M `kills_between_changes`, seeds 1300 to 1302, `power_cuts_between_changes`, seeds 1400 to 1402 |

### Crashes

The [crash matrix](format2-crash.md#attributes) has four new cases for each mode, with all subsets of the unflushed writes at 1,013 of 1,114 barriers and samples at
the others (seeds `0x2c600013` to `0x2c600016`). Random histories with attributes made 104,524 transactions and 11,970 crashes in three modes. The state
after each recovery is compared with a model that shares no code with the core. It was always the one before or the one after, with everything that had been acknowledged.
The fuzz targets ran as in CI, 4,096 inputs each, and `format2_crash` with 2,048 inputs for each of the seeds 13, 116, 117 and 118.

### Do the tests notice?

On an unchanged copy of the base the mounted tests of this milestone fail: 17 of 17 that existed when this was tried. The tests of the
damaged group and of the owner in the request came later and did not run there. Many of them end at the first call that the base refuses, so this alone says little about the rest of
each test. Broken copies of the new code say more. The control, an unbroken copy, passes all.

| Broken on purpose | Noticed by |
| --- | --- |
| A new group is dropped | 3 mounted tests, all crash runs, 4 simulator tests |
| A new access time is dropped | 8 mounted tests, all crash runs, 5 simulator tests |
| The change time is not set | 5 mounted tests, all crash runs, 9 simulator tests |
| New files belong to the group ID as a user, or to the user of the server | **Only the unit test.** On a mount both users are the same |
| New files belong to the group of the server | The unit test, 1 mounted test |
| No group from a set-group-ID directory | The unit test, 1 mounted test |
| Nanoseconds cut to microseconds, on the way in or out | The unit test, 8 and 13 mounted tests |
| The size is committed and the attributes are lost | 2 mounted tests |
| The size changes before the attributes are refused | 1 simulator test |
| Attributes are left out of a truncate in the core | 2 mounted tests, most crash runs, 2 simulator tests |
| FIFOs are stored as sockets | 4 mounted tests, most crash runs, 2 simulator tests |
| Major and minor number swapped in the record | 1 unit, 1 mounted, 1 simulator test, the crash runs with devices |
| Minor number cut to 8 bits | 1 unit, 1 mounted test |
| A constant generation for the kernel | Only the unit test. The mounted tests ask for no file handles, where it would show |

One of them led to a change of the tests: the owner of the server went unnoticed on a mount, so `the_request_names_the_owner` came for the group. For the user, `fuser` refuses
every other one before the server sees it.

One more came from the older tests. Two of them mount images that the core or the simulator made, with files of 0:0. As the superuser they passed. As an ordinary user they
got `EACCES`, because stored owners count now. The images belong to the user of the test since then.

## fstests

The 801 generic tests of the group `auto`, on 2026-12-29, with the revision, [harness](fstests1.md#harness-design), options and images of the
[format 2 run](format2-mount.md#fstests): fstests `71641219a506ac62bfa231592394265ca812670e`, one process as the superuser, images of 8 GiB, four tests at a time, two alone, 900 s each,
Linux 6.18.44. The 113 cases labeled POSIX1 ran first and on their own. The full run gave the same outcome for each of them. **[Results](posix1-fstests.csv), one row for each test.**

| | Pass | Fail | Timeout | Not run |
| --- | ---: | ---: | ---: | ---: |
| [Version 3](fstests1.csv), 2026-12-18 | 80 | 57 | 4 | 660 |
| [Format 2](format2-fstests.csv), 2026-12-26 | 98 | 50 | 6 | 647 |
| **Format 2 with POSIX1** | **137** | **34** | **6** | **624** |

- **All 98 former passes pass again.** No test does worse than on format 2 before.
- After each of the 801 tests both images were clean for the check, the server had ended well and the unmount worked. No server crashed.
- Against version 3, 79 of 80 passes stay. generic/750 passed there and takes longer than 900 s on format 2, as before POSIX1.

### Transitions

| Before | Now | Tests | Which, generic/ |
| --- | --- | ---: | --- |
| Failed | Pass | 34 | 002, 005, 023, 024, 035, 084, 089, 091, 109, 123, 131, 169, 221, 236, 245, 257, 258, 263, 309, 310, 363, 478, 504, 532, 571, 585, 616, 617, 634, 637, 755, 759, 760, 799 |
| Not run | Pass | 5 | 128, 378, 401, 423, 528 |
| Not run | Fail | 18 | 087, 088, 125, 126, 184, 193, 294, 306, 314, 317, 355, 434, 564, 597, 598, 680, 684, 696 |
| Failed | Fail | 16 | 025, 078, 080, 120, 141, 192, 215, 394, 426, 446, 452, 467, 477, 732, 756, 777 |
| Timeout | Timeout | 6 | 069, 074, 551, 694, 701, 750 |

So 23 more tests run than before, and 5 of these pass. Every change is in a test with the label POSIX1. The labels were only a guess, as the 113 tests show:

| Label POSIX1 before | Tests | Now |
| --- | ---: | --- |
| Failed | 43 | 34 pass, 6 fail at a restriction of the mount, 3 at another missing operation |
| Failed when `touch` set times, part of the 43 | 34 | 31 pass, 3 fail later |
| Not run | 70 | 5 pass, 18 fail, 47 do not run |

### What fails now

| Cause | Tests | |
| --- | ---: | --- |
| Restrictions of the mount, kept on purpose | 21 | Another user is needed (`allow_other`), a program or executable mapping on the mount (`noexec`), a device node (`nodev`) or access times on reads (`noatime`) |
| File handles after a remount | 5 | 426, 467, 477, 756, 777. `open_by_handle_at` gives `ESTALE`. As before |
| Read-only mount | 3 | 294, 306, 452. The helper refuses the option `ro` |
| Exchange and other flags of `renameat2` | 2 | 025, 078 |
| A second mount of the same image | 1 | 732 |
| Fail on ext4 too | 2 | 394, 564 |
| Timeout | 6 | Slow synchronous writes. The same six as before |

Of the 47 cases with the label that still do not run, 11 need inode flags, 10 are refused by fstests for any FUSE filesystem, 10 need extended attributes, ACLs or quotas, 13 other operations
that the mount lacks, 2 a tool of the environment and 1 access times on reads. 577 other cases do not run for the reasons in the CSV, which did not change.

**Limits.** The ext4 column is the one from the format 2 run. ext4 did not run again. Tests and builds ran beside most of the run, so its durations say nothing. New rules in
[the summarizer](../platform/linux/fstests/summarize.py) name the restrictions of the mount as such. They change the class and not the outcome.

```sh
# Built and set up as in doc/fstests1.md, with both format 2 programs of this change.
h=platform/linux/fstests
bash $h/run.sh run format2 4 parallel.txt; bash $h/run.sh serial format2 serial.txt
python3 -I $h/summarize.py merge $FSTESTS_WORK/format2/results.csv ext4.csv $FSTESTS_WORK/format2 doc/posix1-fstests.csv
python3 -I $h/summarize.py compare doc/format2-fstests.csv doc/posix1-fstests.csv
```

## Costs

[`tools/posix1_costs.py`](../tools/posix1_costs.py), 200 calls each on a new image of 1 GiB, integrity off, device calls of the server for one call. Checkpoints in the
background are part of it, so the numbers are not whole.

| Call | Base: writes, flushes | Now |
| --- | ---: | ---: |
| Create | 5.24, 1.03 | 5.24, 1.03 |
| Overwrite of 4 KiB | 5.12, 2.03 | 5.12, 2.03 |
| `rename` | 4.49, 1.01 | 4.48, 1.01 |
| `ftruncate`, shorter and longer in turn | 2.08, 1.01 | 2.10, 1.01 |
| `ftruncate` past the end | 2.02, 1.01 | 2.02, 1.01 |
| `unlink` | 4.33, 1.01 | 4.33, 1.01 |
| `chmod`, `chown`, `utimensat` | Refused | **2.02 to 2.08, 1.01** |
| `mkfifo` | Refused | 5.25, 1.03 |

A change of attributes is one descriptor, one image and one flush. All of these calls read from the cache, at most 0.07 blocks a call. The budgets are as
before: 1 image for attributes, 54 for a create of any kind, 56 and a data block for a long symlink, 98 for a write and 195 for a step of a truncate.

Times on the same machine, 1,500 calls a run, medians in microseconds. Six runs of each build in the order base, new, new, base, with nothing beside
them. The image was a file on a virtual disk, so these say what changed, and not how fast a device is.

| Call | Base: median of the runs (range) | Now |
| --- | ---: | ---: |
| Create | 1,171 (1,114–1,240) | 1,090 (1,011–1,147) |
| Overwrite of 4 KiB | 764 (659–850) | 669 (612–891) |
| `rename` | 1,364 (1,236–1,563) | 1,219 (1,149–1,371) |
| `ftruncate`, shorter and longer in turn | 435 (394–533) | 409 (398–468) |
| `ftruncate` past the end | 422 (404–583) | 417 (382–444) |
| `unlink` | 934 (842–1,084) | 857 (817–904) |
| `chmod`, `fchmod` | Refused | 597 (575–690), 410 (372–466) |
| `chown` | Refused | 681 (631–751) |
| `utimensat` | Refused | 605 (590–646) |
| `mkfifo` | Refused | 893 (847–968) |

Nothing got slower. The lower medians are no gain to rely on: the ranges overlap and the calls do the same I/O.

- **Memory:** the server peaks at 8,876 to 8,940 KiB in these runs, against 8,808 to 8,816 KiB before.
- **Stack** of the core in the simulator's measurement, Rust 1.101: file operations 14,112 to 14,166 bytes, 14,058 to 14,112 before. Orphans and FSCK are the
  same, 14,544 to 14,598 and 13,869 to 13,878, and names stay at 15 KiB.
- **The stack test measured too coarsely.** It took the difference of two whole KiB, so 13.8 KiB came out as 13 or 14, depending on the machine. The first CI run of
  this milestone failed that way, and the unchanged base does the same if the thread starts 128 bytes lower. It counts bytes now, and the
  [ceilings](../platform/simulator/tests/format2/stack.rs) are closer than the former ones.
- The [20 KiB against 16 KiB `fdatasync` question](format2-crash.md#deterministic-limits) is as open as before. Nothing here was done to improve it.

## Limits

- **One user.** Only the mounting user reaches a mount. So no permission decision between two users could be tested on a mount, sticky directories among them. The attributes that the kernel
  decides from are tested, and that new files get the owner of the request, by a unit test for the user and on a mount for the group.
  A mount for several users would need its own review.
- The kernel decides from attributes that it may have cached, as with every `default_permissions` mount. Nothing but this mount changes them.
- The checks ran on Linux 6.18. Which requests a system call becomes depends on the kernel. Birth time needs `FUSE_STATX`, Linux 6.6 or later.
- An unlinked FIFO or socket that only the kernel holds shows its last attributes, and changing them is `ESTALE`.
- `atime` never moves by itself. The mount is `noatime`.
- Xattrs, ACLs, quotas, inode flags (`chattr`), exchange rename and `O_TMPFILE` are not here.
- Power cuts were simulated below the file system. No physical device was involved.
- An `fdatasync` that has to write 20 KiB instead of 16 is [as before](format2-crash.md#deterministic-limits), and nothing here tried to save the inode's block.

## For the owner

Nothing here freezes the format. What a later review could look at:

- **Evidence.** The layout of the record did not change, and every field but project ID, flags and the attribute fork is now written, read back by a decoder of its own,
  shown and crashed.
- **Older images.** Is the superuser's `chown` enough for roots of 0:0, or should there be an offline command for the owner of the image file? Images are experimental, so
  formatting again is a third way.
- **A bad device number** cannot be removed through the mount. Only damage or another program can make one.
- **`chown(-1, -1)`** changes nothing here and `ctime` on ext4. Both follow POSIX.
- **`truncate(path, 0)`** on an empty file moves the times, because Linux does not say which call it was.
