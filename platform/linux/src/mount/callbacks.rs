// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::*;
use fuser::{
    Filesystem, KernelConfig, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyLseek, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow, consts,
};
use std::time::{Duration, SystemTime};

// The kernel must receive exactly one reply on each of these paths.
macro_rules! get {
    ($reply:ident, $e:expr) => {
        match $e {
            Ok(value) => value,
            Err(code) => return $reply.error(code),
        }
    };
}

const TTL: Duration = Duration::ZERO;
// IDs are monotonic across successful commits and never reused on the volume.
const GENERATION: u64 = 1;

impl Filesystem for readers::Dispatcher<'_, Adapter<'_, '_, '_>> {
    fn init(&mut self, _: &Request<'_>, config: &mut KernelConfig) -> Result<()> {
        let session = self.shared()?;
        config
            .set_max_write(session.max_write)
            .map_err(|_| libc::EINVAL)?;
        if session.cache == CacheMode::Writeback {
            config
                .add_capabilities(consts::FUSE_WRITEBACK_CACHE)
                .map_err(|_| libc::EOPNOTSUPP)?;
        }
        Ok(())
    }

    fn lookup(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let mut session = get!(reply, self.exclusive());
        let parent = get!(reply, id(parent));
        let target = get!(
            reply,
            session.fs.lookup(parent, name.as_bytes()).map_err(errno)
        );
        let attr = get!(reply, session.remember(target));
        reply.entry(&TTL, &attr, GENERATION);
    }

    fn forget(&mut self, _: &Request<'_>, ino: u64, n: u64) {
        let Ok(mut session) = self.exclusive() else {
            return;
        };
        session.forget_refs(ino, n);
    }

    fn getattr(&mut self, _: &Request<'_>, ino: u64, _: Option<u64>, reply: ReplyAttr) {
        let session = get!(reply, self.shared());
        let attr = get!(reply, session.attr(ino));
        reply.attr(&TTL, &attr);
    }

    fn setattr(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        let mut session = get!(reply, self.exclusive());
        if mode.is_some() || uid.is_some() || gid.is_some() || flags.is_some() {
            return reply.error(libc::EOPNOTSUPP);
        }
        if let Some(size) = size {
            get!(reply, session.resize(ino, fh, size));
        } else if session.cache != CacheMode::Writeback {
            return reply.error(libc::EOPNOTSUPP);
        }
        // Writeback can send a metadata-only timestamp update. The v0
        // catalog has no timestamps and always reports the epoch.
        let attr = get!(reply, session.attr(ino));
        reply.attr(&TTL, &attr);
    }

    fn mkdir(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _: u32,
        _: u32,
        reply: ReplyEntry,
    ) {
        let mut session = get!(reply, self.exclusive());
        get!(reply, session.reserve_lookup());
        let parent = get!(reply, id(parent));
        let dir = get!(
            reply,
            session.fs.mkdir(parent, name.as_bytes()).map_err(errno)
        );
        let attr = get!(reply, session.remember(dir));
        reply.entry(&TTL, &attr, GENERATION);
    }

    fn rmdir(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let mut session = get!(reply, self.exclusive());
        let parent = get!(reply, id(parent));
        get!(
            reply,
            session.fs.rmdir(parent, name.as_bytes()).map_err(errno)
        );
        reply.ok();
    }

    fn unlink(&mut self, _: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let mut session = get!(reply, self.exclusive());
        let parent = get!(reply, id(parent));
        get!(
            reply,
            session.fs.unlink(parent, name.as_bytes()).map_err(errno)
        );
        reply.ok();
    }

    fn rename(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        let mut session = get!(reply, self.exclusive());
        let from = get!(reply, id(parent));
        let to = get!(reply, id(newparent));
        if flags == libc::RENAME_NOREPLACE {
            match session.fs.lookup(to, newname.as_bytes()) {
                Ok(_) => return reply.error(libc::EEXIST),
                Err(Error::Metadata(Meta::EntryNotFound)) => (),
                Err(e) => return reply.error(errno(e)),
            }
        } else if flags != 0 {
            return reply.error(libc::EOPNOTSUPP);
        }
        get!(
            reply,
            session
                .fs
                .rename(from, name.as_bytes(), to, newname.as_bytes())
                .map_err(errno)
        );
        reply.ok();
    }

    fn link(&mut self, _: &Request<'_>, ino: u64, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let mut session = get!(reply, self.exclusive());
        let parent = get!(reply, id(parent));
        let target = get!(reply, id(ino));
        if !session.lookups.contains_key(&ino) {
            get!(reply, session.reserve_lookup());
        }
        get!(
            reply,
            session
                .fs
                .link(parent, name.as_bytes(), target)
                .map_err(errno)
        );
        let attr = get!(reply, session.remember(target));
        reply.entry(&TTL, &attr, GENERATION);
    }

    fn create(
        &mut self,
        _: &Request<'_>,
        parent: u64,
        name: &OsStr,
        _: u32,
        _: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let mut session = get!(reply, self.exclusive());
        let (attr, fh) = get!(reply, session.create_file(parent, name, flags));
        reply.created(&TTL, &attr, GENERATION, fh, 0);
    }

    fn open(&mut self, _: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let mut session = get!(reply, self.exclusive());
        let fh = get!(reply, session.open_file(ino, flags));
        reply.opened(fh, 0);
    }

    fn lseek(&mut self, _: &Request<'_>, _: u64, _: u64, _: i64, _: i32, reply: ReplyLseek) {
        // AFS-F01: even in write-through mode, MAP_SHARED can dirty a
        // hole before the daemon sees any write. Select Linux's size-based
        // SEEK_DATA/SEEK_HOLE fallback for the entire connection.
        reply.error(libc::ENOSYS);
    }

    fn read(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyData,
    ) {
        self.submit(
            readers::Read {
                ino,
                fh,
                offset,
                size,
            },
            move |result| match result {
                Ok(bytes) => reply.data(bytes),
                Err(error) => reply.error(error),
            },
        );
    }

    fn write(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        flags: u32,
        _: i32,
        _: Option<u64>,
        reply: ReplyWrite,
    ) {
        let mut session = get!(reply, self.exclusive());
        let n = get!(
            reply,
            session.write_file(ino, fh, offset, data, flags & consts::FUSE_WRITE_CACHE != 0)
        );
        reply.written(n);
    }

    fn flush(&mut self, _: &Request<'_>, ino: u64, fh: u64, _: u64, reply: ReplyEmpty) {
        let session = get!(reply, self.shared());
        // May repeat after dup. Each completed core write already checkpointed.
        let h = get!(reply, session.file(ino, fh));
        get!(reply, session.fs.stat(h).map_err(errno));
        reply.ok();
    }

    fn release(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        _: i32,
        _: Option<u64>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        let mut session = get!(reply, self.exclusive());
        get!(reply, session.release_file(ino, fh));
        reply.ok();
    }

    fn fsync(&mut self, _: &Request<'_>, ino: u64, fh: u64, _: bool, reply: ReplyEmpty) {
        let mut session = get!(reply, self.exclusive());
        let h = get!(reply, session.file(ino, fh));
        get!(reply, session.fs.fsync(h).map_err(errno));
        reply.ok();
    }

    fn opendir(&mut self, _: &Request<'_>, ino: u64, _: i32, reply: ReplyOpen) {
        let mut session = get!(reply, self.exclusive());
        let fh = get!(reply, session.open_directory(ino));
        reply.opened(fh, 0);
    }

    fn readdir(
        &mut self,
        _: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let session = get!(reply, self.shared());
        let dir = get!(reply, session.directory(ino, fh));
        let first = get!(reply, usize::try_from(offset).map_err(|_| libc::EINVAL));
        if first > dir.len() {
            return reply.error(libc::EINVAL);
        }
        for (i, (ino, kind, name)) in dir.iter().enumerate().skip(first) {
            if reply.add(*ino, (i + 1) as i64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&mut self, _: &Request<'_>, ino: u64, fh: u64, _: i32, reply: ReplyEmpty) {
        let mut session = get!(reply, self.exclusive());
        get!(reply, session.directory(ino, fh));
        session.opens.remove(&fh);
        reply.ok();
    }

    fn fsyncdir(&mut self, _: &Request<'_>, ino: u64, fh: u64, _: bool, reply: ReplyEmpty) {
        let mut session = get!(reply, self.exclusive());
        get!(reply, session.directory(ino, fh));
        get!(reply, session.fs.sync().map_err(errno));
        reply.ok();
    }

    fn statfs(&mut self, _: &Request<'_>, _: u64, reply: ReplyStatfs) {
        let session = get!(reply, self.shared());
        let range = session.fs.layout().data_range();
        let free = get!(reply, session.fs.free_blocks().map_err(errno));
        let b = BLOCK_SIZE as u32;
        reply.statfs(
            range.end - range.start,
            free,
            free,
            0,
            0,
            b,
            astrafs_core::MAX_NAME_LEN as u32,
            b,
        );
    }
}
