// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A one-file lower FUSE filesystem whose faults fire exactly once. Every
//! later call succeeds and is recorded, so an AstraFS retry could turn an
//! error into success. Test marks divide the trace into setup, the failing
//! request, new daemon calls and kernel cleanup. Only `stable` survives a
//! modeled power cut. A block lost by a failed flush stays visible but is
//! never persisted again unless it is rewritten, as with a page that Linux
//! marks clean after a writeback error.
use super::*;
use astrafs_core::BLOCK_SIZE;
use fuser::{
    BsdFileFlags, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, InitFlags, KernelConfig, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData,
    ReplyEmpty, ReplyEntry, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use nix::{
    libc,
    unistd::{getegid, geteuid},
};
use std::{
    ffi::OsStr,
    ops::Range,
    sync::{Arc, Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;

const B: u64 = BLOCK_SIZE as u64;

/// Journal blocks of one root, taken from an offline check of the seed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Region {
    pub(super) id: u32,
    pub(super) blocks: Range<u64>,
    pub(super) checkpoint: u64,
    pub(super) commit: u64,
    pub(super) payload: Range<u64>,
}

/// Derive every root's control and log locations from verified geometry.
/// A single-root image reports one region with ID 1.
pub(super) fn regions(image: &Path) -> Vec<Region> {
    astrafs_linux::fsck_volume(image)
        .unwrap()
        .iter()
        .map(|report| {
            let layout = report.inspection.layout;
            Region {
                id: layout.group().map_or(1, |g| g.id()),
                blocks: layout.checkpoint()..layout.data_range().end,
                checkpoint: layout.checkpoint(),
                commit: layout.commit_block(),
                payload: layout.payload_range(),
            }
        })
        .collect()
}

/// What a flush would make durable for one region with pending bytes. A
/// flush with none, such as a reopen fence or a caller sync, is clean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Barrier {
    Log,
    Publish,
    Install,
    Checkpoint,
    /// Unpublished home changes. No AstraFS barrier should produce this.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Call {
    Read {
        offset: u64,
    },
    Write {
        offset: u64,
        len: usize,
        cached: bool,
    },
    /// One entry per region with a pending change. Empty for a clean flush.
    Fsync(Vec<(u32, Barrier)>),
    Flush,
    Release,
    Mark(&'static str),
}

#[derive(Clone, Debug)]
pub(super) struct Event {
    pub(super) call: Call,
    pub(super) errno: Option<i32>,
    /// The one injected failure.
    pub(super) injected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fault {
    /// Reject the next page-cache write. Its bytes never reach the media.
    Writeback(i32),
    /// Reject the next uncached write. Its bytes never reach the media.
    Write(i32),
    /// Fail the next flush in which `group` reaches `barrier`. With `keep`,
    /// the pending bytes persist first. Otherwise they are lost.
    Flush {
        group: u32,
        barrier: Barrier,
        keep: bool,
    },
    /// Fail the next flush with nothing pending, once `group` has confirmed
    /// a checkpoint after arming. This excludes the reopen fence.
    CallerSync { group: u32 },
    /// Fail the next flush with nothing pending.
    Clean,
}

struct State {
    pending: Vec<u8>,
    stable: Vec<u8>,
    lost: Vec<bool>,
    published: Vec<bool>,
    regions: Vec<Region>,
    fault: Option<Fault>,
    confirmed: bool,
    armed: Option<Vec<u8>>,
    trace: Vec<Event>,
}

impl State {
    fn changed(&self, block: u64) -> bool {
        let range = (block * B) as usize..((block + 1) * B) as usize;
        !self.lost[block as usize] && self.pending[range.clone()] != self.stable[range]
    }

    fn classify(&self) -> Vec<(u32, Barrier)> {
        let mut out = Vec::new();
        for (i, r) in self.regions.iter().enumerate() {
            let any = |range: Range<u64>| range.into_iter().any(|b| self.changed(b));
            let homes = r.payload.end..r.blocks.end;
            let barrier = if self.changed(r.checkpoint) {
                Barrier::Checkpoint
            } else if self.changed(r.commit) {
                Barrier::Publish
            } else if self.published[i] && any(homes.clone()) {
                Barrier::Install
            } else if any(r.payload.clone()) && !any(homes) {
                Barrier::Log
            } else if any(r.blocks.clone()) {
                Barrier::Other
            } else {
                continue;
            };
            out.push((r.id, barrier));
        }
        out
    }

    fn persist(&mut self, barriers: &[(u32, Barrier)]) {
        for (i, r) in self.regions.iter().enumerate() {
            match barriers.iter().find(|(id, _)| *id == r.id) {
                Some((_, Barrier::Publish)) => self.published[i] = true,
                Some((_, Barrier::Checkpoint)) => self.published[i] = false,
                _ => {}
            }
        }
        for block in 0..self.lost.len() as u64 {
            if self.changed(block) {
                let range = (block * B) as usize..((block + 1) * B) as usize;
                self.stable[range.clone()].copy_from_slice(&self.pending[range]);
            }
        }
    }

    fn lose(&mut self) {
        for block in 0..self.lost.len() as u64 {
            if self.changed(block) {
                self.lost[block as usize] = true;
            }
        }
    }

    fn record(&mut self, call: Call, errno: Option<i32>, injected: bool) {
        self.trace.push(Event {
            call,
            errno,
            injected,
        });
    }
}

struct Server {
    state: Arc<Mutex<State>>,
    direct: bool,
}

impl Server {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn attr(&self, ino: u64) -> FileAttr {
        let len = self.state().pending.len() as u64;
        let dir = ino == 1;
        FileAttr {
            ino: INodeNo(ino),
            size: if dir { 0 } else { len },
            blocks: len / 512,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: if dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if dir { 0o700 } else { 0o600 },
            nlink: if dir { 2 } else { 1 },
            uid: geteuid().as_raw(),
            gid: getegid().as_raw(),
            rdev: 0,
            blksize: BLOCK_SIZE as u32,
            flags: 0,
        }
    }
}

impl Filesystem for Server {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> std::io::Result<()> {
        config
            .add_capabilities(InitFlags::FUSE_WRITEBACK_CACHE)
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
    }

    fn lookup(&self, _: &Request, INodeNo(parent): INodeNo, name: &OsStr, reply: ReplyEntry) {
        if parent == 1 && name == "image" {
            reply.entry(&Duration::ZERO, &self.attr(2), Generation(1));
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn getattr(&self, _: &Request, INodeNo(ino): INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        reply.attr(&Duration::ZERO, &self.attr(ino));
    }

    // Writeback can send timestamp updates with fsync. Never resize.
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
        if size.is_some() {
            return reply.error(Errno::EINVAL);
        }
        reply.attr(&Duration::ZERO, &self.attr(ino));
    }

    fn open(&self, _: &Request, _: INodeNo, _: OpenFlags, _: bool, reply: fuser::ReplyOpen) {
        // Direct I/O turns every daemon transfer into a request of its own.
        let flags = if self.direct {
            FopenFlags::FOPEN_DIRECT_IO
        } else {
            FopenFlags::empty()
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
        let mut state = self.state();
        state.record(Call::Read { offset }, None, false);
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let remaining = state.pending.get(start..).unwrap_or_default();
        reply.data(&remaining[..remaining.len().min(size as usize)]);
    }

    fn write(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        flags: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let mut state = self.state();
        let cached = flags.contains(WriteFlags::FUSE_WRITE_CACHE);
        let call = Call::Write {
            offset,
            len: data.len(),
            cached,
        };
        let reject = match state.fault {
            Some(Fault::Writeback(errno)) if cached => Some(errno),
            Some(Fault::Write(errno)) if !cached => Some(errno),
            _ => None,
        };
        if let Some(errno) = reject {
            state.fault = None;
            state.record(call, Some(errno), true);
            return reply.error(Errno::from_i32(errno));
        }
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let Some(end) = start
            .checked_add(data.len())
            .filter(|end| *end <= state.pending.len())
        else {
            state.record(call, Some(libc::EINVAL), false);
            return reply.error(Errno::EINVAL);
        };
        state.pending[start..end].copy_from_slice(data);
        // A rewritten block is dirty again, even after a failed flush.
        for block in start as u64 / B..(end as u64).div_ceil(B) {
            state.lost[block as usize] = false;
        }
        state.record(call, None, false);
        reply.written(data.len() as u32);
    }

    fn fsync(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        let mut state = self.state();
        let barriers = state.classify();
        let fire = match state.fault {
            Some(Fault::Flush {
                group,
                barrier,
                keep,
            }) if barriers.contains(&(group, barrier)) => Some(keep),
            Some(Fault::CallerSync { .. }) if barriers.is_empty() && state.confirmed => Some(false),
            Some(Fault::Clean) if barriers.is_empty() => Some(false),
            _ => None,
        };
        if let Some(keep) = fire {
            state.fault = None;
            if keep {
                state.persist(&barriers);
            } else {
                state.lose();
            }
            state.record(Call::Fsync(barriers), Some(libc::EIO), true);
            return reply.error(Errno::EIO);
        }
        if let Some(Fault::CallerSync { group }) = state.fault
            && barriers.contains(&(group, Barrier::Checkpoint))
        {
            state.confirmed = true;
        }
        state.persist(&barriers);
        state.record(Call::Fsync(barriers), None, false);
        reply.ok();
    }

    fn flush(&self, _: &Request, _: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        self.state().record(Call::Flush, None, false);
        reply.ok();
    }

    fn release(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        _: OpenFlags,
        _: Option<LockOwner>,
        _: bool,
        reply: ReplyEmpty,
    ) {
        self.state().record(Call::Release, None, false);
        reply.ok();
    }
}

/// A mounted lower filesystem. The session field drops before the
/// directory, so cleanup never recurses through a live mount.
pub(super) struct Lower {
    session: Option<fuser::BackgroundSession>,
    state: Arc<Mutex<State>>,
    dir: TempDir,
}

/// Everything the fixture retains after unmount.
pub(super) struct Record {
    pub(super) stable: Vec<u8>,
    pub(super) pending: Vec<u8>,
    /// Stable bytes when the fault was armed.
    pub(super) armed: Option<Vec<u8>>,
    pub(super) trace: Vec<Event>,
}

impl Lower {
    pub(super) fn start(seed: Vec<u8>, regions: &[Region], direct: bool) -> Self {
        assert!(seed.len().is_multiple_of(BLOCK_SIZE) && !regions.is_empty());
        let blocks = seed.len() / BLOCK_SIZE;
        let state = Arc::new(Mutex::new(State {
            stable: seed.clone(),
            pending: seed,
            lost: vec![false; blocks],
            published: vec![false; regions.len()],
            regions: regions.to_vec(),
            fault: None,
            confirmed: false,
            armed: None,
            trace: Vec::new(),
        }));
        let dir = tempfile::tempdir().unwrap();
        let mut config = fuser::Config::default();
        config.mount_options = vec![MountOption::NoDev, MountOption::NoSuid, MountOption::NoExec];
        let server = Server {
            state: state.clone(),
            direct,
        };
        let session = fuser::spawn_mount(server, dir.path(), &config).unwrap();
        Self {
            session: Some(session),
            state,
            dir,
        }
    }

    pub(super) fn image(&self) -> PathBuf {
        self.dir.path().join("image")
    }

    /// Snapshot the durable bytes, then arm at most one fault. A healthy
    /// control arms nothing but records the same mark and snapshot.
    pub(super) fn arm(&self, fault: Option<Fault>) {
        let mut state = self.state.lock().unwrap();
        assert!(state.fault.is_none() && state.armed.is_none(), "arm once");
        state.armed = Some(state.stable.clone());
        state.fault = fault;
        state.record(Call::Mark("armed"), None, false);
    }

    pub(super) fn mark(&self, label: &'static str) {
        self.state
            .lock()
            .unwrap()
            .record(Call::Mark(label), None, false);
    }

    /// Whether the armed fault has fired.
    pub(super) fn fired(&self) -> bool {
        self.state.lock().unwrap().trace.iter().any(|e| e.injected)
    }

    /// The bytes that would survive a power cut now.
    pub(super) fn durable(&self) -> Vec<u8> {
        self.state.lock().unwrap().stable.clone()
    }

    pub(super) fn stop(mut self) -> Record {
        self.session.take().unwrap().umount_and_join().unwrap();
        let state = self.state.lock().unwrap();
        Record {
            stable: state.stable.clone(),
            pending: state.pending.clone(),
            armed: state.armed.clone(),
            trace: state.trace.clone(),
        }
    }
}

impl Record {
    pub(super) fn at(&self, label: &'static str) -> usize {
        self.trace
            .iter()
            .position(|e| e.call == Call::Mark(label))
            .unwrap_or_else(|| panic!("no mark {label:?}"))
    }

    /// Events strictly between two marks.
    pub(super) fn between(&self, from: &'static str, to: &'static str) -> &[Event] {
        &self.trace[self.at(from) + 1..self.at(to)]
    }

    pub(super) fn injected(&self) -> Option<usize> {
        self.trace.iter().position(|e| e.injected)
    }
}

pub(super) fn count(events: &[Event], f: impl Fn(&Call) -> bool) -> usize {
    events.iter().filter(|e| f(&e.call)).count()
}

pub(super) fn is_data(call: &Call) -> bool {
    matches!(
        call,
        Call::Read { .. } | Call::Write { .. } | Call::Fsync(_)
    )
}

pub(super) fn is_write(call: &Call) -> bool {
    matches!(call, Call::Write { .. })
}

pub(super) fn is_fsync(call: &Call) -> bool {
    matches!(call, Call::Fsync(_))
}

pub(super) fn block(bytes: &[u8], n: u64) -> &[u8] {
    &bytes[(n * B) as usize..((n + 1) * B) as usize]
}

/// A restart view predicted from durable bytes alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Old,
    Redo,
    Installed,
}

/// Predict each region's restart view before AstraFS reads the survivor.
pub(super) fn predict(regions: &[Region], before: &[u8], after: &[u8]) -> Vec<Outcome> {
    regions
        .iter()
        .map(|r| {
            let moved = |n| block(before, n) != block(after, n);
            if moved(r.checkpoint) {
                Outcome::Installed
            } else if moved(r.commit) {
                Outcome::Redo
            } else {
                // Unpublished log bytes may persist. They must not matter.
                assert!(
                    (r.payload.end..r.blocks.end).all(|n| !moved(n)),
                    "home block changed without a commit in region {}",
                    r.id
                );
                Outcome::Old
            }
        })
        .collect()
}
