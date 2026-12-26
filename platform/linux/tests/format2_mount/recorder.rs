// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A file system below the image: one file in memory that records each write and
//! each flush of the server in order. A power cut is a place in that log. What was
//! flushed before it is there, and of everything after the last flush any part.

use super::Rng;
use astrafs_core::{BLOCK_SIZE, Block};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner,
    MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyWrite,
    Request, WriteFlags,
};
use nix::unistd::{getegid, geteuid};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, UNIX_EPOCH},
};
use tempfile::TempDir;

#[derive(Clone)]
pub enum Event {
    Write(usize, Box<Block>),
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
    /// Every read of this block, until another fault is armed.
    Read {
        block: usize,
    },
}

#[derive(Default)]
struct Media {
    first: Vec<Block>,
    now: Vec<Block>,
    log: Vec<Event>,
    fault: Option<Fault>,
}

impl Media {
    fn fails(&mut self, write: bool) -> bool {
        let skip = match &mut self.fault {
            Some(Fault::Write { skip }) if write => skip,
            Some(Fault::Flush { skip }) if !write => skip,
            _ => return false,
        };
        if *skip == 0 {
            self.fault = None;
            return true;
        }
        *skip -= 1;
        false
    }
}

struct Server(Arc<Mutex<Media>>);

fn lock(media: &Mutex<Media>) -> MutexGuard<'_, Media> {
    media.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Server {
    fn attr(&self, ino: u64) -> FileAttr {
        let dir = ino == 1;
        let size = if dir {
            0
        } else {
            lock(&self.0).now.len() * BLOCK_SIZE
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

    fn open(&self, _: &Request, _: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        // Every transfer of the server becomes a request of its own.
        reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO);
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
        let media = lock(&self.0);
        if let Some(Fault::Read { block }) = media.fault
            && (offset as usize..offset as usize + size as usize).contains(&(block * BLOCK_SIZE))
        {
            return reply.error(Errno::EIO);
        }
        let bytes = media.now.as_flattened();
        let start = (offset as usize).min(bytes.len());
        reply.data(&bytes[start..(start + size as usize).min(bytes.len())]);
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
        let mut media = lock(&self.0);
        let at = offset as usize / BLOCK_SIZE;
        let Ok(block) = <&Block>::try_from(data) else {
            return reply.error(Errno::EINVAL);
        };
        if !(offset as usize).is_multiple_of(BLOCK_SIZE) || at >= media.now.len() {
            return reply.error(Errno::EINVAL);
        }
        if media.fails(true) {
            return reply.error(Errno::EIO);
        }
        media.now[at] = *block;
        media.log.push(Event::Write(at, Box::new(*block)));
        reply.written(data.len() as u32);
    }

    fn fsync(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        let mut media = lock(&self.0);
        if media.fails(false) {
            return reply.error(Errno::EIO);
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
        let media = Arc::new(Mutex::new(Media {
            first: blocks.to_vec(),
            now: blocks.to_vec(),
            ..Media::default()
        }));
        let dir = tempfile::tempdir().unwrap();
        let mut config = fuser::Config::default();
        config.mount_options = vec![MountOption::NoDev, MountOption::NoSuid, MountOption::NoExec];
        let session = fuser::spawn_mount(Server(media.clone()), dir.path(), &config).unwrap();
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

    pub fn arm(&self, fault: Fault) {
        lock(&self.media).fault = Some(fault);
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
