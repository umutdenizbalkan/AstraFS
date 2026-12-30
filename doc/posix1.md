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

**A removed inode that is open** goes on, a file and a directory alike: `fstat`, `fchmod`, `futimens` and for files `ftruncate` work, with 0 links. The change is stored, like any other.
**After the last close** there is only a memory of its last attributes, for a kernel that still asks for them. It answers `fstat` and nothing else. It is never changed or written back, so a
change is `ESTALE`. FIFOs and sockets are never open at the server, so for them this begins with the removal.

## Roots and older images

`astrafs format --experimental-format2` gives the root of every group to the effective user and group of the caller, mode 0755.
The formatter of the core takes both IDs from its caller, so the same input still gives the same bytes. Golden images and vectors are as before.

**An image from before this change has roots of 0:0 with mode 0755.** The mount shows that now. It neither
takes such a root over nor says anything different. So an ordinary user can mount such an image and read it, and the first
change in the root is `EACCES`. Before this change the same mount allowed it, because it showed the root as the mounter's. Files that a
former version made for them have stored owner and modes 0600 and 0700, which were right all along.

**Decided on 2026-12-29: the superuser may hand over the root of one selected group, once, on an experimental image that they trust.** Nothing else:
no recursive change, no takeover at a mount, no mapping of owners and no offline command. Without the superuser an old image stays readable only, or is
formatted again.

There is no short command for this. **`astrafs mount … &` and then `chown ROOT` is wrong:** the mount can come late or not at all, and then `chown`
changes the directory of the host. Neither a pause nor `mountpoint` helps, because they do not say whose mount it is. The steps, all by the superuser:

1. **A mount namespace of its own**, with private propagation (`unshare --mount --propagation private`). Everything below runs there. So nobody
   else can mount something at the directory in between.
2. **An empty directory that belongs to the superuser**, and not the one of the user: whoever mounts has to own it. Nothing is mounted there. Open
   it and keep it open. It shows later which mount is below.
3. **Start the server** for the one group: `astrafs mount IMAGE DIRECTORY --group N --experimental-format2`. Keep its process.
4. **Wait for the mount, not for a time.** Open the directory again and compare the number of its mount (`mnt_id` in `/proc/self/fdinfo/FD`) with that of step 2.
   While it is the same, close it and look again. If the server has ended, stop.
5. **Wait for the admission.** Ask the *new* open directory for its attributes. The server answers this only after the [admission of all
   groups](format2-mount.md#start-of-the-groups), and an error means that there was none.
6. **Verify, on this descriptor.** `/proc/self/mountinfo` has exactly one line for the directory, and it has the `mnt_id` and the device of the descriptor. The root of that
   mount is `/`, its type `fuse` and its source `astrafs-RANDOM-N`, with the number of the group. The descriptor is a directory with inode number 1 and owner 0:0. The server still runs.
7. **`fchown` this descriptor.** Not the path. If the server ends now, the call fails and cannot reach the directory below.
8. **Close it. Open the directory once more**, compare the `mnt_id` with that of step 6, close it, and run `fusermount3 -u DIRECTORY`. Wait until the server has ended with 0.

**If any step fails or is in doubt, stop.** Change nothing and unmount nothing that is not known to be this mount. The namespace goes with its last process, and
its mounts with it. The image file has to be readable and writable for the user afterwards. This procedure does not change its owner.

These steps are code in [`handover.rs`](../platform/linux/tests/format2_mount/handover.rs), which runs them on one image from the first refusal to the first new file:

| Who | What | Result |
| --- | --- | --- |
| Superuser | Makes the image with two groups and roots of 0:0, and files of 0:0 and of the user in both | |
| User 65534 | Mounts group 1, reads its file, creates one, takes the root, unmounts | The root shows 0:0. The last two are `EACCES` and `EPERM`. The records are as before |
| Superuser | The procedure with a server that fails, with another file system at the directory, and with group 2 in place of 1 | It stops each time. Directories, image records and the other file system are as before |
| Superuser | The procedure with a server that begins only after 100 looks | The owner of the root changes, with its `ctime` and counter. No other record and no directory of the host |
| User 65534 | Mounts, creates a file and a directory, unmounts | Done. Old files have their numbers, owners, modes and data, and group 2 is as before |

The roots of 0:0 come from today's formatter, which gives the same bytes as the former one for the same input. `nobody` is the user because it exists everywhere. The superuser runs the procedure in a
process of its own, and every step of the user runs in processes with that user's IDs.

## Changes of attributes

[`AttributeUpdate`](../core/src/format2/attributes.rs) names the fields to change: permissions, user, group, access and
modification time. Two operations take one:

- `Namespace::set_attributes` for an inode of any type. It logs **one block** and takes no new one, at any height of the tree.
- `Files::truncate_with` for a new size with attributes. The **first** transaction has the new size and all attributes.
  If blocks remain to be freed, later ones free them. No moment has one without the other.

Everything is checked before anything changes: permission bits, nanoseconds, the inode, the size. A refusal changes nothing, and
earlier operations of the plan stay as they are. Type, links, contents, digests, blocks and generation are never touched.

**A record that contradicts itself is refused**, by the same rules as in the operations on files and names: links and blocks of a directory without entries, and blocks of a file
or symlink against its mapping, as far as the record alone tells. An open directory without a name has 0 links, which is right for it. If the committed record is
wrong, the group takes no more changes, nothing has been written and the evidence stays. If only the plan made it wrong, the call fails and the earlier work of the plan stays. A bad device
number is none of these rules: it stays the problem of [its inode](#file-types).

The mount turns one `setattr` request into one transaction. One **system call** can be several requests. A `write` to a file with
set-ID bits is two: the mode goes first, then the bytes. A crash between them leaves the bits cleared and the file as it was.

**The reply is made before the commit**, from the record that the plan stores, and goes out only after the commit has succeeded. Nothing is read in between. So no change that is durable
gets an error because a read for its reply has failed. This holds for every reply with attributes: create, `mkdir`, `mknod`, `symlink`, `link` and `setattr`. The reply of an attempt that did not commit is
dropped with it.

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
which it does together with its `ctime`, once for each **operation** of the core that changes the inode. A create and a change of attributes in one plan are one transaction and two steps of the counter. The mount
puts one request into one transaction, but a long `write` can take several, and the counter moves in each.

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
- Errors are those of the [mount](format2-mount.md#errors). What an error says about the times:
  - **Refused before the first write**, also after a failed read: nothing has changed, and no time.
  - **Failed at a write or flush of the commit: uncertain.** The group has stopped. The next recovery finds the state before or the whole new one, with its times. Never a mixture.
  - **A system call of several requests** can fail after an earlier one was durable. A `write` that finds no space can have cleared set-ID bits, with a new `ctime`. A long `write` can have written a part.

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
[`attributes.rs`](../platform/linux/src/format2/attributes.rs) and [`running.rs`](../platform/linux/src/format2/running.rs) (U) and
[`replies.rs`](../platform/linux/src/format2/engine/replies.rs) (R).
The mounted tests ran here as the superuser and as an ordinary user. CI does both too. Device nodes, files of others,
another group in a request and the transfer of an older root need the superuser, and as an ordinary user these parts are skipped.

| Requirement | Test |
| --- | --- |
| Formatter, mount, a file at each root, unmount, kill and recovery, three times | M `a_new_image_belongs_to_its_maker` |
| Older images keep their owner, and the one-time transfer | M `an_old_image_keeps_its_owner`, [H](../platform/linux/tests/format2_mount/handover.rs) `an_old_root_changes_hands_once`, superuser only |
| The reply to a change: no call after its last write or flush, equal to a later `getattr` and to the independently decoded record after recovery | R `a_durable_change_has_its_reply`, `every_reply_is_the_newest_state` |
| Every call of a request fails once: `EIO`, nothing after it, one of two states | R `a_request_that_fails_has_no_reply`, in all modes |
| Records that contradict themselves, committed at home or pinned, in the plan, and with failing reads | [D](../platform/simulator/tests/format2_orphans/records.rs) `a_committed_contradiction_is_not_edited`, `a_contradiction_of_the_plan_ends_only_the_call`, `a_failed_read_decides_nothing`, `sound_inodes_change_with_one_block` |
| The first reference to a new file: without a read, only for a name at the end of the plan, and every number of 60 plans held against the committed trees | [O](../platform/simulator/tests/format2_orphans/firsts.rs) `a_plan_can_remove_what_it_has_made`, `every_number_of_a_plan` |
| Plans of another group, volume, admission or copy, that have not committed, or are older than the newest transaction | O `a_plan_is_for_one_group_of_one_volume`, `a_plan_that_has_not_committed_opens_nothing`, `a_later_commit_ends_the_offer`, `a_failed_commit_opens_nothing`, `a_copy_of_the_image_does_not_take_over_an_entry` |
| A new record has the generation of its plan, or gets no handle. An older inode in the same leaf is not new | O `the_record_of_a_new_file_has_the_generation_of_its_plan`, `an_older_inode_does_not_become_new` |
| A full table, several references, both orders of closing, a checkpoint in the middle | O `the_last_place_of_the_table`, `a_second_answer_is_a_second_reference`, `an_attempt_that_needs_a_checkpoint_leaves_nothing` |
| Several operations in one plan | N `the_counter_counts_operations` |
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

The correction pass of 2026-12-29 has its own copies. They ran with the unit tests of the adapter and the simulator tests of names and orphans. The control passes.

| Broken on purpose | Noticed by |
| --- | --- |
| The reply is read after the commit | R `a_durable_change_has_its_reply` |
| The reply of `setattr`, a truncate or `link` is the record from before | 13, 6 and 2 tests, in each case both of `a_durable_change_has_its_reply` and `every_reply_is_the_newest_state` in R |
| **A retry after a failure answers with the first attempt**, with attributes alone and with a size | `a_failing_device`, `a_combined_request_on_a_failing_device`. No other test sees it |
| `ctime` is one second off, with attributes alone and with a size | 11 and 3 tests, among them the same two |
| A combined truncate counts its blocks wrong | 5 tests, among them `a_combined_request_on_a_failing_device` |
| No check of the record, or none for directories | 3 tests in D |
| The rule for live directories also holds for open ones without a name | 3 tests |
| Damage of the plan counts as committed, or committed damage as the plan's | 1 and 2 tests in D |
| A new file is opened with an older record | A test that the second pass has replaced, with the interface |
| Second pass: `open_new` ignores the link count, whether the inode is still there, the commit, later commits, the admission, the group of the number, the generation of an entry, or a full table, asks for any inode of a staged leaf, or counts twice | 10 of 10 by O |
| Third pass: `open_new` does not compare the generation of the new record | O `the_record_of_a_new_file_has_the_generation_of_its_plan` |

One more came from the older tests. Two of them mount images that the core or the simulator made, with files of 0:0. As the superuser they passed. As an ordinary user they
got `EACCES`, because stored owners count now. The images belong to the user of the test since then.

### What the correction pass found

At `8726f9a`, on an image at rest that was mounted again without a cache:

- **The reply was read after the commit.** `chmod` made 9 reads, 2 writes and 1 flush, and *then* 2 more reads, the first of them of the anchor. With that one read failing, the caller got `EIO`, and recovery
  found the new mode. The same happened with explicit times, with a size and attributes together, by handle and by path, and in create, `mkdir`, `mknod`, `symlink` and `link`. Now it is 9 reads, 2 writes,
  1 flush and nothing after it. This path came with the first format 2 mount and not with this milestone, except for `setattr` and `mknod`.
- **Records that contradict themselves were stored again** with a good checksum: a directory without entries and with 3 links, the root among them, and a file without a mapping and with 1 block. All 156 combinations of damage, place and change
  went through. Now all are refused before the first write.
- **Two tests took `ctime` and block counts from the result that they judged.** They now expect states that a model with the injected clock made before the failure. In each mode the 40 runs with attributes end as: 4 first
  attempts, 12 retries, 12 refusals, 12 unresolved, of which recovery finds the old state 10 times and the new one twice. With a size it is 4, 16, 16 and 16, 14 old and 2 new.

### What the second pass found

At `f1033d9`. The tests that show it ran on the unchanged code and are in the history of the branch, right before the correction.

**A record is no proof of a new file.** `Opens::open_new` of the core took the record that `create` had returned, and compared its generation, its links and the table with the writer. Two real records passed:

| | Before | Now |
| --- | --- | --- |
| A plan creates a file and removes its name again, then commits. The inode is gone | A handle, and one entry in the table, for nothing | Refused, no entry |
| Group or volume A holds inode 2 of generation 2 once and is at transaction 3. B has made its inode 2 in transaction 3 | A's count goes from 1 to 2. The handle has generation 3, so `get` finds nothing and `close` gives nothing back. A's own close is not the last one, and the unlinked inode is never reclaimed | Refused, the count stays 1. A's close is the last one, the inode goes and its place is used again |

This is a flaw of the public interface of the core. **The mount could not get there:** it makes one file in a plan, opens it with its own record under the same lock, and has a writer and a table for each group.

- **The committed plan is the proof now.** `open_new(writer, plan, id)` wants the plan itself. Its stamp names volume, group and admission, its commit has to have succeeded, and nothing else may have committed since. Whether the inode is
  still there and has a name comes from the *images of the plan*. A new record is always in one of them, a leaf that leaves the tree is dropped from them, and they do not change after the commit. So this is the final
  state, in memory, and at most a look at the images of one transaction.
- **Not chosen:** a token from `create`. It knows nothing of what the plan does later. One that ends with each later change of the plan would also refuse a file that was only renamed.
- **`can_open_new` asks the same before the commit.** The mount does that in the plan, after its check for a free handle. So a full table refuses while nothing has been written. The reference begins after the commit and
  before the plan ends, so an attempt that fails or needs a checkpoint has none to give back.
- No entry counts a reference of another generation, whoever asks. Two copies of one image are still [the same group](format2-fix3.md) to the core. There this rule is all that helps.
- **Costs:** the same device calls, images and flushes. Nothing more is kept in memory.

**A mixed record passed as the old one.** The test that lets each call of a request fail compared an inode without a name by mode, size and links only. A record with only its UID changed passed, as did 6 of 18 other mixtures. No such record was ever seen
on an image. Both states are complete now: the old one is decoded right before the request, with its `ctime` and counter, and the new one follows from that and the request. The `ctime` of a new state has to lie within the time of the
request itself. All 19 mixtures are refused, and the runs end as before: for this case 12 old and 1 new in each mode.

### What the third pass found

At `8531cc1`, in the core interface only. The public staging calls take an inode leaf in which the record of a new file has an older generation than its plan, since a leaf has older inodes too. `commit` stores it. `open_new` looked at the
links and gave a handle with the generation of the *plan*. In each of the three modes that was 4 for a stored 3, and the first read by it found nothing (`NotFound`). No operation of AstraFS stages such a record, so the mount
could not get there.

`can_open_new` now also wants the generation of the plan in the record, and `open_new` asks it. Both refuse with `NotFound`, without a device call, a change of the table or a stop of the group. The record is not corrected, and the
decoder takes what it took. The [regression](../platform/simulator/tests/format2_orphans/firsts.rs) fails at `8531cc1` and without the comparison, and the same leaf with the right generation opens, reads and closes.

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
| Restrictions of the mount, kept on purpose | 21 | [One by one](#the-21-restrictions) |
| Files opened by handle after the kernel has dropped the inode | 5 | 426, 467, 756 within one mount, 477 and 777 after a remount. [`ESTALE`](#handles). As before |
| Read-only mount | 3 | 294, 306, 452. The helper refuses the option `ro` |
| Exchange and other flags of `renameat2` | 2 | 025, 078 |
| A second mount of the same image | 1 | 732 |
| Fail on ext4 too | 2 | 394, 564 |
| Timeout | 6 | Slow synchronous writes. The same six as before |

Of the 47 cases with the label that still do not run, 11 need inode flags, 10 are refused by fstests for any FUSE filesystem, 10 need extended attributes, ACLs or quotas, 13 other operations
that the mount lacks, 2 a tool of the environment and 1 access times on reads. 577 other cases do not run for the reasons in the CSV, which did not change.

#### The 21 restrictions

An output like `Permission denied`, `returns -1` or `delta1` does not say why. So each case was read, and **ran again on 2026-12-29** with the code of the correction pass, with its output kept, together with the
five handle cases and 003. All 27 had the outcome of the full run. Controls ran on ext4 in the same place:

| Needs | Tests, generic/ | Why it is this restriction |
| --- | --- | --- |
| An executable mapping (`noexec`) | 080, 141, 215, 446 | `xfs_io mmap` asks for `PROT_EXEC`. **ext4 with `noexec` gives the same output** |
| To run a program from the mount (`noexec`) | 120 | The same output on ext4 with `noexec`. The access times that it is about would come next |
| To open a device node (`nodev`) | 184, 434 | The same output on ext4 with `nodev` |
| Access times that move with a read (`noatime`) | 192 | `delta1` is the access time after a read less the one before. fstests refuses this test itself if it sees `noatime`, as on ext4. It cannot see fixed options |
| Another user, through `su` to `fsgqa` | 125, 193, 314, 355, 597, 598, 680, 684 | The step that fails runs as `fsgqa`. In 597 all three lines with an error come from that user, and in 598 all six |
| Another effective user in the program | 087, 088, 126 | They print only `FAIL` or `-1`. `strace` shows `EACCES` right after `setresuid` to 99, 12 and 500 |
| Another user through a user namespace | 317 | `touch` runs as the mapped `fsgqa` |
| Another group | 696 | Creates as group 10000. Its second part needs the mount option `noacl`, which the helper refuses |

- The 13 cases with another user or group, 120 and 192 **pass on ordinary ext4** in the same directories, so the harness is not what refuses.
- **This is the first obstacle of each test.** Whether it would pass without the restriction is not known.
- 003 does not run: the helper refuses `relatime`, and the mount is always `noatime`.
- No case is left provisional. [The summarizer](../platform/linux/fstests/summarize.py) has the reviewed cases by name with the output that each review is for. **Any other failure with such
  an output is `provisional`**, checked by [a test](../platform/linux/fstests/test_summarize.py). In the CSV **only the evidence** of these 26 of 801 rows is new. Class, milestone and all
  outcomes, durations and the other 775 rows are those of the full run.

#### Handles

`open_by_handle_at` gives `ESTALE` in all five, but not for one reason. What `open_by_handle` of fstests did on one image:

| Step | Result |
| --- | --- |
| Handles taken and opened, same mount, nothing dropped | Opens all |
| The same after `echo 3 > /proc/sys/vm/drop_caches`, **without a remount** | `ESTALE` |
| Handles stored, then a remount, nothing dropped by hand | `ESTALE` |
| The same after the remount, but each file is looked up by its name first | **Opens all** |

So the cause is always that the kernel has no inode in memory and the server offers no way to ask for one. A remount is one way to get there. The numbers and generations in the handles stay valid.
426, 467 and 756 drop the caches and never remount. 477 and 777 remount, and drop the caches as well. Handles that last need [a design of their own](TODO.md).

**Limits.** The ext4 column of the CSV is the one from the format 2 run of 2026-12-26 and did not run again, but for the controls above. The 801 cases ran once, before the correction pass.
Tests and builds ran beside most of that run, so its durations say nothing.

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
| `ftruncate`, alternating sparse resize | 2.02, 1.01 | 2.02, 1.01 |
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
| `ftruncate`, alternating sparse resize | 422 (404–583) | 417 (382–444) |
| `unlink` | 934 (842–1,084) | 857 (817–904) |
| `chmod`, `fchmod` | Refused | 597 (575–690), 410 (372–466) |
| `chown` | Refused | 681 (631–751) |
| `utimensat` | Refused | 605 (590–646) |
| `mkfifo` | Refused | 893 (847–968) |

**The two rows of `ftruncate`** are no workloads that grow. The first one begins with the size that the file has. Then it shrinks to 32 and grows to 64 blocks in turn: 99 calls grow and 100 shrink of 200, 749 and
750 of 1,500. The second one was called "past the end". It begins at 32 blocks, grows to 100, and then goes to 150 and back in a hole: 101 grow and 99 shrink of 200, 751 and 749 of 1,500. A workload that only grows was not measured.

**After the correction pass** the device calls were counted again, with the same results within 0.06 for each row. The replies need no more writes, flushes or images. They save reads if the cache has not got the blocks. The times and the
memory of the server are those of `8726f9a` and were not measured again.

Nothing got slower. The lower medians are no gain to rely on: the ranges overlap and the calls do the same I/O.

- **Memory:** the server peaks at 8,876 to 8,940 KiB in these runs, against 8,808 to 8,816 KiB before.
- **Stack** of the core in the simulator's measurement, Rust 1.101: file operations 14,112 to 14,166 bytes, 14,058 to 14,112 before. Orphans and FSCK are the
  same, 14,544 to 14,598 and 13,869 to 13,878, and names stay at 15 KiB. The correction pass left these numbers and the ceilings as they were: the record goes to the caller through a reference and not
  through each frame.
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
- `link`, `rename` and `unlink` of a file check directories, and not whether the block count of the *file* agrees with its mapping. This was so before POSIX1 and is [open](TODO.md).
- There is no read-only mount, and no handle that outlives the inode in the memory of the kernel. Both are [separate work](TODO.md).
- An unlinked FIFO or socket that only the kernel holds shows its last attributes, and changing them is `ESTALE`.
- `atime` never moves by itself. The mount is `noatime`.
- Xattrs, ACLs, quotas, inode flags (`chattr`), exchange rename and `O_TMPFILE` are not here.
- AArch64 runs the tests of the core and the simulator, the replies and the mounted suite in CI. **RISC-V runs the tests of the core, and `format2`, `format2_orphans` and a part of `format2_files` of the simulator.** So D, O and the combined
  requests ran there, and `format2_names` with N, the adapter and every mount did not.
- Power cuts were simulated below the file system. No physical device was involved.
- An `fdatasync` that has to write 20 KiB instead of 16 is [as before](format2-crash.md#deterministic-limits), and nothing here tried to save the inode's block.

## For the owner

Nothing here freezes the format. What a later review could look at:

- **Evidence.** The layout of the record did not change, and every field but project ID, flags and the attribute fork is now written, read back by a decoder of its own,
  shown and crashed.

Decided on 2026-12-29: the superuser [hands over the root of an older image](#roots-and-older-images) once, and nothing does it by itself. An inode with **a bad device number** stays `EIO` in this mount, also
for its removal. Nothing repairs it or invents a number.

Still open or a matter of taste:

- **`chown(-1, -1)`** changes nothing here and `ctime` on ext4. Both follow POSIX.
- **`truncate(path, 0)`** on an empty file moves the times, because Linux does not say which call it was.
