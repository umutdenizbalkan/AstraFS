// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Changes that come between the steps of one question for the space (F9 of
//! AFS-META2c-FIX3). The question waits at each point where it does not hold the lock,
//! so the order is the same in every run.

use super::*;
use astrafs_core::format2::{alloc::Allocator, layout::GroupLayout};
use nix::{
    fcntl::{FallocateFlags, fallocate},
    sys::statvfs::statvfs,
};
use std::{
    sync::{
        atomic::AtomicU64,
        mpsc::{Receiver, Sender, channel},
    },
    thread,
};

type Turns = (Sender<()>, Receiver<()>);
/// Tells of each point, and waits there.
pub(super) static TURNS: Mutex<Option<Turns>> = Mutex::new(None);
/// Bitmap blocks of one portion, or 0 for the usual number.
pub(super) static PORTION: AtomicU64 = AtomicU64::new(0);

/// The engine calls this without its lock, before each portion of a count.
pub(crate) fn between() {
    if let Some((at, go)) = &*lock(&TURNS) {
        at.send(()).unwrap();
        go.recv_timeout(Duration::from_secs(20)).unwrap();
    }
}

/// The engine calls this before it counts.
pub(crate) fn portion(ledger: &mut Allocator<'_>) {
    let blocks = PORTION.load(Ordering::SeqCst);
    if blocks != 0 {
        ledger.set_budget(blocks);
    }
}

/// Mount without a request of this test before the question of the mount itself. So that
/// one has its own answer and counts nothing.
fn start(image: &Path, root: &Path) -> Session {
    let (tell, answered) = channel();
    let (path, dir) = (image.to_path_buf(), root.to_path_buf());
    let server = spawn(move || {
        super::super::starts::tell_of_the_answer(tell);
        mount(&path, &[(None, &dir)], &MountLimits::default())
    });
    answered.recv_timeout(Duration::from_secs(20)).unwrap();
    Session {
        dir: root.into(),
        server: Some(server),
    }
}

/// The same for the first groups of an image, one for each root.
pub(super) fn start_groups(
    image: &Path,
    roots: &[PathBuf],
    limits: MountLimits,
) -> JoinHandle<io::Result<()>> {
    let (tell, answered) = channel();
    let (path, dirs) = (image.to_path_buf(), roots.to_vec());
    let server = spawn(move || {
        super::super::starts::tell_of_the_answer(tell);
        let roots: Vec<_> = (1..).map(Some).zip(dirs.iter().map(|d| &**d)).collect();
        mount(&path, &roots, &limits)
    });
    for _ in roots {
        answered.recv_timeout(Duration::from_secs(20)).unwrap();
    }
    server
}

/// Four bitmap blocks.
const BLOCKS: u64 = 100_000;

/// Clear bits of the bitmap homes, current after an orderly unmount.
fn clear(image: &Path) -> u64 {
    let blocks = image.metadata().unwrap().len() / B as u64;
    let group: GroupLayout = astrafs_core::format2::layout::Layout::new(blocks, 1, 512)
        .unwrap()
        .group(0)
        .unwrap();
    assert_eq!(group.bitmap_blocks(), 4);
    let file = File::open(image).unwrap();
    let mut page = [0; B];
    (group.bitmap_start()..group.bitmap_start() + 4)
        .map(|home| {
            file.read_exact_at(&mut page, home * B as u64).unwrap();
            assert!(page.starts_with(b"AFS2BMAP"));
            let bits = page[64..64 + 4028].iter();
            bits.map(|b| u64::from(b.count_zeros())).sum::<u64>()
        })
        .sum()
}

/// An allocation, a release and enough commits for a checkpoint, one between two steps
/// each.
#[test]
#[ignore = "requires FUSE"]
fn changes_between_the_steps_of_a_count() {
    let _alone = lock(&ALONE);
    for integrity in [Integrity::Off, DIGESTS, DATA_CHECK] {
        for portion in [0, 1] {
            let dir = tempdir().unwrap();
            let (image, root) = (dir.path().join("image"), dir.path().join("root"));
            fs::create_dir(&root).unwrap();
            let options = Format2 {
                journal: 512,
                integrity,
                ..Format2::default()
            };
            format(&image, BLOCKS, &options).unwrap();
            let session = start(&image, &root);
            fs::write(root.join("old"), vec![1; 200 * B]).unwrap();
            session.stop().unwrap();
            let before = clear(&image);

            let session = start(&image, &root);
            let (at, steps) = channel();
            let (go, wait) = channel();
            PORTION.store(portion, Ordering::SeqCst);
            *lock(&TURNS) = Some((at, wait));
            let mut turns = 0;
            let answer = thread::scope(|scope| {
                let question = scope.spawn(|| statvfs(&root).unwrap().blocks_free());
                while !question.is_finished() {
                    if steps.recv_timeout(Duration::from_millis(5)).is_err() {
                        continue;
                    }
                    match turns {
                        0 => fs::write(root.join("new"), vec![2; 50 * B]).unwrap(),
                        1 => {
                            let mut options = OpenOptions::new();
                            let old = options.write(true).open(root.join("old")).unwrap();
                            let hole = FallocateFlags::FALLOC_FL_PUNCH_HOLE
                                | FallocateFlags::FALLOC_FL_KEEP_SIZE;
                            fallocate(&old, hole, 0, 150 * B as i64).unwrap();
                        }
                        // The ring has 512 blocks, so this comes past a checkpoint.
                        _ => {
                            for i in 0..150 {
                                let name = root.join(format!("small {i}"));
                                File::create(&name).unwrap().sync_all().unwrap();
                            }
                        }
                    }
                    turns += 1;
                    go.send(()).unwrap();
                }
                question.join().unwrap()
            });
            *lock(&TURNS) = None;
            PORTION.store(0, Ordering::SeqCst);
            let again = statvfs(&root).unwrap().blocks_free();
            session.stop().unwrap();
            let right = clear(&image);
            println!(
                "SPACE,{integrity:?},portion={portion},turns={turns},before={before},\
                 answer={answer},again={again},bitmap={right}"
            );
            // Four portions, of which the first allocation has counted one for itself.
            assert_eq!(turns, if portion == 1 { 3 } else { 1 });
            assert_ne!(right, before);
            assert_eq!((answer, again), (right, right));
        }
    }
}
