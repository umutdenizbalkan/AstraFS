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
| Who may reach the mount at all | The kernel: only the user who mounted. Others, also the superuser unless they mounted it, get `EACCES`. There is no `allow_other` |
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

