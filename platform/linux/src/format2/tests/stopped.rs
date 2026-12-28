// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! `statvfs` of a group that has stopped, through a real mount of two groups (D1 of
//! AFS-META2c-FIX3). The mount has no cache of metadata blocks, so that what a question
//! needs really comes from the device, and a count takes one bitmap block at a time.

use super::{
    space::{PORTION, TURNS, start_groups},
    *,
};
use astrafs_core::format2::{
    envelope::canonical,
    inode::record_crc,
    layout::{GroupLayout, Layout},
};
use nix::{errno::Errno, sys::statvfs::statvfs};
use std::sync::mpsc::channel;

/// Two bitmap blocks for each group.
const BLOCKS: u64 = 2 + 2 * 40_000;

fn group(id: u32) -> GroupLayout {
    let layout = Layout::new(BLOCKS, 2, 512).unwrap();
    let group = layout.group(id - 1).unwrap();
    assert_eq!((group.id(), group.bitmap_blocks()), (id, 2));
    group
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

/// Clear bits of the bitmap homes of a group at rest, and what its reserve leaves.
fn right(image: &Path, id: u32) -> (u64, u64) {
    let group = group(id);
    let homes = group.bitmap_start()..group.bitmap_start() + 2;
    let free = homes
        .flat_map(|home| page(image, home)[64..64 + 4028].to_vec())
        .map(|b| u64::from(b.count_zeros()))
        .sum();
    let anchor = page(image, group.start());
    let reserve = u64::from_le_bytes(anchor[128..136].try_into().unwrap());
    assert!(reserve > 0);
    (free, free - reserve)
}

fn ask(root: &Path) -> Result<(u64, u64), Errno> {
    let space = statvfs(root)?;
    Ok((space.blocks_free(), space.blocks_available()))
}

/// Two groups with a file each. The one of group 1 has a wrong count of its blocks,
/// which only a use of the file meets.
fn volume(dir: &Path, integrity: Integrity) -> (PathBuf, [PathBuf; 2]) {
    let image = dir.join("image");
    let roots = ["one", "two"].map(|name| dir.join(name));
    roots.iter().for_each(|root| fs::create_dir(root).unwrap());
    let options = Format2 {
        groups: 2,
        journal: 512,
        integrity,
    };
    format(&image, BLOCKS, &options).unwrap();
    let mounted = Two::start(&image, &roots);
    for root in &roots {
        fs::write(root.join("file"), vec![1; 9 * B]).unwrap();
    }
    mounted.stop().unwrap();

    let anchor = page(&image, group(1).start());
    let home = u64::from_le_bytes(anchor[64..72].try_into().unwrap());
    let mut leaf = page(&image, home);
    let mut records = leaf[64..64 + 15 * 256].chunks_mut(256);
    let record = records.find(|r| r[..8] == 2_u64.to_le_bytes()).unwrap();
    record[48] += 1;
    let crc = record_crc((&*record).try_into().unwrap());
    record[252..].copy_from_slice(&crc.to_le_bytes());
    let crc = canonical(&leaf);
    leaf[4092..].copy_from_slice(&crc.to_le_bytes());
    put(&image, home, &leaf);
    (image, roots)
}

struct Two([Session; 2]);

impl Two {
    fn start(image: &Path, roots: &[PathBuf; 2]) -> Self {
        let limits = MountLimits {
            cache_bytes: 0,
            ..MountLimits::default()
        };
        let server = start_groups(image, roots, limits);
        let [one, two] = roots.clone();
        Self([
            Session {
                dir: one,
                server: Some(server),
            },
            Session {
                dir: two,
                server: None,
            },
        ])
    }

    fn stop(self) -> io::Result<()> {
        let [one, two] = self.0;
        two.detach();
        drop(two);
        one.stop()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Counted {
    Nothing,
    Part,
    Whole,
}
const COUNTS: [Counted; 3] = [Counted::Nothing, Counted::Part, Counted::Whole];

/// Let `event` happen when the count of the first group is where `counted` says, and
/// return the first answer after it. The question of a part begins before the event.
fn at(counted: Counted, root: &Path, event: impl FnOnce()) -> (Result<(u64, u64), Errno>, usize) {
    if counted == Counted::Whole {
        ask(root).unwrap();
    }
    if counted != Counted::Part {
        event();
        return (ask(root), 0);
    }
    let (at, steps) = channel();
    let (go, wait) = channel();
    *lock(&TURNS) = Some((at, wait));
    let (mut turns, mut event) = (0, Some(event));
    let answer = scope(|scope| {
        let question = scope.spawn(|| ask(root));
        while !question.is_finished() {
            if steps.recv_timeout(Duration::from_millis(5)).is_err() {
                continue;
            }
            turns += 1;
            // One bitmap block of two is counted.
            if turns == 2 {
                event.take().unwrap()();
            }
            go.send(()).unwrap();
        }
        question.join().unwrap()
    });
    *lock(&TURNS) = None;
    assert!(event.is_none(), "no part");
    (answer, turns)
}

/// The second group takes a change and has the right number, at once and at rest.
fn second_works(root: &Path) -> (u64, u64) {
    let before = ask(root).unwrap();
    fs::write(root.join("new"), vec![2; 50 * B]).unwrap();
    let after = ask(root).unwrap();
    assert!((50..60).contains(&(before.0 - after.0)));
    after
}

fn one_block_at_a_time() -> impl Drop {
    struct Usual;
    impl Drop for Usual {
        fn drop(&mut self) {
            PORTION.store(0, Ordering::SeqCst);
        }
    }
    PORTION.store(1, Ordering::SeqCst);
    Usual
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Nothing,
    Metadata,
    Write,
    Flush,
}

#[test]
#[ignore = "requires FUSE"]
fn only_a_readable_group_has_an_answer() {
    let _alone = lock(&ALONE);
    let _usual = one_block_at_a_time();
    for integrity in [Integrity::Off, DIGESTS, DATA_CHECK] {
        let dir = tempdir().unwrap();
        let (image, roots) = volume(dir.path(), integrity);
        for how in [Stop::Nothing, Stop::Metadata, Stop::Write, Stop::Flush] {
            for counted in COUNTS {
                let what = format!("{integrity:?},{how:?},{counted:?}");
                let copy = dir.path().join("copy");
                fs::copy(&image, &copy).unwrap();
                let expected = [1, 2].map(|id| right(&copy, id));
                let recorder = Recorder::over(&copy);
                let mounted = Two::start(&recorder.image(), &roots);
                let new = roots[0].join("new");
                let (answer, turns) = at(counted, &roots[0], || match how {
                    Stop::Nothing => {}
                    Stop::Metadata => {
                        assert_eq!(code(fs::read(roots[0].join("file"))), EIO);
                    }
                    Stop::Write => {
                        recorder.arm(Fault::Write { skip: 0 });
                        assert_eq!(code(File::create(&new)), EIO);
                    }
                    Stop::Flush => {
                        recorder.arm(Fault::Flush { skip: 0 });
                        assert_eq!(code(File::create(&new)), EIO);
                    }
                });
                println!("STOPPED,{what},{answer:?},bitmap={expected:?},turns={turns}");
                let readable = matches!(how, Stop::Nothing | Stop::Metadata);
                let right_answer = if readable {
                    Ok(expected[0])
                } else {
                    Err(Errno::EIO)
                };
                assert_eq!(answer, right_answer, "{what}");
                assert_eq!(turns, if counted == Counted::Part { 2 } else { 0 });
                assert_eq!(ask(&roots[0]), right_answer, "{what}: again");
                let events = recorder.len();
                let later = File::create(roots[0].join("later")).map(drop);
                assert_eq!(later.is_ok(), how == Stop::Nothing, "{what}");
                assert!(recorder.len() == events || how == Stop::Nothing, "{what}");
                let after = if readable {
                    assert_eq!(ask(&roots[1]), Ok(expected[1]), "{what}");
                    Some(second_works(&roots[1]))
                } else {
                    // The failure is one of the image, which both groups share.
                    assert_eq!(ask(&roots[1]), Err(Errno::EIO), "{what}");
                    assert_eq!(code(File::create(roots[1].join("new"))), EIO);
                    assert_eq!(recorder.len(), events, "{what}");
                    None
                };
                let ended = mounted.stop();
                assert_eq!(ended.is_ok(), how == Stop::Nothing, "{what}: {ended:?}");
                drop(recorder);
                if let Some(after) = after {
                    assert_eq!(right(&copy, 2), after, "{what}");
                }
                // The next mount has all numbers again.
                let mounted = Two::start(&copy, &roots);
                let now = ask(&roots[0]).unwrap();
                assert!(ask(&roots[1]).is_ok());
                mounted.stop().unwrap();
                assert_eq!(right(&copy, 1), now, "{what}: the next mount");
            }
        }
    }
}

/// Damage or a failed read where the question itself looks. A read that fails on Linux
/// ends the whole image, so to ask again needs a new mount.
#[test]
#[ignore = "requires FUSE"]
fn harm_below_the_question() {
    let _alone = lock(&ALONE);
    let _usual = one_block_at_a_time();
    for integrity in [Integrity::Off, DIGESTS, DATA_CHECK] {
        let dir = tempdir().unwrap();
        let (image, roots) = volume(dir.path(), integrity);
        let expected = right(&image, 1);
        for (place, home) in [
            ("bitmap", group(1).bitmap_start() + 1),
            ("anchor", group(1).start()),
        ] {
            for damages in [true, false] {
                for counted in COUNTS {
                    let what = format!("{integrity:?},{place},damages={damages},{counted:?}");
                    let good = page(&image, home);
                    let recorder = Recorder::over(&image);
                    let mounted = Two::start(&recorder.image(), &roots);
                    let (answer, _) = at(counted, &roots[0], || {
                        if damages {
                            let mut bad = good;
                            bad[100] ^= 1;
                            put(&image, home, &bad);
                        } else {
                            let block = home as usize;
                            recorder.arm(Fault::Read { block });
                        }
                    });
                    println!("STOPPED,{what},{answer:?},bitmap={expected:?}");
                    let known = place == "bitmap" && counted == Counted::Whole;
                    let right_answer = if known { Ok(expected) } else { Err(Errno::EIO) };
                    assert_eq!(answer, right_answer, "{what}");
                    // The block is well again.
                    put(&image, home, &good);
                    recorder.release();
                    let again = ask(&roots[0]);
                    println!("STOPPED,{what},again={again:?}");
                    let returns = known || damages;
                    let right_answer = if returns {
                        Ok(expected)
                    } else {
                        Err(Errno::EIO)
                    };
                    assert_eq!(again, right_answer, "{what}");
                    if !known {
                        let events = recorder.len();
                        assert_eq!(code(File::create(roots[0].join("new"))), EIO);
                        assert_eq!(recorder.len(), events, "{what}");
                    }
                    assert_eq!(ask(&roots[1]).is_ok(), returns, "{what}");
                    assert_eq!(mounted.stop().is_ok(), known, "{what}");
                    drop(recorder);
                    let mounted = Two::start(&image, &roots);
                    assert_eq!(ask(&roots[0]), Ok(expected), "{what}: the next mount");
                    second_works(&roots[1]);
                    fs::remove_file(roots[1].join("new")).unwrap();
                    mounted.stop().unwrap();
                }
            }
        }
    }
}
