// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The FUSE side of a mounted group. The event loop only takes requests apart.
//! Worker threads run them on the [`Engine`] and send the replies.

use super::{
    attributes::{Creator, Wish, special},
    engine::{Engine, Reader, Result, Space},
    memory::MAX_WRITE,
    place::Place,
    start::Start,
};
use astrafs_core::{BLOCK_SIZE, format2::namespace::NewInode};
use fuser::{
    BsdFileFlags, Errno, FileHandle, Filesystem, FopenFlags, Generation, INodeNo, KernelConfig,
    LockOwner, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyLseek, ReplyOpen, ReplyStatfs, ReplyStatx, ReplyWrite, Request,
    StatxAttr, StatxAttributes, StatxMask, TimeOrNow, WriteFlags,
};
use nix::{fcntl::FallocateFlags, libc};
use std::{
    ffi::OsStr,
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{Receiver, SyncSender},
    },
    time::{Duration, SystemTime},
};

// The kernel must receive exactly one reply on each of these paths.
macro_rules! get {
    ($reply:ident, $e:expr) => {
        match $e {
            Ok(value) => value,
            Err(code) => return $reply.error(Errno::from_i32(code)),
        }
    };
}

/// Nothing changes behind the kernel's back but the attributes of other names.
/// As on the older mount it asks again each time.
const TTL: Duration = Duration::ZERO;

/// A request with its reply. It owns its arguments.
pub(super) type Job = Box<dyn FnOnce(&Engine<'_>, &mut Reader) + Send>;

pub(super) struct Server {
    send: SyncSender<Job>,
    /// See [`Engine::removed`].
    removed: Arc<AtomicUsize>,
    start: Arc<Start>,
    /// The place of its group in the start.
    at: usize,
    place: Arc<Place>,
    /// Whether requests may run. Before that [`Start`] knows.
    open: AtomicBool,
}

/// Run requests until the server is gone.
pub(super) fn work(engine: &Engine<'_>, mut reader: Reader, jobs: &Mutex<Receiver<Job>>) {
    loop {
        // One idle worker waits for the next request, the others for the lock.
        let job = jobs.lock().unwrap_or_else(PoisonError::into_inner).recv();
        match job {
            Ok(job) => job(engine, &mut reader),
            Err(_) => return,
        }
    }
}

fn copy(bytes: &[u8], limit: usize, code: i32) -> Result<Vec<u8>> {
    if bytes.len() > limit {
        return Err(code);
    }
    let mut owned = Vec::new();
    owned
        .try_reserve_exact(bytes.len())
        .map_err(|_| libc::ENOMEM)?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

fn name(name: &OsStr) -> Result<Vec<u8>> {
    copy(
        name.as_bytes(),
        astrafs_core::MAX_NAME_LEN,
        libc::ENAMETOOLONG,
    )
}

/// Linux offsets are signed.
fn offset(offset: u64) -> Result<u64> {
    i64::try_from(offset).map_err(|_| libc::EINVAL)?;
    Ok(offset)
}

impl Server {
    pub fn new(
        send: SyncSender<Job>,
        removed: Arc<AtomicUsize>,
        start: Arc<Start>,
        at: usize,
        place: Arc<Place>,
    ) -> Self {
        Self {
            send,
            removed,
            start,
            at,
            place,
            open: AtomicBool::new(false),
        }
    }

    /// Hold a request that comes before the whole mount works. False if it never will.
    fn admitted(&self) -> bool {
        if self.open.load(Ordering::Relaxed) {
            return true;
        }
        // Being here is the proof that the others wait for.
        self.start.works(self.at);
        let open = self.start.admitted();
        self.open.store(open, Ordering::Relaxed);
        open
    }

    fn run(&self, job: impl FnOnce(&Engine<'_>, &mut Reader) + Send + 'static) {
        // The reply drops after a cancelled start or without a worker, and that is `EIO`.
        if self.admitted() {
            let _ = self.send.send(Box::new(job));
        }
    }

    fn sync(&self, reply: ReplyEmpty) {
        self.run(move |engine, _| {
            get!(reply, engine.sync());
            reply.ok();
        });
    }

    fn close(&self, fh: FileHandle, reply: ReplyEmpty) {
        self.run(move |engine, _| {
            get!(reply, engine.release(fh.0));
            reply.ok();
        });
    }
}

impl Filesystem for Server {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        let refused = |_| io::Error::from_raw_os_error(libc::EINVAL);
        config.set_max_write(MAX_WRITE).map_err(refused)?;
        // The larger of these two sets the pages of a request, and with them the
        // longest read. An error means that the kernel offers less already.
        let _ = config.set_max_readahead(MAX_WRITE);
        Ok(())
    }

    /// The library calls this once, whatever has ended the session, and unmounts by path
    /// only after it.
    fn destroy(&self) {
        self.place.guard();
    }

    fn lookup(&self, _: &Request, INodeNo(parent): INodeNo, child: &OsStr, reply: ReplyEntry) {
        let child = get!(reply, name(child));
        self.run(move |engine, reader| {
            let entry = get!(reply, engine.lookup(reader, parent, &child));
            reply.entry(&TTL, &entry.attr, Generation(entry.generation));
        });
    }

    fn forget(&self, _: &Request, INodeNo(ino): INodeNo, _: u64) {
        // The mount keeps nothing for an inode that has a name.
        if self.removed.load(Ordering::Acquire) != 0 {
            self.run(move |engine, _| engine.forget(ino));
        }
    }

    fn getattr(&self, _: &Request, INodeNo(ino): INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        self.run(move |engine, reader| {
            let attr = get!(reply, engine.getattr(reader, ino));
            reply.attr(&TTL, &attr);
        });
    }

    /// The only request that can carry a birth time. Kernels before 6.6 never send it.
    fn statx(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        _: Option<FileHandle>,
        _: u32,
        _: StatxMask,
        reply: ReplyStatx,
    ) {
        self.run(move |engine, reader| {
            let attr = get!(reply, engine.getattr(reader, ino));
            let attr = StatxAttr {
                attr,
                btime: Some(attr.crtime),
                attributes: StatxAttributes::empty(),
                attributes_mask: StatxAttributes::empty(),
            };
            reply.statx(&TTL, &attr);
        });
    }

    fn setattr(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        // The kernel sends a change time only with a writeback cache, and the last one only
        // after `init` has asked for it. Neither may get lost if that changes.
        if ctime.is_some() || flags.is_some() || kill_suid_gid {
            return reply.error(Errno::EOPNOTSUPP);
        }
        let wish = Wish {
            mode,
            uid,
            gid,
            atime,
            mtime,
        };
        self.run(move |engine, _| {
            let done = match size {
                Some(size) => engine.resize(ino, fh.map(|h| h.0), size, &wish),
                None => engine.set(ino, &wish),
            };
            let attr = get!(reply, done);
            reply.attr(&TTL, &attr);
        });
    }

    fn readlink(&self, _: &Request, INodeNo(ino): INodeNo, reply: ReplyData) {
        self.run(move |engine, reader| match engine.readlink(reader, ino) {
            Ok(target) => reply.data(target),
            Err(code) => reply.error(Errno::from_i32(code)),
        });
    }

    fn mknod(
        &self,
        _: &Request,
        INodeNo(parent): INodeNo,
        child: &OsStr,
        mode: u32,
        _: u32,
        rdev: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let child = get!(reply, name(child));
        let new = get!(reply, special(mode, rdev));
        self.run(move |engine, _| {
            let entry = get!(
                reply,
                engine.add(parent, &child, new, Creator { owner, mode })
            );
            reply.entry(&TTL, &entry.attr, Generation(entry.generation));
        });
    }

    fn mkdir(
        &self,
        _: &Request,
        INodeNo(parent): INodeNo,
        child: &OsStr,
        mode: u32,
        _: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let child = get!(reply, name(child));
        let by = Creator { owner, mode };
        self.run(move |engine, _| {
            let entry = get!(reply, engine.add(parent, &child, NewInode::Directory, by));
            reply.entry(&TTL, &entry.attr, Generation(entry.generation));
        });
    }

    fn unlink(&self, _: &Request, INodeNo(parent): INodeNo, child: &OsStr, reply: ReplyEmpty) {
        let child = get!(reply, name(child));
        self.run(move |engine, _| {
            get!(reply, engine.unlink(parent, &child, false));
            reply.ok();
        });
    }

    fn rmdir(&self, _: &Request, INodeNo(parent): INodeNo, child: &OsStr, reply: ReplyEmpty) {
        let child = get!(reply, name(child));
        self.run(move |engine, _| {
            get!(reply, engine.unlink(parent, &child, true));
            reply.ok();
        });
    }

    fn symlink(
        &self,
        _: &Request,
        INodeNo(parent): INodeNo,
        child: &OsStr,
        target: &Path,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let child = get!(reply, name(child));
        let target = target.as_os_str().as_bytes();
        let target = get!(reply, copy(target, BLOCK_SIZE, libc::ENAMETOOLONG));
        self.run(move |engine, _| {
            let by = Creator { owner, mode: 0o777 };
            let entry = get!(reply, engine.symlink(parent, &child, &target, by));
            reply.entry(&TTL, &entry.attr, Generation(entry.generation));
        });
    }

    fn rename(
        &self,
        _: &Request,
        INodeNo(from): INodeNo,
        old: &OsStr,
        INodeNo(to): INodeNo,
        new: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let (old, new) = (get!(reply, name(old)), get!(reply, name(new)));
        let replace = !flags.contains(RenameFlags::RENAME_NOREPLACE);
        if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
            return reply.error(Errno::EOPNOTSUPP);
        }
        self.run(move |engine, _| {
            get!(reply, engine.rename(from, &old, to, &new, replace));
            reply.ok();
        });
    }

    fn link(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        INodeNo(parent): INodeNo,
        child: &OsStr,
        reply: ReplyEntry,
    ) {
        let child = get!(reply, name(child));
        self.run(move |engine, _| {
            let entry = get!(reply, engine.link(ino, parent, &child));
            reply.entry(&TTL, &entry.attr, Generation(entry.generation));
        });
    }

    fn create(
        &self,
        _: &Request,
        INodeNo(parent): INodeNo,
        child: &OsStr,
        mode: u32,
        // The kernel has applied it to the mode.
        _: u32,
        _: i32,
        _: bool,
        owner: Owner,
        reply: ReplyCreate,
    ) {
        let child = get!(reply, name(child));
        self.run(move |engine, _| {
            let (entry, fh) = get!(
                reply,
                engine.create(parent, &child, Creator { owner, mode })
            );
            reply.created(
                &TTL,
                &entry.attr,
                Generation(entry.generation),
                FileHandle(fh),
                FopenFlags::empty(),
            );
        });
    }

    fn open(&self, _: &Request, INodeNo(ino): INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        // The kernel holds each descriptor to its access mode.
        self.run(move |engine, _| {
            let fh = get!(reply, engine.open(ino));
            reply.opened(FileHandle(fh), FopenFlags::empty());
        });
    }

    fn read(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        at: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let at = get!(reply, offset(at));
        // `init` excludes it. A short answer would look like the end of the file.
        if size > MAX_WRITE {
            return reply.error(Errno::EINVAL);
        }
        self.run(move |engine, reader| {
            let result = engine.read(reader, ino, fh, at, size as usize);
            #[cfg(test)]
            super::tests::note(at, size, &result);
            let bytes = get!(reply, result);
            reply.data(bytes);
        });
    }

    fn write(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        at: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let at = get!(reply, offset(at));
        let data = get!(reply, copy(data, MAX_WRITE as usize, libc::EFBIG));
        self.run(move |engine, _| {
            let done = get!(reply, engine.write(ino, fh, at, &data));
            reply.written(done);
        });
    }

    fn fallocate(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        at: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        let punch = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
        if mode != punch.bits() {
            return reply.error(Errno::EOPNOTSUPP);
        }
        let at = get!(reply, offset(at));
        self.run(move |engine, _| {
            get!(reply, engine.punch(ino, fh, at, length));
            reply.ok();
        });
    }

    fn lseek(&self, _: &Request, _: INodeNo, _: FileHandle, _: i64, _: i32, reply: ReplyLseek) {
        // AFS-F01: a shared mapping can have changed a hole before the mount sees
        // a write. Without this call the kernel takes all of a file for data.
        reply.error(Errno::ENOSYS);
    }

    // Every change was durable before its reply. These four report a failure since.

    fn flush(&self, _: &Request, _: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        self.sync(reply);
    }

    fn fsync(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        self.sync(reply);
    }

    fn fsyncdir(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        self.sync(reply);
    }

    /// Linux sends this only to `fuseblk` mounts and virtiofs so far.
    fn syncfs(&self, _: &Request, _: INodeNo, reply: ReplyEmpty) {
        self.run(move |engine, _| {
            get!(reply, engine.checkpoint());
            reply.ok();
        });
    }

    fn release(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.close(fh, reply);
    }

    fn opendir(&self, _: &Request, INodeNo(ino): INodeNo, _: OpenFlags, reply: ReplyOpen) {
        self.run(move |engine, _| {
            let fh = get!(reply, engine.open_directory(ino));
            reply.opened(FileHandle(fh), FopenFlags::empty());
        });
    }

    fn readdir(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        cookie: u64,
        mut reply: ReplyDirectory,
    ) {
        self.run(move |engine, reader| {
            let done = engine.readdir(reader, ino, fh, cookie, |inode, kind, name, next| {
                !reply.add(INodeNo(inode), next, kind, OsStr::from_bytes(name))
            });
            get!(reply, done);
            reply.ok();
        });
    }

    fn releasedir(&self, _: &Request, _: INodeNo, fh: FileHandle, _: OpenFlags, reply: ReplyEmpty) {
        self.close(fh, reply);
    }

    fn statfs(&self, request: &Request, _: INodeNo, reply: ReplyStatfs) {
        #[cfg(not(test))]
        let process = request.pid();
        #[cfg(test)]
        let process = super::starts::process(request.pid());
        if !self.open.load(Ordering::Relaxed) && self.start.take(self.at, process) {
            // Of the mount itself, which only wants to see that this runs.
            return reply.statfs(0, 0, 0, 0, 0, BLOCK_SIZE as u32, 0, 0);
        }
        // The same behind a request of an application, which kept it back until the
        // admission. Nobody wants the space, so nothing counts it.
        if self.start.is_own(self.at, process) && self.admitted() {
            #[cfg(test)]
            super::starts::late(&self.start, self.at);
            return reply.statfs(0, 0, 0, 0, 0, BLOCK_SIZE as u32, 0, 0);
        }
        #[cfg(test)]
        super::starts::space(&self.start, self.at);
        self.run(move |engine, reader| {
            let Space {
                blocks,
                free,
                available,
                inodes,
            } = get!(reply, engine.statfs(reader));
            let size = BLOCK_SIZE as u32;
            // There is no table of inodes. A free block can take at least one.
            reply.statfs(
                blocks,
                free,
                available,
                inodes.saturating_add(available),
                available,
                size,
                astrafs_core::MAX_NAME_LEN as u32,
                size,
            );
        });
    }
}
