// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One FUSE session per mounted root, with parallel reads and exclusive local mutations.
mod callbacks;
mod groups;
pub use groups::mount_groups;
mod readers;

use crate::{Image, Workspace, operation_error, workspace::OPEN_LIMIT};
use astrafs_core::{
    AllocError, BLOCK_SIZE, Inode, InodeId, InodeKind, MetadataError as Meta, ReadBlocks,
    RecoveryError,
    fs::{Access, FileError as Error, FileSystem, Handle},
    journal::{JournalError, JournalState, MAX_UPDATES, Phase},
};
use fuser::{FileAttr, FileType, INodeNo, MountOption};
use nix::{
    libc,
    unistd::{getegid, geteuid},
};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    time::UNIX_EPOCH,
};

type Fs<'d, 'a> = FileSystem<'d, 'a, Image, MAX_UPDATES>;
type Result<T> = std::result::Result<T, i32>;
type Directory = Vec<(u64, FileType, OsString)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheMode {
    WriteThrough,
    Writeback,
}

/// Run in the foreground until the owner unmounts. Writable reopen may replay
/// a pending log. Validate the mountpoint before allowing any such write.
pub fn mount(path: &Path, directory: &Path, cache: CacheMode) -> io::Result<()> {
    mount_selected(path, directory, cache, None)
}

/// Mount just one root. Keep the whole image exclusively locked until unmount.
pub fn mount_group(path: &Path, directory: &Path, cache: CacheMode, id: u32) -> io::Result<()> {
    mount_selected(path, directory, cache, Some(id))
}

fn mount_selected(
    path: &Path,
    directory: &Path,
    cache: CacheMode,
    group: Option<u32>,
) -> io::Result<()> {
    let dir = mountpoint(path, directory)?;
    let mut image = Image::open(path)?;
    older_format(&mut image)?;
    let mut work = Workspace::default();
    let session = match group {
        None => work.reopen(&mut image),
        Some(id) => work.reopen_group(&mut image, id),
    };
    let fs = session.map_err(|err| reopen_error(err, group))?;
    serve(fs, cache, |server, config| {
        fuser::mount(server, &dir, config)
    })
}

pub(crate) fn mountpoint(path: &Path, directory: &Path) -> io::Result<std::path::PathBuf> {
    let dir = directory.canonicalize()?;
    let meta = dir.metadata()?;
    if !meta.is_dir()
        || meta.uid() != geteuid().as_raw()
        || path.canonicalize()?.starts_with(&dir)
        || fs::read_dir(&dir)?.next().is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "use an empty directory owned by the mounting user, separate from the image",
        ));
    }
    fs::metadata("/dev/fuse")
        .map_err(|e| io::Error::new(e.kind(), format!("cannot access /dev/fuse: {e}")))?;
    Ok(dir)
}

/// Refuse a format 2 image before anything reads it as an older one.
fn older_format<D: ReadBlocks<Error = io::Error>>(image: &mut D) -> io::Result<()> {
    if crate::format2::detect(image)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a format 2 image is experimental and mounts only with --experimental-format2",
        ));
    }
    Ok(())
}

fn reopen_error(err: Error<io::Error>, group: Option<u32>) -> io::Error {
    match err {
        Error::Journal(JournalError::Volume(astrafs_core::Error::InvalidHeader {
            reason: astrafs_core::DecodeError::UnsupportedVersion(1),
            ..
        })) if group.is_none() => io::Error::new(
            io::ErrorKind::InvalidInput,
            "grouped volumes require --group ID. Use inspect to list the groups",
        ),
        Error::Journal(JournalError::WrongGroup) => {
            io::Error::new(io::ErrorKind::InvalidInput, "no such storage group")
        }
        Error::Recovery(RecoveryError::RejectedSnapshot) => io::Error::new(
            io::ErrorKind::InvalidInput,
            "mount requires two data slots in addition to the catalog and file sizes within signed 64-bit offsets",
        ),
        other => operation_error(other),
    }
}

fn serve(
    mut fs: Fs<'_, '_>,
    cache: CacheMode,
    start: impl FnOnce(callbacks::Server, &fuser::Config) -> io::Result<()>,
) -> io::Result<()> {
    let adapter = Adapter::new(&mut fs, cache)?;
    let mut config = fuser::Config::default();
    config.n_threads = Some(1);
    config.mount_options = vec![
        MountOption::FSName("astrafs".into()),
        MountOption::DefaultPermissions,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoExec,
        MountOption::NoAtime,
        MountOption::RW,
    ];
    readers::run(adapter, |dispatcher| {
        callbacks::run(dispatcher, |server| start(server, &config))
    })?;
    // Preserve the first failed phase at shutdown. A generic sync on this
    // session would only report ReopenRequired, hiding an ambiguous commit.
    if let JournalState::ReopenRequired { phase } = fs.state() {
        let outcome = match phase {
            Phase::Publish => "The commit outcome is unknown.",
            Phase::Install | Phase::Checkpoint => "The commit was already published.",
            Phase::SharedDevice => "Another group failed. Check all groups before retrying.",
            _ => "The session stopped.",
        };
        return Err(io::Error::other(format!(
            "Backing I/O failed during {phase:?}. {outcome} Inspect a copy before retrying."
        )));
    }
    fs.sync().map_err(operation_error)
}

fn errno(e: Error<io::Error>) -> i32 {
    use libc::*;
    match e {
        Error::Metadata(m) => match m {
            Meta::InodeNotFound | Meta::EntryNotFound => ENOENT,
            Meta::AlreadyExists => EEXIST,
            Meta::NotDirectory => ENOTDIR,
            Meta::NotFile => EISDIR,
            Meta::DirectoryNotEmpty => ENOTEMPTY,
            Meta::DirectoryCycle | Meta::InvalidName => EINVAL,
            Meta::NameTooLong => ENAMETOOLONG,
            Meta::LinkOverflow => EMLINK,
            Meta::OffsetOverflow => EFBIG,
            Meta::InodesFull
            | Meta::MappingsFull
            | Meta::EntriesFull
            | Meta::IdExhausted
            | Meta::Index(_)
            | Meta::Space(AllocError::NoSpace | AllocError::TableFull) => ENOSPC,
            _ => EIO,
        },
        Error::OffsetOverflow | Error::Journal(JournalError::Full) => EFBIG,
        Error::Journal(JournalError::CatalogFull) => ENOSPC,
        Error::Journal(JournalError::Io { source, .. }) => match source.raw_os_error() {
            Some(ENOSPC) => ENOSPC,
            Some(EDQUOT) => EDQUOT,
            _ => EIO,
        },
        Error::HandlesFull | Error::HandleExhausted => EMFILE,
        Error::AccessDenied | Error::InvalidHandle => EBADF,
        _ => EIO,
    }
}

fn id(ino: u64) -> Result<InodeId> {
    InodeId::new(ino).ok_or(libc::ESTALE)
}

fn access(flags: i32) -> Result<Access> {
    match flags & libc::O_ACCMODE {
        libc::O_RDONLY => Ok(Access::Read),
        libc::O_WRONLY => Ok(Access::Write),
        libc::O_RDWR => Ok(Access::ReadWrite),
        _ => Err(libc::EINVAL),
    }
}

fn kind(inode: Inode) -> FileType {
    match inode.kind {
        InodeKind::Directory { .. } => FileType::Directory,
        InodeKind::File => FileType::RegularFile,
    }
}

struct Lookup<'a> {
    count: u64,
    // One pin per referenced regular inode, independent of user opens.
    pin: Option<Handle<'a>>,
}

enum Open<'a> {
    File(Handle<'a>),
    Directory(Directory),
}

struct Adapter<'s, 'd, 'a> {
    fs: &'s mut Fs<'d, 'a>,
    cache: CacheMode,
    max_write: u32,
    lookups: BTreeMap<u64, Lookup<'a>>,
    opens: BTreeMap<u64, (u64, Open<'a>)>,
    last_handle: u64,
}

impl<'s, 'd, 'a> Adapter<'s, 'd, 'a> {
    fn new(fs: &'s mut Fs<'d, 'a>, cache: CacheMode) -> io::Result<Self> {
        // Reserve the catalog and one extra data block for a misaligned start.
        let blocks = fs.layout().data_capacity().saturating_sub(1).min(32);
        if blocks == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "mount requires two data slots in addition to the catalog",
            ));
        }
        Ok(Self {
            fs,
            cache,
            max_write: (blocks * BLOCK_SIZE) as u32,
            lookups: BTreeMap::new(),
            opens: BTreeMap::new(),
            last_handle: 0,
        })
    }

    fn attr(&self, ino: u64) -> Result<FileAttr> {
        let node = match self.fs.inode(id(ino)?) {
            Ok(node) => node,
            // Removed directories have no data. Preserve their attributes
            // while the kernel still knows the ID. IDs are never recycled.
            Err(Error::Metadata(Meta::InodeNotFound))
                if self.lookups.get(&ino).is_some_and(|l| l.pin.is_none())
                    || self
                        .opens
                        .values()
                        .any(|(i, h)| *i == ino && matches!(h, Open::Directory(_))) =>
            {
                Inode {
                    id: id(ino)?,
                    kind: InodeKind::Directory { parent: None },
                    links: 0,
                    size_bytes: 0,
                    allocated_blocks: 0,
                }
            }
            Err(e) => return Err(errno(e)),
        };
        let directory = kind(node) == FileType::Directory;
        if node.size_bytes > i64::MAX as u64 {
            return Err(libc::EOVERFLOW);
        }
        let nlink = if directory && node.links != 0 {
            let mut n = 2;
            for entry in self.fs.entries(node.id).map_err(errno)? {
                if kind(self.fs.inode(entry.target()).map_err(errno)?) == FileType::Directory {
                    n += 1;
                }
            }
            n
        } else {
            node.links.try_into().map_err(|_| libc::EOVERFLOW)?
        };
        Ok(FileAttr {
            ino: INodeNo(ino),
            kind: kind(node),
            size: node.size_bytes,
            nlink,
            blocks: node.allocated_blocks * (BLOCK_SIZE as u64 / 512),
            perm: if directory { 0o700 } else { 0o600 },
            uid: geteuid().as_raw(),
            gid: getegid().as_raw(),
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            rdev: 0,
            blksize: BLOCK_SIZE as u32,
            flags: 0,
        })
    }

    // Bound retained directory tombstones as well as active names.
    fn reserve_lookup(&self) -> Result<()> {
        if self.lookups.len() >= 1024 {
            Err(libc::ENFILE)
        } else {
            Ok(())
        }
    }

    fn remember(&mut self, node: InodeId) -> Result<FileAttr> {
        let attr = self.attr(node.get())?;
        if let Some(entry) = self.lookups.get_mut(&node.get()) {
            entry.count = entry.count.checked_add(1).ok_or(libc::EOVERFLOW)?;
        } else {
            self.reserve_lookup()?;
            let pin = if attr.kind == FileType::RegularFile {
                Some(self.fs.open_inode(node, Access::ReadWrite).map_err(errno)?)
            } else {
                None
            };
            self.lookups.insert(node.get(), Lookup { count: 1, pin });
        }
        Ok(attr)
    }

    fn forget_refs(&mut self, ino: u64, n: u64) {
        if let Some(l) = self.lookups.get_mut(&ino) {
            l.count = l.count.saturating_sub(n);
            if l.count == 0 {
                if let Some(pin) = l.pin {
                    // Capacity is reserved for last close. An I/O-poisoned
                    // session rejects further use until the next mount.
                    let _ = self.fs.close(pin);
                }
                self.lookups.remove(&ino);
            }
        }
    }

    fn reserve_handle(&mut self) -> Result<u64> {
        if self.opens.len() >= OPEN_LIMIT {
            return Err(libc::EMFILE);
        }
        self.last_handle = self.last_handle.checked_add(1).ok_or(libc::EMFILE)?;
        Ok(self.last_handle)
    }

    fn open_file(&mut self, ino: u64, flags: i32) -> Result<u64> {
        let fh = self.reserve_handle()?;
        let h = self
            .fs
            .open_inode(id(ino)?, access(flags)?)
            .map_err(errno)?;
        self.opens.insert(fh, (ino, Open::File(h)));
        Ok(fh)
    }

    fn create_file(&mut self, parent: u64, name: &OsStr, flags: i32) -> Result<(FileAttr, u64)> {
        self.reserve_lookup()?;
        // The create reply grants both an open and an independent lookup.
        // The exclusive session guard keeps this preflight valid through
        // both opens, even at the end of the serial number space.
        self.fs.check_handle_capacity(2).map_err(errno)?;
        let fh = self.reserve_handle()?;
        let h = self
            .fs
            .create(id(parent)?, name.as_bytes(), access(flags)?)
            .map_err(errno)?;
        let node = self.fs.stat(h).map_err(errno)?.id;
        let attr = self.remember(node)?;
        self.opens.insert(fh, (node.get(), Open::File(h)));
        Ok((attr, fh))
    }

    fn link_file(&mut self, parent: InodeId, name: &OsStr, target: InodeId) -> Result<FileAttr> {
        if let Some(entry) = self.lookups.get(&target.get()) {
            entry.count.checked_add(1).ok_or(libc::EOVERFLOW)?;
        } else {
            self.reserve_lookup()?;
            self.fs.check_handle_capacity(1).map_err(errno)?;
        }
        self.fs
            .link(parent, name.as_bytes(), target)
            .map_err(errno)?;
        self.remember(target)
    }

    fn file(&self, ino: u64, fh: u64) -> Result<Handle<'a>> {
        match self.opens.get(&fh) {
            Some((i, Open::File(h))) if *i == ino => Ok(*h),
            _ => Err(libc::EBADF),
        }
    }

    fn directory(&self, ino: u64, fh: u64) -> Result<&Directory> {
        match self.opens.get(&fh) {
            Some((i, Open::Directory(dir))) if *i == ino => Ok(dir),
            _ => Err(libc::EBADF),
        }
    }

    fn open_directory(&mut self, ino: u64) -> Result<u64> {
        let fh = self.reserve_handle()?;
        let node = self.fs.inode(id(ino)?).map_err(errno)?;
        let InodeKind::Directory { parent } = node.kind else {
            return Err(libc::ENOTDIR);
        };
        // Snapshot names and cookies so concurrent namespace edits between
        // readdir calls cannot move an unrelated entry past the cursor.
        let mut entries = vec![
            (ino, FileType::Directory, ".".into()),
            (
                parent.unwrap_or(node.id).get(),
                FileType::Directory,
                "..".into(),
            ),
        ];
        for e in self.fs.entries(node.id).map_err(errno)? {
            let child = self.fs.inode(e.target()).map_err(errno)?;
            entries.push((
                child.id.get(),
                kind(child),
                OsStr::from_bytes(e.name()).to_owned(),
            ));
        }
        self.opens.insert(fh, (ino, Open::Directory(entries)));
        Ok(fh)
    }

    fn release_file(&mut self, ino: u64, fh: u64) -> Result<()> {
        let h = self.file(ino, fh)?;
        self.fs.close(h).map_err(errno)?;
        self.opens.remove(&fh);
        Ok(())
    }

    fn resize(&mut self, ino: u64, fh: Option<u64>, size: u64) -> Result<()> {
        if size > i64::MAX as u64 {
            return Err(libc::EFBIG);
        }
        if let Some(fh) = fh {
            let h = self.file(ino, fh)?;
            self.fs.truncate(h, size).map_err(errno)
        } else {
            let tmp = self.fs.open_inode(id(ino)?, Access::Write).map_err(errno)?;
            let result = self.fs.truncate(tmp, size);
            let close = self.fs.close(tmp);
            result.and(close).map_err(errno)
        }
    }

    fn read_file<'b>(
        &self,
        request: readers::Read,
        buffers: &'b mut readers::Buffers,
    ) -> Result<&'b [u8]> {
        let readers::Read {
            ino,
            fh,
            offset,
            size,
        } = request;
        let readers::Buffers { scratch, data } = buffers;
        let h = self.file(ino, fh)?;
        let offset = offset.try_into().map_err(|_| libc::EINVAL)?;
        if size > 1024 * 1024 {
            return Err(libc::EINVAL);
        }
        // Reuse initialized memory. Only the prefix filled by a successful
        // core read is ever returned, including on short reads at EOF.
        let size = size as usize;
        data.try_reserve_exact(size.saturating_sub(data.len()))
            .map_err(|_| libc::ENOMEM)?;
        data.resize(size, 0);
        #[cfg(feature = "perf-counters")]
        let mut read = |h| crate::perf::read(self.fs, h, offset, data, scratch);
        #[cfg(not(feature = "perf-counters"))]
        let mut read = |h| self.fs.read_at_shared(h, offset, data, scratch);
        let n = match read(h) {
            // The kernel can fill a partial page through a write-only open.
            Err(Error::AccessDenied) if self.cache == CacheMode::Writeback => {
                let pin = self.pin(ino)?;
                read(pin)
            }
            other => other,
        }
        .map_err(errno)?;
        Ok(&data[..n])
    }

    fn pin(&self, ino: u64) -> Result<Handle<'a>> {
        self.lookups
            .get(&ino)
            .and_then(|l| l.pin)
            .ok_or(libc::ESTALE)
    }

    fn write_file(
        &mut self,
        ino: u64,
        fh: u64,
        offset: i64,
        bytes: &[u8],
        delayed: bool,
    ) -> Result<u32> {
        let offset = u64::try_from(offset).map_err(|_| libc::EINVAL)?;
        if bytes.len() > self.max_write as usize || offset + bytes.len() as u64 > i64::MAX as u64 {
            return Err(libc::EFBIG);
        }
        // FUSE_WRITE_CACHE identifies page-cache writes, including dirty
        // shared mappings on write-through mounts. The kernel can supply a
        // guessed file handle. Only these writes may use the inode pin.
        let h = if delayed {
            self.pin(ino)?
        } else {
            self.file(ino, fh)?
        };
        self.fs
            .write_at(h, offset, bytes)
            .map(|n| n as u32)
            .map_err(errno)
    }
}

#[cfg(test)]
mod tests;
