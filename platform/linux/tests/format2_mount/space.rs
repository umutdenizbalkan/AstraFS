// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What an application learns about the free space, held against the bits of the
//! bitmap on the image (F9 of AFS-META2c-FIX3).

use crate::{MODES, Mounted, format, report};
use astrafs_core::{
    BLOCK_SIZE,
    format2::{
        envelope::{Context, Generation, canonical},
        free::{Bitmap, Summary, SummaryEntry},
        fsck::Status,
    },
};
use nix::{
    fcntl::{FallocateFlags, fallocate},
    sys::statvfs::{Statvfs, statvfs},
};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    thread,
};
use tempfile::{TempDir, tempdir};

const B: usize = BLOCK_SIZE;
/// Two bitmap blocks.
const BLOCKS: u64 = 40_000;
const QUIET: [&str; 2] = ["--idle-checkpoint", "0"];

struct Volume {
    _dir: TempDir,
    image: PathBuf,
    root: PathBuf,
    context: Context,
}

fn page(image: &Path, block: u64) -> [u8; B] {
    let mut page = [0; B];
    let file = File::open(image).unwrap();
    file.read_exact_at(&mut page, block * B as u64).unwrap();
    page
}

fn put(image: &Path, block: u64, page: &[u8; B]) {
    let file = OpenOptions::new().write(true).open(image).unwrap();
    file.write_all_at(page, block * B as u64).unwrap();
}

impl Volume {
    fn new(mode: &[&str]) -> Self {
        let dir = tempdir().unwrap();
        let (image, root) = (dir.path().join("image"), dir.path().join("root"));
        fs::create_dir(&root).unwrap();
        format(&image, BLOCKS, mode);
        let context = Context::new(report(&image).choice.decoded(), 1).unwrap();
        let volume = Self {
            _dir: dir,
            image,
            root,
            context,
        };
        let mounted = volume.mount();
        fs::write(volume.root.join("first"), vec![1; 300_000]).unwrap();
        mounted.finish();
        volume
    }

    fn mount(&self) -> Mounted {
        Mounted::start(&self.image, &self.root, &QUIET)
    }

    fn space(&self) -> Statvfs {
        statvfs(&self.root).unwrap()
    }

    fn homes(&self) -> std::ops::Range<u64> {
        let g = self.context.group;
        g.bitmap_start()..g.bitmap_start() + g.bitmap_blocks()
    }

    /// Clear bits of the bitmap homes, which are current after an orderly unmount. Bits
    /// past the end of the group are set.
    fn clear(&self) -> u64 {
        let zeros = |b: u8| u64::from(b.count_zeros());
        self.homes()
            .map(|home| {
                page(&self.image, home)[64..64 + 4028]
                    .iter()
                    .map(|b| zeros(*b))
                    .sum::<u64>()
            })
            .sum()
    }

    fn word(&self, at: usize) -> u64 {
        let anchor = page(&self.image, self.context.group.start());
        u64::from_le_bytes(anchor[at..at + 8].try_into().unwrap())
    }

    /// Change a count of the anchor under a valid checksum.
    fn set_word(&self, at: usize, value: u64) {
        let home = self.context.group.start();
        let mut anchor = page(&self.image, home);
        anchor[at..at + 8].copy_from_slice(&value.to_le_bytes());
        let crc = canonical(&anchor);
        anchor[4092..].copy_from_slice(&crc.to_le_bytes());
        put(&self.image, home, &anchor);
    }

    /// Change the free blocks of one summary entry under a valid checksum.
    fn set_entry(&self, by: i16) {
        let entries: Vec<_> = (0..)
            .zip(self.homes())
            .map(|(k, home)| {
                let limit = Generation::AtMost(u64::MAX);
                let page = page(&self.image, home);
                let bitmap = Bitmap::decode(&page, home, limit, &self.context).unwrap();
                let right = bitmap.summary();
                if k != 0 {
                    return right;
                }
                SummaryEntry {
                    free: right.free.checked_add_signed(by).unwrap(),
                    longest: right.longest.min(right.free - 1),
                }
            })
            .collect();
        let mut page = [0; B];
        Summary::encode(0, &entries, 1, &self.context, &mut page).unwrap();
        put(&self.image, self.context.group.summary_start(), &page);
    }
}

const FREE: usize = 120;
const RESERVE: usize = 128;

type Harm = (&'static str, fn(&Volume));
const HARMS: [Harm; 7] = [
    ("nothing", |_| ()),
    ("an entry above", |v| v.set_entry(1)),
    ("an entry below", |v| v.set_entry(-1)),
    ("a damaged summary", |v| {
        let home = v.context.group.summary_start();
        let mut bytes = page(&v.image, home);
        bytes[80] ^= 1;
        put(&v.image, home, &bytes);
    }),
    ("the anchor above", |v| v.set_word(FREE, v.word(FREE) + 1)),
    ("the anchor below", |v| v.set_word(FREE, v.word(FREE) - 1)),
    ("an old anchor", |v| v.set_word(FREE, 7)),
];

/// The first question after a mount, later ones after all kinds of changes, and the
/// first one of the next mount.
#[test]
#[ignore = "requires FUSE"]
fn statistics_are_those_of_the_bitmap() {
    for mode in MODES {
        for (what, harm) in HARMS {
            let volume = Volume::new(mode);
            harm(&volume);
            let right = volume.clear();
            let mounted = volume.mount();
            let first = volume.space();
            println!(
                "SPACE,{mode:?},{what},free={},bitmap={right}",
                first.blocks_free()
            );
            assert_eq!(first.blocks_free(), right, "{mode:?}, {what}");
            let group = volume.context.group;
            assert_eq!(first.blocks(), group.end() - group.data_start());
            assert_eq!(first.blocks_available(), right - volume.word(RESERVE));
            assert_eq!(volume.space(), first, "without a change");

            // 40 blocks of data, and what the names and mappings take.
            let path = volume.root.join("more");
            fs::write(&path, vec![2; 40 * B]).unwrap();
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            let taken = right - volume.space().blocks_free();
            assert!((40..44).contains(&taken), "{taken}");
            file.write_all_at(&vec![3; 1_960 * B], 40 * B as u64)
                .unwrap();
            let more = right - volume.space().blocks_free() - taken;
            assert!((1_960..1_970).contains(&more), "{more}");
            let hole = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
            fallocate(&file, hole, 0, 1_000 * B as i64).unwrap();
            let fewer = taken + more - (right - volume.space().blocks_free());
            assert!((990..=1_010).contains(&fewer), "{fewer}");
            // Changes without space for them take none.
            let huge = vec![4; 1 << 20];
            let mut end = 2_000 * B as u64;
            while what == "nothing" && file.write_all_at(&huge, end).is_ok() {
                end += 1 << 20;
            }
            let full = volume.space();
            assert!(what != "nothing" || full.blocks_available() < 400);
            assert!(what != "nothing" || file.write_all_at(&huge, end).is_err());
            drop(file);

            let last = volume.space().blocks_free();
            mounted.finish();
            assert_eq!(volume.clear(), last, "{mode:?}, {what}, after an unmount");
            let mounted = volume.mount();
            assert_eq!(volume.space().blocks_free(), last, "the next mount");
            mounted.finish();
            // Nothing here repairs a summary.
            let checked = report(&volume.image);
            if what == "nothing" {
                assert_eq!(checked.report.status(), Status::Clean);
            }
        }
    }
}

/// `f_bavail` is what the reserve leaves, and never less than nothing.
#[test]
#[ignore = "requires FUSE"]
fn the_reserve_comes_off_the_same_state() {
    for mode in MODES {
        let volume = Volume::new(mode);
        let free = volume.clear();
        for reserve in [
            0,
            1,
            free - 1,
            free,
            free + 1,
            volume.context.group.size() - 1,
        ] {
            volume.set_word(RESERVE, reserve);
            let mounted = volume.mount();
            let space = volume.space();
            assert_eq!(space.blocks_free(), free, "{mode:?}, {reserve}");
            assert_eq!(space.blocks_available(), free.saturating_sub(reserve));
            // Never more names than inodes and blocks to come.
            assert_eq!(space.files_available(), space.blocks_available());
            mounted.finish();
        }
    }
}

/// Questions beside a writer that only takes blocks. The answers never rise, and the
/// last one is that of the bitmap.
#[test]
#[ignore = "requires FUSE"]
fn answers_beside_a_writer_are_states_that_were() {
    for mode in MODES {
        let volume = Volume::new(mode);
        volume.set_entry(1);
        let start = volume.clear();
        let mounted = volume.mount();
        let done = AtomicBool::new(false);
        thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let (mut last, mut answers) = (start, 0);
                    while !done.load(Ordering::SeqCst) || answers < 10 {
                        let now = volume.space().blocks_free();
                        assert!(now <= last && now > start - 3_000, "{now} after {last}");
                        last = now;
                        answers += 1;
                    }
                    println!("SPACE,{mode:?},answers={answers}");
                });
            }
            scope.spawn(|| {
                let file = File::create(volume.root.join("grows")).unwrap();
                for i in 0..400 {
                    file.write_all_at(&[i as u8; 4 * B], i * 4 * B as u64)
                        .unwrap();
                }
                file.sync_all().unwrap();
                done.store(true, Ordering::SeqCst);
            });
        });
        let last = volume.space().blocks_free();
        mounted.finish();
        assert_eq!(volume.clear(), last);
        // Stale hints at most. The bitmap and all owners agree.
        let status = report(&volume.image).report.status();
        assert!(
            matches!(status, Status::Clean | Status::Degraded),
            "{status:?}"
        );
    }
}
