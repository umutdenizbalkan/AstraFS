// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A file system below the image: one file, in memory or on disk, that records each write and
//! each flush of the server in order. A power cut is a place in that log. What was
//! flushed before it is there, and of everything after the last flush any part.

use super::Rng;
use astrafs_core::{BLOCK_SIZE, Block};
use fuser::{
    BsdFileFlags, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use nix::unistd::{getegid, geteuid};
use std::{
    ffi::OsStr,
    fs::File,
    ops::Range,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;

#[derive(Clone)]
pub enum Event {
    Write(usize, Box<Block>),
    Flush,
}

/// One request of the server for one block, or its flush, in the order of arrival. A
/// failed one is here, too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Read(usize),
    Write(usize),
    Flush,
}

/// The next write or flush after `skip` others fails. A failed one leaves nothing.
#[derive(Clone, Copy, Debug)]
pub enum Fault {
    Write {
        skip: usize,
    },
    Flush {
        skip: usize,
    },
    /// The same for a write, and the reason is a full device.
    #[allow(dead_code)]
    Space {
        skip: usize,
    },
    /// Every read of this block, until another fault is armed.
    Read {
        block: usize,
    },
    /// Every read of one of these blocks gets no answer until [`Recorder::release`]. All
    /// other requests go on.
    #[allow(dead_code)]
    Hold {
        block: usize,
        count: usize,
    },
}

/// Where the bytes are.
enum Place {
    Memory(Vec<Block>),
    /// A large image with holes, written in place.
    File(File, usize),
}

impl Place {
    fn blocks(&self) -> usize {
        match self {
            Self::Memory(all) => all.len(),
            Self::File(_, blocks) => *blocks,
        }
    }

    fn read(&self, from: Range<usize>) -> std::io::Result<Vec<u8>> {
        match self {
            Self::Memory(all) => Ok(all.as_flattened()[from].to_vec()),
            Self::File(file, _) => {
                let mut out = vec![0; from.len()];
                file.read_exact_at(&mut out, from.start as u64)?;
                Ok(out)
            }
        }
    }

    fn write(&mut self, at: usize, block: &Block) -> std::io::Result<()> {
        match self {
            Self::Memory(all) => all[at] = *block,
            Self::File(file, _) => file.write_all_at(block, (at * BLOCK_SIZE) as u64)?,
        }
        Ok(())
    }
}

struct Media {
    first: Vec<Block>,
    now: Place,
    log: Vec<Event>,
    trace: Vec<Op>,
    fault: Option<Fault>,
    /// Reads without an answer.
    held: Vec<(Range<usize>, ReplyData)>,
}

impl Media {
    fn fails(&mut self, write: bool) -> Option<Errno> {
        let (skip, error) = match &mut self.fault {
            Some(Fault::Write { skip }) if write => (skip, Errno::EIO),
            Some(Fault::Space { skip }) if write => (skip, Errno::ENOSPC),
            Some(Fault::Flush { skip }) if !write => (skip, Errno::EIO),
            _ => return None,
        };
        if *skip == 0 {
            self.fault = None;
            return Some(error);
        }
        *skip -= 1;
        None
    }

    fn answer(&self, bytes: Range<usize>, reply: ReplyData) {
        let end = self.now.blocks() * BLOCK_SIZE;
        match self.now.read(bytes.start.min(end)..bytes.end.min(end)) {
            Ok(bytes) => reply.data(&bytes),
            Err(_) => reply.error(Errno::EIO),
        }
    }
}

struct Server {
    media: Arc<Mutex<Media>>,
    /// The kernel keeps the writes, and they come with the next flush.
    cached: bool,
}

fn lock(media: &Mutex<Media>) -> MutexGuard<'_, Media> {
    media.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Server {
    fn attr(&self, ino: u64) -> FileAttr {
        let dir = ino == 1;
        let size = if dir {
            0
        } else {
            lock(&self.media).now.blocks() * BLOCK_SIZE
        };
        FileAttr {
            ino: INodeNo(ino),
            size: size as u64,
            blocks: size as u64 / 512,
            atime: UNIX_EPOCH,
            // The server compares these. They never change, as for one writer.
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: if dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if dir { 0o700 } else { 0o600 },
            nlink: 1 + u32::from(dir),
            uid: geteuid().as_raw(),
            gid: getegid().as_raw(),
            rdev: 0,
            blksize: BLOCK_SIZE as u32,
            flags: 0,
        }
    }
}

const TTL: Duration = Duration::ZERO;

impl Filesystem for Server {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        if self.cached {
            let wanted = config.add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE);
            wanted.map_err(|_| std::io::Error::from(std::io::ErrorKind::Unsupported))?;
        }
        Ok(())
    }

    fn lookup(&self, _: &Request, _: INodeNo, name: &OsStr, reply: ReplyEntry) {
        if name == "image" {
            reply.entry(&TTL, &self.attr(2), Generation(1));
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn getattr(&self, _: &Request, INodeNo(ino): INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        reply.attr(&TTL, &self.attr(ino));
    }

    /// Kept writes bring their times with the flush.
    fn setattr(
        &self,
        _: &Request,
        INodeNo(ino): INodeNo,
        _: Option<u32>,
        _: Option<u32>,
        _: Option<u32>,
        size: Option<u64>,
        _: Option<TimeOrNow>,
        _: Option<TimeOrNow>,
        _: Option<SystemTime>,
        _: Option<FileHandle>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<BsdFileFlags>,
        _: bool,
        reply: ReplyAttr,
    ) {
        if size.is_some() || !self.cached {
            return reply.error(Errno::EINVAL);
        }
        reply.attr(&TTL, &self.attr(ino));
    }

    fn open(&self, _: &Request, _: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        let flags = if self.cached {
            FopenFlags::empty()
        } else {
            // Every transfer of the server becomes a request of its own.
            FopenFlags::FOPEN_DIRECT_IO
        };
        reply.opened(FileHandle(0), flags);
    }

    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let mut media = lock(&self.media);
        let first = offset as usize / BLOCK_SIZE;
        let last = (offset as usize + size as usize).div_ceil(BLOCK_SIZE);
        media.trace.extend((first..last).map(Op::Read));
        let bytes = offset as usize..offset as usize + size as usize;
        if let Some(Fault::Hold { block, count }) = media.fault
            && first < block + count
            && block < last
        {
            return media.held.push((bytes, reply));
        }
        if let Some(Fault::Read { block }) = media.fault
            && (first..last).contains(&block)
        {
            return reply.error(Errno::EIO);
        }
        media.answer(bytes, reply);
    }

    fn write(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let mut media = lock(&self.media);
        let at = offset as usize / BLOCK_SIZE;
        let (blocks, rest) = data.as_chunks::<BLOCK_SIZE>();
        let whole = (offset as usize).is_multiple_of(BLOCK_SIZE) && rest.is_empty();
        if !whole || at + blocks.len() > media.now.blocks() {
            return reply.error(Errno::EINVAL);
        }
        assert!(self.cached || blocks.len() == 1);
        // A request of several blocks fails as one.
        for i in 0..blocks.len() {
            media.trace.push(Op::Write(at + i));
            if let Some(error) = media.fails(true) {
                return reply.error(error);
            }
        }
        for (i, block) in blocks.iter().enumerate() {
            if media.now.write(at + i, block).is_err() {
                return reply.error(Errno::EIO);
            }
            media.log.push(Event::Write(at + i, Box::new(*block)));
        }
        reply.written(data.len() as u32);
    }

    fn fsync(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        let mut media = lock(&self.media);
        media.trace.push(Op::Flush);
        if let Some(error) = media.fails(false) {
            return reply.error(error);
        }
        media.log.push(Event::Flush);
        reply.ok();
    }

    fn flush(&self, _: &Request, _: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }
}

pub struct Recorder {
    session: Option<fuser::BackgroundSession>,
    media: Arc<Mutex<Media>>,
    dir: TempDir,
}

impl Recorder {
    /// Begin with the bytes of `image`.
    pub fn start(image: &Path) -> Self {
        let bytes = std::fs::read(image).unwrap();
        let (blocks, rest) = bytes.as_chunks::<BLOCK_SIZE>();
        assert!(rest.is_empty());
        Self::serve(blocks.to_vec(), Place::Memory(blocks.to_vec()), false)
    }

    /// The same, and the kernel keeps the writes until a flush. An error of one then comes
    /// late, as on a disk.
    #[allow(dead_code)]
    pub fn cached(image: &Path) -> Self {
        let bytes = std::fs::read(image).unwrap();
        let blocks = bytes.as_chunks::<BLOCK_SIZE>().0.to_vec();
        Self::serve(blocks.clone(), Place::Memory(blocks), true)
    }

    /// Serve `image` itself, without a copy. Writes go to it. It takes no memory for the
    /// blocks that nobody asks for, and its log has no beginning, so it cannot be cut.
    #[allow(dead_code)]
    pub fn over(image: &Path) -> Self {
        let file = File::options().read(true).write(true).open(image).unwrap();
        let size = file.metadata().unwrap().len() as usize;
        assert!(size.is_multiple_of(BLOCK_SIZE));
        Self::serve(Vec::new(), Place::File(file, size / BLOCK_SIZE), false)
    }

    fn serve(first: Vec<Block>, now: Place, cached: bool) -> Self {
        let media = Arc::new(Mutex::new(Media {
            first,
            now,
            log: Vec::new(),
            trace: Vec::new(),
            fault: None,
            held: Vec::new(),
        }));
        let dir = tempfile::tempdir().unwrap();
        let mut config = fuser::Config::default();
        config.mount_options = vec![MountOption::NoDev, MountOption::NoSuid, MountOption::NoExec];
        let server = Server {
            media: media.clone(),
            cached,
        };
        let session = fuser::spawn_mount(server, dir.path(), &config).unwrap();
        Self {
            session: Some(session),
            media,
            dir,
        }
    }

    pub fn image(&self) -> PathBuf {
        self.dir.path().join("image")
    }

    /// Events so far.
    pub fn len(&self) -> usize {
        lock(&self.media).log.len()
    }

    /// The medium changes one block by itself. No event tells.
    pub fn change(&self, block: usize, f: impl FnOnce(&mut Block)) {
        let mut media = lock(&self.media);
        let from = block * BLOCK_SIZE;
        let bytes = media.now.read(from..from + BLOCK_SIZE).unwrap();
        let mut page: Block = bytes.try_into().unwrap();
        f(&mut page);
        media.now.write(block, &page).unwrap();
    }

    pub fn arm(&self, fault: Fault) {
        lock(&self.media).fault = Some(fault);
    }

    /// End a [`Fault::Hold`]. The newest read gets its answer first.
    #[allow(dead_code)]
    pub fn release(&self) {
        let mut media = lock(&self.media);
        media.fault = None;
        while let Some((bytes, reply)) = media.held.pop() {
            media.answer(bytes, reply);
        }
    }

    /// Reads that wait for [`Recorder::release`].
    #[allow(dead_code)]
    pub fn held(&self) -> usize {
        lock(&self.media).held.len()
    }

    /// Everything that the server asked for so far.
    #[allow(dead_code)]
    pub fn trace(&self) -> Vec<Op> {
        lock(&self.media).trace.clone()
    }

    /// Whether the fault has happened.
    pub fn fired(&self) -> bool {
        lock(&self.media).fault.is_none()
    }

    pub fn writes_and_flushes(&self, from: usize) -> (usize, usize) {
        let media = lock(&self.media);
        let log = &media.log[from..];
        let flushes = log.iter().filter(|e| matches!(e, Event::Flush)).count();
        (log.len() - flushes, flushes)
    }

    /// Unmount, and keep the log.
    pub fn stop(mut self) -> Log {
        self.session.take().unwrap().umount_and_join().unwrap();
        let mut media = lock(&self.media);
        Log {
            first: std::mem::take(&mut media.first),
            events: std::mem::take(&mut media.log),
        }
    }
}

pub struct Log {
    first: Vec<Block>,
    pub events: Vec<Event>,
}

impl Log {
    /// The image after a power cut behind the first `cut` events. `keep` is how many
    /// of four unflushed writes survive on average.
    pub fn cut(&self, cut: usize, keep: usize, rng: &mut Rng, image: &Path) {
        assert!(!self.first.is_empty(), "an image served in place");
        let mut blocks = self.first.clone();
        let done = &self.events[..cut];
        let flushed = done.iter().rposition(|e| matches!(e, Event::Flush));
        for (i, event) in done.iter().enumerate() {
            if let Event::Write(at, block) = event
                && (flushed.is_some_and(|f| i < f) || rng.below(4) < keep)
            {
                blocks[*at] = **block;
            }
        }
        std::fs::write(image, blocks.as_flattened()).unwrap();
    }
}
