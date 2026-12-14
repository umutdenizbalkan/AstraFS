// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

mod pending;
use super::*;
#[cfg(feature = "perf-counters")]
use crate::perf;
use fuser::{
    BsdFileFlags, Errno, FileHandle, Filesystem, FopenFlags, Generation, InitFlags, KernelConfig,
    LockOwner, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyLseek, ReplyOpen, ReplyStatfs, ReplyWrite, Request, RequestId,
    TimeOrNow, WriteFlags,
};
use pending::Pending;
use std::{
    os::unix::ffi::OsStringExt,
    sync::{Arc, mpsc},
    thread,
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

const TTL: Duration = Duration::ZERO;
// IDs are monotonic across successful commits and never reused on the volume.
const GENERATION: Generation = Generation(1);

// The FUSE server owns a 'static callback object. Only owned arguments and
// the single-use reply cross to the scoped dispatcher. Neither the borrowed
// adapter nor a view of the kernel request buffer can enter this channel.
type Command = Box<dyn FnOnce(&mut readers::Dispatcher<'_, Adapter<'_, '_, '_>>) + Send>;

pub(super) struct Server {
    send: mpsc::SyncSender<Command>,
    pending: Arc<Pending<ReplyData>>,
    max_write: u32,
    cache: CacheMode,
}

pub(super) fn run(
    mut dispatcher: readers::Dispatcher<'_, Adapter<'_, '_, '_>>,
    serve: impl FnOnce(Server) -> io::Result<()>,
) -> io::Result<()> {
    let (max_write, cache) = {
        let adapter = dispatcher.shared().map_err(io::Error::from_raw_os_error)?;
        (adapter.max_write, adapter.cache)
    };
    // One event loop and a rendezvous preserve delivery order. After the
    // last sender drops, finish the accepted command and join the dispatcher.
    let (send, receive) = mpsc::sync_channel::<Command>(0);
    thread::scope(|scope| {
        let worker = thread::Builder::new()
            .name("astrafs-dispatch".into())
            .spawn_scoped(scope, move || {
                for command in receive {
                    command(&mut dispatcher);
                }
            })?;
        let result = serve(Server {
            pending: Arc::default(),
            send,
            max_write,
            cache,
        });
        worker
            .join()
            .map_err(|_| io::Error::other("FUSE dispatcher panicked"))?;
        result
    })
}

impl Server {
    fn dispatch(
        &self,
        command: impl FnOnce(&mut readers::Dispatcher<'_, Adapter<'_, '_, '_>>) + Send + 'static,
    ) {
        // On disconnect fuser returns EIO when the unsent reply drops.
        #[cfg(not(feature = "perf-counters"))]
        let command: Command = Box::new(command);
        #[cfg(feature = "perf-counters")]
        let command: Command = {
            let handoff = perf::timer(&perf::HANDOFF_NS);
            Box::new(move |d| {
                drop(handoff);
                perf::add(&perf::COMMANDS, 1);
                command(d)
            })
        };
        let _ = self.send.send(command);
    }
}

fn owned_bytes(bytes: &[u8], limit: usize, oversized: i32) -> Result<Vec<u8>> {
    if bytes.len() > limit {
        return Err(oversized);
    }
    let mut owned = Vec::new();
    owned
        .try_reserve_exact(bytes.len())
        .map_err(|_| libc::ENOMEM)?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

fn owned_name(name: &OsStr) -> Result<OsString> {
    owned_bytes(
        name.as_bytes(),
        astrafs_core::MAX_NAME_LEN,
        libc::ENAMETOOLONG,
    )
    .map(OsString::from_vec)
}

impl Filesystem for Server {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        config
            .set_max_write(self.max_write)
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        if self.cache == CacheMode::Writeback {
            config
                .add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE)
                .map_err(|_| io::Error::from_raw_os_error(libc::EOPNOTSUPP))?;
        }
        Ok(())
    }

    fn lookup(&self, _: &Request, INodeNo(parent): INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = get!(reply, owned_name(name));
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            let parent = get!(reply, id(parent));
            let target = get!(
                reply,
                session.fs.lookup(parent, name.as_bytes()).map_err(errno)
            );
            let attr = get!(reply, session.remember(target));
            reply.entry(&TTL, &attr, GENERATION);
        });
    }

    fn forget(&self, _: &Request, INodeNo(ino): INodeNo, n: u64) {
        self.dispatch(move |d| {
            let Ok(mut session) = d.exclusive() else {
                return;
            };
            session.forget_refs(ino, n);
        });
    }

    fn getattr(&self, _: &Request, INodeNo(ino): INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        self.dispatch(move |d| {
            let session = get!(reply, d.shared());
            let attr = get!(reply, session.attr(ino));
            reply.attr(&TTL, &attr);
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
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        _: bool,
        reply: ReplyAttr,
    ) {
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            if mode.is_some() || uid.is_some() || gid.is_some() || flags.is_some() {
                return reply.error(Errno::EOPNOTSUPP);
            }
            if let Some(size) = size {
                get!(reply, session.resize(ino, fh.map(|h| h.0), size));
            } else if session.cache != CacheMode::Writeback {
                return reply.error(Errno::EOPNOTSUPP);
            }
            // Writeback can send a metadata-only timestamp update. The v0
            // catalog has no timestamps and always reports the epoch.
            let attr = get!(reply, session.attr(ino));
            reply.attr(&TTL, &attr);
        });
    }

    fn mkdir(
        &self,
        _: &Request,
        INodeNo(parent): INodeNo,
        name: &OsStr,
        _: u32,
        _: u32,
        _: Owner,
        reply: ReplyEntry,
    ) {
        let name = get!(reply, owned_name(name));
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            get!(reply, session.reserve_lookup());
            let parent = get!(reply, id(parent));
            let dir = get!(
                reply,
                session.fs.mkdir(parent, name.as_bytes()).map_err(errno)
            );
            let attr = get!(reply, session.remember(dir));
            reply.entry(&TTL, &attr, GENERATION);
        });
    }

    fn rmdir(&self, _: &Request, INodeNo(parent): INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = get!(reply, owned_name(name));
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            let parent = get!(reply, id(parent));
            get!(
                reply,
                session.fs.rmdir(parent, name.as_bytes()).map_err(errno)
            );
            reply.ok();
        });
    }

    fn unlink(&self, _: &Request, INodeNo(parent): INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = get!(reply, owned_name(name));
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            let parent = get!(reply, id(parent));
            get!(
                reply,
                session.fs.unlink(parent, name.as_bytes()).map_err(errno)
            );
            reply.ok();
        });
    }

    fn rename(
        &self,
        _: &Request,
        INodeNo(parent): INodeNo,
        name: &OsStr,
        INodeNo(newparent): INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let name = get!(reply, owned_name(name));
        let newname = get!(reply, owned_name(newname));
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            let from = get!(reply, id(parent));
            let to = get!(reply, id(newparent));
            if flags == RenameFlags::RENAME_NOREPLACE {
                match session.fs.lookup(to, newname.as_bytes()) {
                    Ok(_) => return reply.error(Errno::EEXIST),
                    Err(Error::Metadata(Meta::EntryNotFound)) => (),
                    Err(e) => return reply.error(Errno::from_i32(errno(e))),
                }
            } else if !flags.is_empty() {
                return reply.error(Errno::EOPNOTSUPP);
            }
            get!(
                reply,
                session
                    .fs
                    .rename(from, name.as_bytes(), to, newname.as_bytes())
                    .map_err(errno)
            );
            reply.ok();
        });
    }

    fn link(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        INodeNo(parent): INodeNo,
        name: &OsStr,
        reply: ReplyEntry,
    ) {
        let name = get!(reply, owned_name(name));
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            let parent = get!(reply, id(parent));
            let target = get!(reply, id(ino));
            let attr = get!(reply, session.link_file(parent, &name, target));
            reply.entry(&TTL, &attr, GENERATION);
        });
    }

    fn create(
        &self,
        _: &Request,
        INodeNo(parent): INodeNo,
        name: &OsStr,
        _: u32,
        _: u32,
        flags: i32,
        _: bool,
        _: Owner,
        reply: ReplyCreate,
    ) {
        let name = get!(reply, owned_name(name));
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            let (attr, fh) = get!(reply, session.create_file(parent, &name, flags));
            reply.created(&TTL, &attr, GENERATION, FileHandle(fh), FopenFlags::empty());
        });
    }

    fn open(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        OpenFlags(flags): OpenFlags,
        _: bool,
        reply: ReplyOpen,
    ) {
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            let fh = get!(reply, session.open_file(ino, flags));
            reply.opened(FileHandle(fh), FopenFlags::empty());
        });
    }

    // Direct rejections have no session side effects. In particular a
    // failed hole punch must never edit extents beneath dirty pages.
    fn fallocate(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: u64,
        _: u64,
        _: i32,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::EOPNOTSUPP);
    }

    fn interrupt(&self, _: &Request, id: RequestId) -> std::result::Result<(), Errno> {
        // No storage or dispatcher lock here. Non-reads (especially
        // mutations) and requests already completing keep their outcome.
        if let Some(reply) = self.pending.interrupt(id) {
            reply.error(Errno::EINTR);
        }
        Ok(())
    }

    fn lseek(&self, _: &Request, _: INodeNo, _: FileHandle, _: i64, _: i32, reply: ReplyLseek) {
        // AFS-F01: even in write-through mode, MAP_SHARED can dirty a
        // hole before the daemon sees any write. Select Linux's size-based
        // SEEK_DATA/SEEK_HOLE fallback for the entire connection.
        reply.error(Errno::ENOSYS);
    }

    fn read(
        &self,
        request: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let offset = get!(reply, i64::try_from(offset).map_err(|_| libc::EINVAL));
        let ticket = match self.pending.register(request.unique(), reply) {
            Ok(ticket) => ticket,
            Err(reply) => return reply.error(Errno::EIO),
        };
        #[cfg(feature = "perf-counters")]
        let probe = perf::begin_read();
        #[cfg(feature = "perf-counters")]
        let dispatch = perf::timer(&perf::DISPATCH_NS);
        self.dispatch(move |d| {
            #[cfg(feature = "perf-counters")]
            drop(dispatch);
            d.submit(
                readers::Read {
                    ino,
                    fh,
                    offset,
                    size,
                },
                move |result| {
                    #[cfg(feature = "perf-counters")]
                    let _probe = probe;
                    let Some(reply) = ticket.take() else { return };
                    #[cfg(feature = "perf-counters")]
                    perf::add(&perf::REPLIES, 1);
                    #[cfg(feature = "perf-counters")]
                    let _reply = perf::timer(&perf::REPLY_NS);
                    match result {
                        Ok(bytes) => reply.data(bytes),
                        Err(error) => reply.error(Errno::from_i32(error)),
                    }
                },
            );
        });
    }

    fn write(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        offset: u64,
        data: &[u8],
        flags: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let offset = get!(reply, i64::try_from(offset).map_err(|_| libc::EINVAL));
        #[cfg(feature = "perf-counters")]
        let copy = perf::timer(&perf::COPY_NS);
        let data = get!(
            reply,
            owned_bytes(data, self.max_write as usize, libc::EFBIG)
        );
        #[cfg(feature = "perf-counters")]
        {
            drop(copy);
            perf::add(&perf::COPIED_BYTES, data.len() as u64);
        }
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            #[cfg(feature = "perf-counters")]
            let elapsed = perf::timer(&perf::WRITE_SYNC_NS);
            let n = get!(
                reply,
                session.write_file(
                    ino,
                    fh,
                    offset,
                    &data,
                    flags.contains(WriteFlags::FUSE_WRITE_CACHE)
                )
            );
            #[cfg(feature = "perf-counters")]
            drop(elapsed);
            reply.written(n);
        });
    }

    fn flush(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        _: LockOwner,
        reply: ReplyEmpty,
    ) {
        self.dispatch(move |d| {
            let session = get!(reply, d.shared());
            // May repeat after dup. Each completed core write already checkpointed.
            let h = get!(reply, session.file(ino, fh));
            get!(reply, session.fs.stat(h).map_err(errno));
            reply.ok();
        });
    }

    fn release(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            get!(reply, session.release_file(ino, fh));
            reply.ok();
        });
    }

    fn fsync(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            let h = get!(reply, session.file(ino, fh));
            #[cfg(feature = "perf-counters")]
            let elapsed = perf::timer(&perf::WRITE_SYNC_NS);
            get!(reply, session.fs.fsync(h).map_err(errno));
            #[cfg(feature = "perf-counters")]
            drop(elapsed);
            reply.ok();
        });
    }

    fn opendir(&self, _: &Request, INodeNo(ino): INodeNo, _: OpenFlags, reply: ReplyOpen) {
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            let fh = get!(reply, session.open_directory(ino));
            reply.opened(FileHandle(fh), FopenFlags::empty());
        });
    }

    fn readdir(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        self.dispatch(move |d| {
            let session = get!(reply, d.shared());
            // A cached directory snapshot would otherwise bypass the core's
            // shared-device failure check. Still allow releasedir to clean up.
            if matches!(session.fs.state(), JournalState::ReopenRequired { .. }) {
                return reply.error(Errno::EIO);
            }
            let dir = get!(reply, session.directory(ino, fh));
            let first = get!(reply, usize::try_from(offset).map_err(|_| libc::EINVAL));
            if first > dir.len() {
                return reply.error(Errno::EINVAL);
            }
            for (i, (ino, kind, name)) in dir.iter().enumerate().skip(first) {
                if reply.add(INodeNo(*ino), (i + 1) as u64, *kind, name) {
                    break;
                }
            }
            reply.ok();
        });
    }

    fn releasedir(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        _: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            get!(reply, session.directory(ino, fh));
            session.opens.remove(&fh);
            reply.ok();
        });
    }

    fn fsyncdir(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        FileHandle(fh): FileHandle,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.dispatch(move |d| {
            let mut session = get!(reply, d.exclusive());
            get!(reply, session.directory(ino, fh));
            get!(reply, session.fs.sync().map_err(errno));
            reply.ok();
        });
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        self.dispatch(move |d| {
            let session = get!(reply, d.shared());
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
        });
    }
}

#[cfg(test)]
mod tests;
