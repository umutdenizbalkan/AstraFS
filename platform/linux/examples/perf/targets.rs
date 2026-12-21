// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

#[cfg(feature = "commit-experiments")]
pub(super) mod queue;
pub(super) mod read_profile;

use super::{
    stats::Row,
    workload::{self, CHUNK, FINAL, SIZE, pattern},
};
use astrafs_core::{
    BLOCK_SIZE, Block, InodeId,
    fs::{Access, FileSystem, Handle},
    journal::{JournalState, MAX_UPDATES},
};
use astrafs_linux::{self as linux, Image, Workspace, perf};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

pub trait Target: Sync {
    fn read(&self, at: usize, out: &mut [u8], scratch: &mut Block) -> io::Result<()>;
    fn write(&mut self, at: usize, data: &[u8]) -> io::Result<()>;
    fn sync_file(&mut self) -> io::Result<()>;
    /// fdatasync. The core has no data-only sync, so the default is fsync.
    fn sync_data(&mut self) -> io::Result<()> {
        self.sync_file()
    }
    fn rename(&mut self, forward: bool) -> io::Result<()>;
    fn sync_dir(&mut self) -> io::Result<()>;
}

struct Posix {
    stream: File,
    parent: File,
    a: PathBuf,
    b: PathBuf,
}

impl Posix {
    fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            stream: File::options()
                .read(true)
                .write(true)
                .open(dir.join("stream"))?,
            parent: File::open(dir)?,
            a: dir.join("a"),
            b: dir.join("b"),
        })
    }
}

impl Target for Posix {
    fn read(&self, at: usize, out: &mut [u8], _: &mut Block) -> io::Result<()> {
        self.stream.read_exact_at(out, at as u64)
    }
    fn write(&mut self, at: usize, data: &[u8]) -> io::Result<()> {
        self.stream.write_all_at(data, at as u64)
    }
    fn sync_file(&mut self) -> io::Result<()> {
        self.stream.sync_all()
    }
    fn sync_data(&mut self) -> io::Result<()> {
        self.stream.sync_data()
    }
    fn rename(&mut self, forward: bool) -> io::Result<()> {
        if forward {
            fs::rename(&self.a, &self.b)
        } else {
            fs::rename(&self.b, &self.a)
        }
    }
    fn sync_dir(&mut self) -> io::Result<()> {
        self.parent.sync_all()
    }
}

fn fill(t: &mut impl Target) -> io::Result<()> {
    for (i, data) in pattern(0).as_chunks::<CHUNK>().0.iter().enumerate() {
        t.write(i * CHUNK, data)?;
    }
    t.sync_file()?;
    t.sync_dir()
}

pub fn posix(dir: &Path, trial: u32, create: bool) -> io::Result<Vec<Row>> {
    if create {
        File::create_new(dir.join("a"))?.sync_all()?;
        File::create_new(dir.join("stream"))?;
        fill(&mut Posix::open(dir)?)?;
        crate::cache::evict(&dir.join("stream"))?;
    }
    let rows = workload::run(&mut Posix::open(dir)?, trial)?;
    let reopened = Posix::open(dir)?;
    if !reopened.a.try_exists()?
        || reopened.b.try_exists()?
        || reopened.stream.metadata()?.len() != SIZE as u64
    {
        return Err(io::Error::other("unexpected final namespace or length"));
    }
    workload::verify(&reopened, &pattern(FINAL))?;
    Ok(rows)
}

const ROOT: InodeId = InodeId::ROOT;
struct Api<'d, 'a> {
    fs: FileSystem<'d, 'a, Image, MAX_UPDATES>,
    handle: Handle<'a>,
}

fn error(e: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("{e:?}"))
}
fn exact(n: usize, len: usize) -> io::Result<()> {
    if n == len {
        Ok(())
    } else {
        Err(io::Error::other("short core I/O"))
    }
}

impl Target for Api<'_, '_> {
    fn read(&self, at: usize, out: &mut [u8], scratch: &mut Block) -> io::Result<()> {
        exact(
            perf::read(&self.fs, self.handle, at as u64, out, scratch).map_err(error)?,
            out.len(),
        )
    }
    fn write(&mut self, at: usize, data: &[u8]) -> io::Result<()> {
        exact(
            self.fs
                .write_at(self.handle, at as u64, data)
                .map_err(error)?,
            data.len(),
        )
    }
    fn sync_file(&mut self) -> io::Result<()> {
        self.fs.fsync(self.handle).map_err(error)
    }
    fn rename(&mut self, forward: bool) -> io::Result<()> {
        let (from, to) = if forward { (b"a", b"b") } else { (b"b", b"a") };
        self.fs.rename(ROOT, from, ROOT, to).map_err(error)
    }
    fn sync_dir(&mut self) -> io::Result<()> {
        self.fs.sync().map_err(error)
    }
}

fn session<T>(
    path: &Path,
    create: bool,
    op: impl FnOnce(&mut Api<'_, '_>) -> io::Result<T>,
) -> io::Result<T> {
    let mut image = Image::open(path)?;
    let mut work = Workspace::default();
    let mut fs = work.reopen(&mut image).map_err(error)?;
    let handle = if create {
        let marker = fs.create(ROOT, b"a", Access::ReadWrite).map_err(error)?;
        fs.close(marker).map_err(error)?;
        fs.create(ROOT, b"stream", Access::ReadWrite)
    } else {
        fs.lookup(ROOT, b"a").map_err(error)?;
        fs.open(ROOT, b"stream", Access::ReadWrite)
    }
    .map_err(error)?;
    let mut api = Api { fs, handle };
    let result = op(&mut api)?;
    api.fs.close(handle).map_err(error)?;
    Ok(result)
}

pub fn prepare(path: &Path, compact: bool) -> io::Result<()> {
    let format = if compact {
        linux::format
    } else {
        linux::format_incremental
    };
    format(path, 4096, [0x51; 16])?;
    session(path, true, |t| fill(t))?;
    perf::configure(linux::inspect(path)?.layout);
    crate::cache::evict(path)
}

pub fn api(path: &Path, trial: u32) -> io::Result<Vec<Row>> {
    session(path, false, |t| workload::run(t, trial))
}

pub fn check(path: &Path) -> io::Result<()> {
    check_with(path, &pattern(FINAL))
}

fn check_with(path: &Path, expected: &[u8]) -> io::Result<()> {
    let report = linux::fsck(path).map_err(error)?;
    if report.inspection.volume.redundancy != astrafs_core::Redundancy::Both
        || !matches!(report.inspection.state, JournalState::Clean { .. })
        || report.torn_control.is_some()
        || report.accounting.entries != 2
        || report.accounting.files != 2
        || report.accounting.allocated_blocks != (SIZE / BLOCK_SIZE) as u64
    {
        return Err(error(report));
    }
    session(path, false, |t| {
        if t.fs.stat(t.handle).map_err(error)?.size_bytes != SIZE as u64 {
            return Err(io::Error::other("wrong reopened file length"));
        }
        workload::verify(t, expected)
    })
}

#[cfg(feature = "commit-experiments")]
pub fn experiment(path: &Path, trial: u32, mode: &str) -> io::Result<Vec<Row>> {
    use super::stats::{Start, ns, quantiles};
    use astrafs_core::fs::group_commit::Overwrite;
    use std::time::Instant;
    if mode == "checkpoint" {
        // Ask for the regular mutation's checkpoint guarantee only. Never
        // intercept an explicit POSIX or core sync, including on the mount.
        let rows = session(path, false, |t| workload::run_with_sync(t, trial, false))?;
        check(path)?;
        return Ok(rows);
    }
    let width = match mode {
        "defer" => 1,
        "group4" => 4,
        _ => return Err(super::usage()),
    };
    let mut expected = pattern(0);
    let plan = workload::shuffle(trial);
    let row = session(path, false, |t| {
        workload::setup(t, &expected, &plan)?;
        let source = pattern(1);
        let blocks = source.as_chunks::<BLOCK_SIZE>().0;
        let offsets = &plan[..workload::RANDOM_WRITES];
        // All requests have arrived. Time each group once. Charge the
        // entire checkpoint drain to throughput, even after acknowledgement.
        let requests: Vec<_> = offsets
            .iter()
            .map(|&at| Overwrite {
                handle: t.handle,
                offset: at as u64,
                data: &blocks[at / BLOCK_SIZE],
            })
            .collect();
        let mut elapsed = vec![0; requests.len() / width];
        let mut ack = vec![0; elapsed.len()];
        let start = Start::now();
        for (i, group) in requests.chunks_exact(width).enumerate() {
            let op = Instant::now();
            let pending = t.fs.publish_overwrites(group).map_err(error)?;
            ack[i] = ns(op);
            pending.finish().map_err(error)?;
            elapsed[i] = ns(op);
        }
        let mut row = start
            .stop()
            .row("overwrite4k", 1, width * BLOCK_SIZE, &mut elapsed, &mut []);
        row.ack = quantiles(&mut ack);
        for &at in offsets {
            expected[at..at + BLOCK_SIZE].copy_from_slice(&source[at..at + BLOCK_SIZE]);
        }
        workload::verify(t, &expected)?;
        Ok(row)
    })?;
    check_with(path, &expected)?;
    Ok(vec![row])
}
