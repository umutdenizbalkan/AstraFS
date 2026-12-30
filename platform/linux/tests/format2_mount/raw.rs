// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The inode records of an image at rest, read by the offsets in `doc/format1.md` and
//! without the core. A test holds what the kernel shows against them.

use nix::sys::stat::{major, minor};
use std::{collections::BTreeMap, fs, os::unix::fs::MetadataExt, path::Path};

const B: usize = 4096;

/// The fields that `stat` and `statx` can show, and two that they do not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raw {
    pub mode: u32,
    pub links: u64,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    /// In units of 512 bytes.
    pub blocks: u64,
    /// Access, modification and change time.
    pub times: [(i64, i64); 3],
    pub birth: (i64, i64),
    pub device: (u64, u64),
    pub change: u64,
    pub generation: u64,
}

fn word(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn small(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

/// The records of each group by inode number.
pub fn records(image: &Path) -> Vec<BTreeMap<u64, Raw>> {
    let bytes = fs::read(image).unwrap();
    let block = |at: u64| &bytes[at as usize * B..][..B];
    let mut groups = Vec::new();
    for at in 0..(bytes.len() / B) as u64 {
        let b = block(at);
        // The journal has copies of anchors. They name their home and not where they lie.
        if &b[..8] != b"AFS2ANCH" || word(b, 8) != at {
            continue;
        }
        let mut found = BTreeMap::new();
        let mut left = vec![(word(b, 64), b[72])];
        while let Some((at, level)) = left.pop() {
            let b = block(at);
            assert_eq!((&b[..8], word(b, 8), b[36]), (&b"AFS2INOD"[..], at, level));
            for i in 0..usize::from(u16::from_le_bytes([b[38], b[39]])) {
                if level > 0 {
                    left.push((word(b, 72 + 16 * i), level - 1));
                } else {
                    let r = &b[64 + 256 * i..][..256];
                    assert!(found.insert(word(r, 0), record(r)).is_none());
                }
            }
        }
        groups.push(found);
    }
    groups
}

/// Where the first group keeps the record of an inode: the block and the offset in it.
pub fn place_of(image: &Path, number: u64) -> (u64, usize) {
    let bytes = fs::read(image).unwrap();
    let blocks = bytes.as_chunks::<B>().0.iter().map(|b| &b[..]).enumerate();
    let mut leaves =
        blocks.filter(|(at, b)| &b[..8] == b"AFS2INOD" && word(b, 8) == *at as u64 && b[36] == 0);
    let found = leaves.find_map(|(at, b)| {
        let count = usize::from(u16::from_le_bytes([b[38], b[39]]));
        let mut offsets = (0..count).map(|i| 64 + 256 * i);
        Some((at as u64, offsets.find(|o| word(b, *o) == number)?))
    });
    found.unwrap()
}

fn record(r: &[u8]) -> Raw {
    let mode = u32::from(u16::from_le_bytes([r[16], r[17]]));
    let time = |i: usize| (word(r, 56 + 8 * i) as i64, i64::from(small(r, 88 + 4 * i)));
    let is_device = matches!(mode & 0o170_000, 0o020_000 | 0o060_000);
    Raw {
        mode,
        links: small(r, 20).into(),
        uid: small(r, 24),
        gid: small(r, 28),
        size: word(r, 40),
        blocks: word(r, 48) * 8,
        times: [time(0), time(1), time(2)],
        birth: time(3),
        device: if is_device {
            (small(r, 112).into(), small(r, 116).into())
        } else {
            (0, 0)
        },
        change: word(r, 104),
        generation: word(r, 8),
    }
}

/// The same fields as an application sees them, without following a symlink. The change
/// counter and the generation are 0.
pub fn shown(path: &Path) -> (u64, Raw) {
    let m = path.symlink_metadata().unwrap();
    let birth = m.created().unwrap();
    let birth = nix::sys::time::TimeSpec::from_duration(
        birth.duration_since(std::time::UNIX_EPOCH).unwrap(),
    );
    let raw = Raw {
        mode: m.mode(),
        links: m.nlink(),
        uid: m.uid(),
        gid: m.gid(),
        size: m.size(),
        blocks: m.blocks(),
        times: [
            (m.atime(), m.atime_nsec()),
            (m.mtime(), m.mtime_nsec()),
            (m.ctime(), m.ctime_nsec()),
        ],
        birth: (birth.tv_sec(), birth.tv_nsec()),
        device: (major(m.rdev()), minor(m.rdev())),
        change: 0,
        generation: 0,
    };
    (m.ino(), raw)
}

/// Everything below `root`, and `root` itself as the empty path.
pub fn all_shown(root: &Path) -> BTreeMap<String, (u64, Raw)> {
    fn visit(root: &Path, at: String, out: &mut BTreeMap<String, (u64, Raw)>) {
        let path = root.join(&at);
        let seen = shown(&path);
        // A directory that denies its owner everything stays closed.
        if seen.1.mode & 0o170_000 == 0o040_000 && seen.1.mode & 0o500 == 0o500 {
            for entry in fs::read_dir(&path).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                visit(
                    root,
                    format!("{at}{}{name}", if at.is_empty() { "" } else { "/" }),
                    out,
                );
            }
        }
        out.insert(at, seen);
    }
    let mut out = BTreeMap::new();
    visit(root, String::new(), &mut out);
    out
}

/// What was shown is what is stored.
pub fn same(shown: &BTreeMap<String, (u64, Raw)>, stored: &BTreeMap<u64, Raw>) {
    for (path, (number, seen)) in shown {
        let stored = Raw {
            change: 0,
            generation: 0,
            ..stored[number].clone()
        };
        assert_eq!(*seen, stored, "{path:?}, inode {number}");
    }
}
