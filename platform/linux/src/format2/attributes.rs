// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Between the inode records of format 2 and what Linux asks and shows.
//!
//! The kernel decides every permission, because the mount has `default_permissions`. It
//! applies the umask, and it works out which set-ID bits a write, a truncate or a new owner
//! takes away: without `FUSE_HANDLE_KILLPRIV` it sends the mode that is left. So all that
//! is here is the conversion, and the rule for a directory with the set-group-ID bit, which
//! the kernel leaves to a FUSE server.

use super::engine::Result;
use astrafs_core::{
    BLOCK_SIZE,
    format2::{
        attributes::AttributeUpdate,
        inode::{Device, FileType as Kind, InodeRecord, Timestamp},
        namespace::{Attributes, NewInode},
    },
};
use fuser::{FileAttr, FileType, INodeNo, Owner, TimeOrNow};
use nix::libc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SET_GROUP: u16 = 0o2000;
/// What `chown` calls no change. It is nobody's number.
const NOBODY: u32 = u32::MAX;

/// The whole second at or before `time`, and the nanoseconds from there on, as in a
/// `timespec`. Every `SystemTime` of a 64-bit Linux fits.
pub(super) fn timestamp(time: SystemTime) -> Result<Timestamp> {
    let (seconds, nanoseconds) = match time.duration_since(UNIX_EPOCH) {
        Ok(after) => (i64::try_from(after.as_secs()).ok(), after.subsec_nanos()),
        Err(before) => {
            let before = before.duration();
            let whole = 0i64.checked_sub_unsigned(before.as_secs());
            match before.subsec_nanos() {
                0 => (whole, 0),
                part => (whole.and_then(|w| w.checked_sub(1)), 1_000_000_000 - part),
            }
        }
    };
    Ok(Timestamp {
        seconds: seconds.ok_or(libc::EOVERFLOW)?,
        nanoseconds,
    })
}

fn system_time(at: Timestamp) -> Result<SystemTime> {
    let whole = Duration::from_secs(at.seconds.unsigned_abs());
    let time = if at.seconds < 0 {
        UNIX_EPOCH.checked_sub(whole)
    } else {
        UNIX_EPOCH.checked_add(whole)
    };
    time.and_then(|t| t.checked_add(Duration::from_nanos(at.nanoseconds.into())))
        .ok_or(libc::EOVERFLOW)
}

/// The device number of a FUSE message, as `new_encode_dev` of the kernel packs it.
const fn pack(major: u32, minor: u32) -> u32 {
    (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
}

const fn unpack(rdev: u32) -> Option<Device> {
    Device::new(
        (rdev >> 8) & 0xfff,
        (rdev & 0xff) | ((rdev >> 12) & 0xf_ff00),
    )
}

/// What `stat` shows of a stored inode. A device number out of range fails this one inode.
pub(super) fn attributes(record: &InodeRecord) -> Result<FileAttr> {
    let kind = match record.file_type().ok_or(libc::EIO)? {
        Kind::Regular => FileType::RegularFile,
        Kind::Directory => FileType::Directory,
        Kind::Symlink => FileType::Symlink,
        Kind::CharDevice => FileType::CharDevice,
        Kind::BlockDevice => FileType::BlockDevice,
        Kind::Fifo => FileType::NamedPipe,
        Kind::Socket => FileType::Socket,
    };
    let rdev = if matches!(kind, FileType::CharDevice | FileType::BlockDevice) {
        let (major, minor) = record.device().map_err(|_| libc::EIO)?;
        pack(major, minor)
    } else {
        0
    };
    Ok(FileAttr {
        ino: INodeNo(record.number),
        kind,
        size: record.size,
        nlink: record.links,
        blocks: record.blocks.saturating_mul(BLOCK_SIZE as u64 / 512),
        perm: record.mode & 0o7777,
        uid: record.uid,
        gid: record.gid,
        atime: system_time(record.atime)?,
        mtime: system_time(record.mtime)?,
        ctime: system_time(record.ctime)?,
        crtime: system_time(record.birth)?,
        rdev,
        blksize: BLOCK_SIZE as u32,
        flags: 0,
    })
}

/// What `mknod` asks for. The type of a regular file may be left out.
pub(super) const fn special(mode: u32, rdev: u32) -> Result<NewInode> {
    Ok(match mode & libc::S_IFMT {
        0 | libc::S_IFREG => NewInode::File,
        libc::S_IFIFO => NewInode::Fifo,
        libc::S_IFSOCK => NewInode::Socket,
        kind @ (libc::S_IFCHR | libc::S_IFBLK) => match unpack(rdev) {
            Some(device) if kind == libc::S_IFCHR => NewInode::CharDevice(device),
            Some(device) => NewInode::BlockDevice(device),
            None => return Err(libc::EINVAL),
        },
        _ => return Err(libc::EINVAL),
    })
}

/// Who creates an inode, and the mode that the umask has left.
#[derive(Clone, Copy)]
pub(super) struct Creator {
    pub owner: Owner,
    pub mode: u32,
}

impl Creator {
    /// The stored attributes of a new inode in `parent`. A directory with the
    /// set-group-ID bit gives its group to all that is made in it, and the bit to
    /// directories.
    pub fn attributes(self, parent: Option<&InodeRecord>, is_dir: bool) -> Attributes {
        let mut new = Attributes {
            permissions: (self.mode & 0o7777) as u16,
            uid: self.owner.uid,
            gid: self.owner.gid,
        };
        if let Some(parent) = parent.filter(|p| p.mode & SET_GROUP != 0) {
            new.gid = parent.gid;
            if is_dir {
                new.permissions |= SET_GROUP;
            }
        }
        new
    }
}

/// The attributes of one `setattr` request. A size is apart from them.
#[derive(Clone, Copy, Default)]
pub(super) struct Wish {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub atime: Option<TimeOrNow>,
    pub mtime: Option<TimeOrNow>,
}

impl Wish {
    /// All of it, or an error before anything changes. `now` stands for each current time,
    /// so those of one request are the same.
    pub fn update(&self, now: Timestamp) -> Result<AttributeUpdate> {
        if self.uid == Some(NOBODY) || self.gid == Some(NOBODY) {
            return Err(libc::EINVAL);
        }
        let time = |time: Option<TimeOrNow>| match time {
            None => Ok(None),
            Some(TimeOrNow::Now) => Ok(Some(now)),
            Some(TimeOrNow::SpecificTime(time)) => timestamp(time).map(Some),
        };
        Ok(AttributeUpdate {
            // The kernel sends the type of the inode with it, which cannot change.
            permissions: self.mode.map(|mode| (mode & 0o7777) as u16),
            uid: self.uid,
            gid: self.gid,
            atime: time(self.atime)?,
            mtime: time(self.mtime)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_keep_every_nanosecond() {
        let edges = [i64::MIN, i64::MIN + 1, -2_208_988_800, -2, -1, 0, 1];
        let later = [
            2_147_483_647,
            2_147_483_648,
            1 << 34,
            i64::MAX - 1,
            i64::MAX,
        ];
        for seconds in edges.into_iter().chain(later) {
            for nanoseconds in [0, 1, 500_000_000, 999_999_999] {
                let at = Timestamp {
                    seconds,
                    nanoseconds,
                };
                assert_eq!(timestamp(system_time(at).unwrap()), Ok(at));
            }
        }
        let half = UNIX_EPOCH - Duration::from_millis(500);
        let at = Timestamp {
            seconds: -1,
            nanoseconds: 500_000_000,
        };
        assert_eq!(timestamp(half), Ok(at));
    }

    #[test]
    fn device_numbers_keep_every_bit() {
        for major in [0, 1, 8, 255, 256, 4_095] {
            for minor in [0, 1, 255, 256, 257, 65_535, 1 << 19, 1_048_575] {
                let packed = pack(major, minor);
                assert_eq!(unpack(packed), Device::new(major, minor));
                assert_eq!(libc::makedev(major, minor), {
                    // The other way to put it, from the C library.
                    let (major, minor) = (u64::from(major), u64::from(minor));
                    (minor & 0xff) | (major << 8) | ((minor & 0xf_ff00) << 12)
                });
            }
        }
        assert_eq!(Device::new(4_096, 0), None);
        assert_eq!(Device::new(0, 1 << 20), None);
        assert_eq!(special(libc::S_IFDIR | 0o700, 0), Err(libc::EINVAL));
    }

    #[test]
    fn a_wish_is_whole_or_an_error() {
        let now = Timestamp {
            seconds: 9,
            nanoseconds: 1,
        };
        assert!(Wish::default().update(now).unwrap().is_empty());
        let wish = Wish {
            mode: Some(libc::S_IFREG | 0o4755),
            gid: Some(NOBODY),
            ..Wish::default()
        };
        assert_eq!(wish.update(now), Err(libc::EINVAL));
        let wish = Wish {
            gid: Some(7),
            mtime: Some(TimeOrNow::Now),
            ..wish
        };
        let expected = AttributeUpdate {
            permissions: Some(0o4755),
            uid: None,
            gid: Some(7),
            atime: None,
            mtime: Some(now),
        };
        assert_eq!(wish.update(now), Ok(expected));
    }

    #[test]
    fn a_directory_hands_its_group_on() {
        let creator = Creator {
            owner: Owner { uid: 5, gid: 6 },
            mode: 0o640,
        };
        let mut parent = InodeRecord {
            mode: 0o040_755,
            uid: 1,
            gid: 2,
            ..InodeRecord::default()
        };
        let made = |parent: &InodeRecord, is_dir| {
            let new = creator.attributes(Some(parent), is_dir);
            (new.permissions, new.uid, new.gid)
        };
        assert_eq!(made(&parent, true), (0o640, 5, 6));
        parent.mode |= SET_GROUP;
        assert_eq!(made(&parent, false), (0o640, 5, 2));
        assert_eq!(made(&parent, true), (0o2640, 5, 2));
    }
}
