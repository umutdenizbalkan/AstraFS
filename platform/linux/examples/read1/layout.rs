// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Fresh private images with a known physical layout. Each layout is
//! checked offline through the catalog and independently from raw bytes.
use crate::{plan::pattern, probe::Fs};
use astrafs_core::{
    BLOCK_SIZE as B, InodeId, Redundancy,
    fs::Access,
    journal::{CheckReport, JournalState},
};
use astrafs_linux::{self as linux, GroupVolume, Image, Workspace};
use std::{
    collections::HashMap,
    fs::File,
    hash::{DefaultHasher, Hasher},
    io::{self, Read},
    ops::Range,
    os::unix::fs::FileExt,
    path::Path,
};

const MIB: usize = 1024 * 1024;
const CHUNK: usize = 128 * 1024;
/// Fragmented streams are written as 64 KiB runs in stride order.
const RUN: usize = 64 * 1024;
const STRIDE: usize = 97;
const ID: [u8; 16] = [0x52; 16];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// The PERF3 control: 4 MiB in one extent on a 16 MiB v3 image.
    Dense4,
    /// 16 MiB in one extent on a 64 MiB v3 image.
    Dense16,
    /// The same 16 MiB in 256 extents, none physically adjacent.
    Frag16,
    /// A v4 image with two groups, each with its own dense 4 MiB stream.
    Group2,
}

impl Layout {
    pub const ALL: [Self; 4] = [Self::Dense4, Self::Dense16, Self::Frag16, Self::Group2];

    pub fn name(self) -> &'static str {
        match self {
            Self::Dense4 => "dense4m",
            Self::Dense16 => "dense16m",
            Self::Frag16 => "frag16m",
            Self::Group2 => "group2",
        }
    }

    pub fn format(self) -> &'static str {
        if self == Self::Group2 { "v4" } else { "v3" }
    }

    pub fn image_blocks(self) -> u64 {
        match self {
            Self::Dense4 => 4096,
            Self::Dense16 | Self::Frag16 => 16384,
            Self::Group2 => 8192,
        }
    }

    pub fn stream_bytes(self) -> usize {
        match self {
            Self::Dense4 | Self::Group2 => 4 * MIB,
            Self::Dense16 | Self::Frag16 => 16 * MIB,
        }
    }

    pub fn extents(self) -> u64 {
        if self == Self::Frag16 {
            (self.stream_bytes() / RUN) as u64
        } else {
            1
        }
    }

    /// Group IDs. A legacy volume has the single root 0.
    pub fn roots(self) -> &'static [u32] {
        if self == Self::Group2 { &[1, 2] } else { &[0] }
    }

    /// Distinct, deterministic contents for each root.
    pub fn expected(self, root: u32) -> Vec<u8> {
        pattern(u64::from(root), self.stream_bytes())
    }

    fn writes(self) -> Vec<Range<usize>> {
        let size = self.stream_bytes();
        if self != Self::Frag16 {
            return (0..size).step_by(CHUNK).map(|at| at..at + CHUNK).collect();
        }
        // First-fit allocation places run k after run k-1. Logically
        // adjacent runs are never written consecutively, so none merge.
        let runs = size / RUN;
        (0..runs)
            .map(|k| (k * STRIDE) % runs * RUN)
            .map(|at| at..at + RUN)
            .collect()
    }
}

/// What the catalog and the raw image say about one root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    pub extents: u64,
    pub physical_runs: u64,
    pub catalog_bytes: u64,
    pub inodes: u64,
}

pub fn error(e: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("{e:?}"))
}

fn exact(n: usize, len: usize) -> io::Result<()> {
    if n == len {
        Ok(())
    } else {
        Err(io::Error::other("short core I/O"))
    }
}

const ROOT: InodeId = InodeId::ROOT;

fn fill(fs: &mut Fs<'_, '_>, layout: Layout, data: &[u8]) -> io::Result<()> {
    let marker = fs.create(ROOT, b"a", Access::ReadWrite).map_err(error)?;
    fs.close(marker).map_err(error)?;
    let h = fs
        .create(ROOT, b"stream", Access::ReadWrite)
        .map_err(error)?;
    for span in layout.writes() {
        let len = span.len();
        exact(
            fs.write_at(h, span.start as u64, &data[span])
                .map_err(error)?,
            len,
        )?;
    }
    fs.fsync(h).map_err(error)?;
    fs.close(h).map_err(error)?;
    fs.sync().map_err(error)
}

/// Format and fill a new image, then verify its layout offline.
pub fn prepare(path: &Path, layout: Layout) -> io::Result<Vec<Facts>> {
    if layout == Layout::Group2 {
        linux::format_grouped(path, layout.image_blocks(), ID, 2)?;
        let volume = GroupVolume::open(path)?;
        for mut writer in volume.try_claim(&[1, 2])? {
            let mut work = Workspace::default();
            let root = writer.group().id();
            let mut fs = writer.reopen(&mut work).map_err(error)?;
            fill(&mut fs, layout, &layout.expected(root))?;
        }
    } else {
        linux::format_incremental(path, layout.image_blocks(), ID)?;
        let mut image = Image::open(path)?;
        let mut work = Workspace::default();
        let mut fs = work.reopen(&mut image).map_err(error)?;
        fill(&mut fs, layout, &layout.expected(0))?;
    }
    verify(path, layout)
}

/// Offline diagnosis of every root, then a raw scan of each data range.
pub fn verify(path: &Path, layout: Layout) -> io::Result<Vec<Facts>> {
    let reports = if layout == Layout::Group2 {
        linux::fsck_volume(path).map_err(error)?
    } else {
        vec![linux::fsck(path).map_err(error)?]
    };
    if reports.len() != layout.roots().len() {
        return Err(error(reports));
    }
    let mut facts = Vec::new();
    for (report, &root) in reports.iter().zip(layout.roots()) {
        let a = report.accounting;
        if report.inspection.volume.redundancy != Redundancy::Both
            || !matches!(report.inspection.state, JournalState::Clean { .. })
            || report.torn_control.is_some()
            || (a.files, a.entries) != (2, 2)
            || a.mappings as u64 != layout.extents()
            || a.allocated_blocks != (layout.stream_bytes() / B) as u64
        {
            return Err(error(report));
        }
        let runs = physical_runs(path, report, &layout.expected(root))?;
        if runs != layout.extents() {
            return Err(io::Error::other(format!(
                "{} has {runs} physical runs, expected {}",
                layout.name(),
                layout.extents()
            )));
        }
        facts.push(Facts {
            extents: a.mappings as u64,
            physical_runs: runs,
            catalog_bytes: catalog_bytes(report),
            inodes: report.inspection.inodes as u64,
        });
    }
    Ok(facts)
}

// Version 1 record sizes, concatenated across the paged catalog. The two
// names are "a" and "stream". See doc/core8.md and recovery/limits.rs.
fn catalog_bytes(report: &CheckReport) -> u64 {
    let a = report.accounting;
    (report.inspection.inodes * 48 + 2 * 17 + 7 + a.mappings * 40 + a.free_runs * 16) as u64
}

/// Locate every stream block in the data range by content and count runs
/// of consecutive logical blocks stored at consecutive physical blocks.
fn physical_runs(path: &Path, report: &CheckReport, expected: &[u8]) -> io::Result<u64> {
    let range = report.inspection.layout.data_range();
    let file = File::open(path)?;
    let mut found = HashMap::new();
    let mut block = [0; B];
    for physical in range {
        file.read_exact_at(&mut block, physical * B as u64)?;
        // The second word is never zero in any stream, unlike unused blocks.
        let key = u64::from_le_bytes(block[8..16].try_into().unwrap());
        if key != 0 && found.insert(key, physical).is_some() {
            return Err(io::Error::other("duplicate data block"));
        }
    }
    let mut runs = 0;
    let mut last = None;
    for (logical, want) in expected.as_chunks::<B>().0.iter().enumerate() {
        let key = u64::from_le_bytes(want[8..16].try_into().unwrap());
        let &physical = found
            .get(&key)
            .ok_or_else(|| io::Error::other(format!("block {logical} not found on disk")))?;
        file.read_exact_at(&mut block, physical * B as u64)?;
        if &block != want {
            return Err(io::Error::other("block contents differ on disk"));
        }
        if last.is_none_or(|p| p + 1 != physical) {
            runs += 1;
        }
        last = Some(physical);
    }
    Ok(runs)
}

/// Content digest of the entire image file. Used only outside timing.
pub fn digest(path: &Path) -> io::Result<u64> {
    let mut file = File::open(path)?;
    let mut hash = DefaultHasher::new();
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hash.finish());
        }
        hash.write(&buf[..n]);
    }
}

/// Read every byte of every stream through a fresh session after teardown.
pub fn reopen_and_compare(path: &Path, layout: Layout) -> io::Result<()> {
    let compare = |fs: &mut Fs<'_, '_>, root: u32| -> io::Result<()> {
        let h = fs.open(ROOT, b"stream", Access::Read).map_err(error)?;
        let expected = layout.expected(root);
        if fs.stat(h).map_err(error)?.size_bytes != expected.len() as u64 {
            return Err(io::Error::other("wrong reopened file length"));
        }
        let mut buf = vec![0; CHUNK];
        for (i, want) in expected.as_chunks::<CHUNK>().0.iter().enumerate() {
            exact(
                fs.read_at(h, (i * CHUNK) as u64, &mut buf).map_err(error)?,
                CHUNK,
            )?;
            if buf != want {
                return Err(io::Error::other("reopened contents differ"));
            }
        }
        fs.close(h).map_err(error)
    };
    if layout == Layout::Group2 {
        let volume = GroupVolume::open(path)?;
        for mut writer in volume.try_claim(&[1, 2])? {
            let root = writer.group().id();
            let mut work = Workspace::default();
            compare(&mut writer.reopen(&mut work).map_err(error)?, root)?;
        }
        Ok(())
    } else {
        let mut image = Image::open(path)?;
        let mut work = Workspace::default();
        compare(&mut work.reopen(&mut image).map_err(error)?, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_plan_covers_every_run_once_without_adjacent_neighbors() {
        let writes = Layout::Frag16.writes();
        assert_eq!(writes.len() as u64, Layout::Frag16.extents());
        let mut starts: Vec<_> = writes.iter().map(|w| w.start).collect();
        for pair in starts.windows(2) {
            assert_ne!(pair[0].abs_diff(pair[1]), RUN);
        }
        starts.sort_unstable();
        assert_eq!(starts, (0..16 * MIB).step_by(RUN).collect::<Vec<_>>());
        assert_eq!(Layout::Dense16.writes().len(), 128);
        assert!(Layout::ALL.iter().all(|l| l.stream_bytes() <= 32 * MIB));
        assert_ne!(Layout::Group2.expected(1), Layout::Group2.expected(2));
    }

    // Formats, fills and scans real images. The fragmented layout must
    // survive reopen with 256 mappings and 256 separate physical runs.
    #[test]
    fn every_layout_matches_its_catalog_and_raw_bytes() {
        let _counters = crate::probe::EXCLUSIVE.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        for layout in Layout::ALL {
            let path = dir.path().join(layout.name());
            let facts = prepare(&path, layout).unwrap();
            assert_eq!(facts.len(), layout.roots().len());
            for f in &facts {
                assert_eq!(
                    (f.extents, f.physical_runs),
                    (layout.extents(), layout.extents())
                );
                assert_eq!(f.inodes, 3);
                // Within the four-page v3 record budget of 16,112 bytes.
                assert!(f.catalog_bytes < 4 * 4028);
            }
            let before = digest(&path).unwrap();
            reopen_and_compare(&path, layout).unwrap();
            assert_eq!(verify(&path, layout).unwrap(), facts);
            assert_eq!(digest(&path).unwrap(), before);
        }
    }
}
