// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The memory of a running group, without FUSE: what an operation may ask for, what a
//! refusal leaves behind, and the two limits of the tables.

use super::{
    attributes::Wish,
    engine::{Engine, Reader, ReaderMemory},
    shortages::{
        LIMITS, asked, live, mounted, pending, pending_in, refusals, refuse, refuse_from,
        still_waiting,
    },
};
use crate::image::tests::{Call, calls, watch};
use astrafs_core::{
    BLOCK_SIZE, Block,
    format2::{
        envelope::canonical,
        fsck::{Code, Options},
        inode::{Device, record_crc},
        mkfs::Integrity,
        namespace::NewInode,
    },
};
use fuser::FileType;
use nix::libc::{EBADF, EINVAL, EIO, ENFILE, ENOENT, ENOMEM, ESTALE};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

/// What a change may ask for.
const PAGES: [&str; 2] = ["a metadata page", "a list of pages"];

/// Run on one group. It has the files `f0`, `f1`, ... from before the mount.
fn on_group(path: &Path, then: impl FnOnce(&Engine<'_>, &mut Reader)) {
    mounted(path, &[1], |ready| {
        let engine = &ready[0].engine;
        let mut reader = engine.reader(ReaderMemory::new().unwrap());
        then(engine, &mut reader);
    })
    .unwrap();
}

fn number(engine: &Engine<'_>, reader: &mut Reader, name: &str) -> Result<u64, i32> {
    let found = engine.lookup(reader, 1, name.as_bytes());
    found.map(|found| found.attr.ino.0)
}

/// Every name of the root with its size and its links.
fn names(engine: &Engine<'_>, reader: &mut Reader) -> BTreeMap<String, (u64, u32, u16)> {
    let fh = engine.open_directory(1).unwrap();
    let mut all = Vec::new();
    let mut each = |_, _, name: &[u8], _| {
        all.push(String::from_utf8(name.to_vec()).unwrap());
        true
    };
    engine.readdir(reader, 1, fh, 0, &mut each).unwrap();
    engine.release(fh).unwrap();
    let mut found = BTreeMap::new();
    for name in all.into_iter().filter(|name| !name.starts_with('.')) {
        let attr = engine.lookup(reader, 1, name.as_bytes()).unwrap().attr;
        found.insert(name, (attr.size, attr.nlink, attr.perm));
    }
    found
}

const MODE: Wish = Wish {
    mode: Some(0o4711),
    uid: None,
    gid: None,
    atime: None,
    mtime: None,
};

type Change = fn(&Engine<'_>, &mut Reader) -> Result<(), i32>;

/// Changes that need new pages in a group that has just been mounted.
const CHANGES: [(&str, Change); 9] = [
    ("create", |e, _| {
        let (_, fh) = e.file(1, b"new")?;
        e.release(fh)
    }),
    ("mkdir", |e, _| e.mkdir(1, b"new").map(drop)),
    ("symlink", |e, _| {
        e.symlink(1, b"new", b"to", Engine::me()).map(drop)
    }),
    ("unlink", |e, _| e.unlink(1, b"f0", false)),
    ("rename", |e, _| e.rename(1, b"f0", 1, b"f1", true)),
    ("resize", |e, r| {
        let file = number(e, r, "f0")?;
        e.resize(file, None, 10, &Wish::default()).map(drop)
    }),
    ("mknod", |e, _| {
        e.add(1, b"new", NewInode::Fifo, Engine::me()).map(drop)
    }),
    ("chmod", |e, r| {
        let file = number(e, r, "f0")?;
        e.set(file, &MODE).map(drop)
    }),
    ("resize and chmod", |e, r| {
        let file = number(e, r, "f0")?;
        e.resize(file, None, 10, &MODE).map(drop)
    }),
];

/// Refuse each page that a change asks for. The change has then not happened: no commit,
/// no write, the same names and the same bytes. The group goes on, and the same change
/// works at the next attempt.
#[test]
fn a_shortage_comes_before_the_change() {
    let dir = tempdir().unwrap();
    let (first, path) = (dir.path().join("first"), dir.path().join("image"));
    pending(&first, 512, &[2], Integrity::Off);
    for (name, change) in CHANGES {
        let (mut refused, mut lists) = (0, 0);
        loop {
            fs::copy(&first, &path).unwrap();
            let mut missed = false;
            on_group(&path, |engine, reader| {
                let before = names(engine, reader);
                let (commits, bytes) = (engine.stats().commits, fs::read(&path).unwrap());
                asked();
                watch();
                refuse(refused);
                let result = change(engine, reader);
                missed = !still_waiting();
                let requests = asked();
                lists += usize::from(missed && requests[refused].0 == PAGES[1]);
                assert!(
                    requests.iter().all(|(what, _)| PAGES.contains(what)),
                    "{name}: {requests:?}"
                );
                if !missed {
                    result.unwrap();
                    assert_eq!(requests.len(), refused);
                    return;
                }
                assert_eq!(result, Err(ENOMEM), "{name} {refused}");
                assert!(calls().iter().all(|(call, _)| *call == Call::Read));
                assert_eq!(engine.stats().commits, commits, "{name}");
                assert!(fs::read(&path).unwrap() == bytes);
                assert_eq!(names(engine, reader), before);
                engine.sync().unwrap();
                change(engine, reader).unwrap();
                assert_ne!(names(engine, reader), before);
                // Every reference came back.
                fill(engine, reader);
            });
            if !missed {
                break;
            }
            refused += 1;
        }
        println!("PAGES,{name},{refused} requests refused, {lists} of them for a list");
        assert!(lists >= 1 && refused >= lists + 2, "{name}");
    }
}

/// How a change to a file has ended after one page was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum End {
    /// Nothing has happened.
    None,
    /// Whole transactions at the front are durable, and the rest has not happened.
    Prefix,
    /// The change went on in smaller parts.
    Whole,
}

/// What one shortage has left.
struct Seen {
    end: End,
    /// Requests that were refused. At least one.
    refusals: usize,
    commits: u64,
    /// Bytes at the front of the range that have changed.
    done: usize,
}

/// A copy of the image as it is now, recovered on its own: the bytes of `name` and its
/// blocks. The check of the copy walks every tree and every mapping before.
fn from_the_bytes_alone(path: &Path, name: &str, length: usize) -> (Vec<u8>, u64) {
    let copy = path.with_extension("copy");
    fs::copy(path, &copy).unwrap();
    live(&copy);
    // This group's own calls go on afterwards.
    let own = calls();
    assert!(own.is_empty(), "the caller has not taken its calls");
    let mut found = None;
    on_group(&copy, |engine, reader| {
        let file = number(engine, reader, name).unwrap();
        found = Some(contents(engine, reader, file, length));
    });
    calls();
    fs::remove_file(&copy).unwrap();
    found.unwrap()
}

fn contents(engine: &Engine<'_>, reader: &mut Reader, file: u64, length: usize) -> (Vec<u8>, u64) {
    let fh = engine.open(file).unwrap();
    let mut bytes = Vec::new();
    while bytes.len() < length {
        let part = engine.read(reader, file, fh, bytes.len() as u64, 100_000);
        let part = part.unwrap();
        if part.is_empty() {
            break;
        }
        bytes.extend_from_slice(part);
    }
    engine.release(fh).unwrap();
    let attr = engine.getattr(reader, file).unwrap();
    assert_eq!(attr.size, bytes.len() as u64);
    (bytes, attr.blocks)
}

/// How long memory is short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Short {
    /// For one request.
    Once,
    /// From one request to the end of the operation.
    Stays,
}

/// So many of the requests of a first transaction are all alike: pages taken in advance.
const ALIKE: usize = 98;

/// Refuse every page that `change` asks for, one after the other in runs on copies of
/// `first`. `change` works on the file `f0` and gives the bytes done, or its error. `after`
/// says what the file holds after so many bytes.
///
/// `came` finds them in the bytes of the file after an error, which does not say it.
///
/// The first `skip` requests are never refused. They are the pages that a transaction takes
/// in advance, and the change in one transaction covers each of them.
///
/// Each refusal is counted once, by its end. The last run asks for all its pages and gets
/// them, and is no refusal.
fn refuse_each_page(
    first: &Path,
    (short, skip): (Short, usize),
    length: usize,
    change: impl Fn(&Engine<'_>, u64, u64) -> Result<usize, i32>,
    before: &[u8],
    after: impl Fn(usize) -> Vec<u8>,
    came: impl Fn(&[u8]) -> usize,
) -> (Vec<Seen>, u64) {
    let path = first.with_extension("work");
    let mut seen = Vec::new();
    loop {
        let refused = skip + seen.len();
        fs::copy(first, &path).unwrap();
        let mut control = None;
        on_group(&path, |engine, reader| {
            let file = number(engine, reader, "f0").unwrap();
            let other = number(engine, reader, "f1").unwrap();
            let (old, others) = (
                contents(engine, reader, file, usize::MAX),
                contents(engine, reader, other, usize::MAX),
            );
            assert_eq!(old.0, before);
            let fh = engine.open(file).unwrap();
            let start = engine.stats();
            watch();
            // Each run lets one more request pass before the first refusal.
            let (result, refusals) = match short {
                Short::Once => {
                    refuse(refused);
                    let result = change(engine, file, fh);
                    (result, usize::from(!still_waiting()))
                }
                Short::Stays => {
                    refuse_from(refused);
                    let result = change(engine, file, fh);
                    (result, refusals())
                }
            };
            let calls = calls();
            let stats = engine.stats();
            let commits = stats.commits - start.commits;
            let writes = calls.iter().filter(|(call, _)| *call == Call::Write);
            let flushes = calls
                .iter()
                .filter(|(call, _)| matches!(call, Call::EnterSync | Call::Sync));
            assert_eq!(
                (writes.count() as u64, flushes.count() as u64),
                (
                    stats.commit_writes + stats.checkpoint_writes
                        - start.commit_writes
                        - start.checkpoint_writes,
                    stats.commit_flushes + stats.checkpoint_flushes
                        - start.commit_flushes
                        - start.checkpoint_flushes
                ),
                "{refused}"
            );
            // What has changed says how far it came. The answer has to agree.
            let now = contents(engine, reader, file, usize::MAX);
            let done = match result {
                Ok(done) => done,
                Err(code) => {
                    assert_eq!(code, ENOMEM);
                    came(&now.0)
                }
            };
            assert!(now.0 == after(done), "{refused}: {done}");
            assert_eq!(contents(engine, reader, other, usize::MAX), others);
            let end = match (done, commits) {
                (0, 0) => End::None,
                (done, 1..) if done == length => End::Whole,
                (_, 1..) => End::Prefix,
                other => panic!("{refused}: {other:?}"),
            };
            if end == End::None {
                assert!(calls.iter().all(|(call, _)| *call == Call::Read));
                assert_eq!((result, &now), (Err(ENOMEM), &old));
            }
            assert_eq!(from_the_bytes_alone(&path, "f0", usize::MAX), now);
            if refusals != 0 {
                seen.push(Seen {
                    end,
                    refusals,
                    commits,
                    done,
                });
            } else {
                assert_eq!((end, result), (End::Whole, Ok(length)));
                control = Some(commits);
            }
            // The same again works, and so does everything after it.
            assert_eq!(change(engine, file, fh), Ok(length));
            assert!(contents(engine, reader, file, usize::MAX).0 == after(length));
            engine.release(fh).unwrap();
            fill(engine, reader);
        });
        if let Some(commits) = control {
            return (seen, commits);
        }
    }
}

/// Print the ends of all shortages, and give how many there are of each kind: none, a
/// prefix, all of it.
fn sum_up(what: &str, short: Short, seen: &[Seen], control: u64) -> [usize; 3] {
    let kinds = [End::None, End::Prefix, End::Whole];
    let counts = kinds.map(|end| seen.iter().filter(|s| s.end == end).count());
    let prefixes: BTreeSet<_> = seen
        .iter()
        .filter(|s| s.end == End::Prefix)
        .map(|s| (s.commits, s.done))
        .collect();
    let refusals: usize = seen.iter().map(|s| s.refusals).sum();
    let [none, prefix, whole] = counts;
    println!(
        "PAGES,{what},short={short:?},runs with a refusal={},refusals={refusals},none={none},\
         prefix={prefix} {prefixes:?},whole={whole},and one control with {control} commits",
        seen.len()
    );
    assert_eq!(counts.iter().sum::<usize>(), seen.len());
    counts
}

/// What the file `f0` holds after a write of the front of `bytes`.
fn written(bytes: &[u8], done: usize) -> Vec<u8> {
    let mut all = vec![1; 100];
    all.resize(done.max(100), 0);
    all[..done].copy_from_slice(&bytes[..done]);
    all
}

fn write_with_shortages(first: &Path, short: Short, skip: usize, length: u32) -> ([usize; 3], u64) {
    let bytes: Vec<_> = (0..length).map(|i| (i % 241) as u8 + 7).collect();
    let change = |engine: &Engine<'_>, file, fh| {
        let done = engine.write(file, fh, 0, &bytes)?;
        Ok(done as usize)
    };
    let after = |done| written(&bytes, done);
    let (seen, control) = refuse_each_page(
        first,
        (short, skip),
        bytes.len(),
        change,
        &[1; 100],
        after,
        |_| 0,
    );
    let what = format!("write of {length} bytes");
    (sum_up(&what, short, &seen, control), control)
}

/// A write in one transaction: a refusal comes before it, or it goes on without the page.
/// What it reports as written is there, and nothing else.
#[test]
fn a_shortage_never_hides_what_is_written() {
    let dir = tempdir().unwrap();
    let first = dir.path().join("first");
    pending(&first, 512, &[2], Integrity::Off);
    for short in [Short::Once, Short::Stays] {
        let ([none, prefix, _], control) = write_with_shortages(&first, short, 0, 9_000);
        assert_eq!((prefix, control), (0, 1));
        assert!(none >= 2);
    }
}

/// A write that needs several transactions, which is more than one request of the kernel
/// has. A shortage that lasts ends it after the transactions before, and the answer says
/// how much is durable.
#[test]
fn a_shortage_after_a_commit_ends_a_write_short() {
    let dir = tempdir().unwrap();
    let first = dir.path().join("first");
    // Room for the file twice, because a change takes new blocks.
    pending_in(&first, 512, 600, &[2], Integrity::Off);
    let ([none, _, whole], control) = write_with_shortages(&first, Short::Once, ALIKE, 600_000);
    assert!(control >= 2 && none >= 2 && whole >= 2, "{control}");
    let ([none, prefix, _], control) = write_with_shortages(&first, Short::Stays, ALIKE, 600_000);
    assert!(control >= 2 && none >= 2 && prefix >= 1, "{control}");
}

/// The same for a hole. `fallocate` cannot say how far it came, so it fails, and the front
/// of the range can be a hole already. The next call ends it.
///
/// This takes a later transaction that is larger than all before it. Otherwise it needs no
/// new page: the pages of the older ones are free after a checkpoint, and the mount runs one
/// by itself. Here the second one changes a block more than the first.
#[test]
fn a_shortage_after_a_commit_leaves_part_of_a_hole() {
    let dir = tempdir().unwrap();
    let first = dir.path().join("first");
    pending_in(&first, 512, 2_400, &[2], Integrity::Off);
    // Every other block of the file, and none beside another one on the disk. A transaction
    // can free only so many extents.
    let blocks = 2 * 500;
    on_group(&first, |engine, reader| {
        let [one, two] = ["f0", "f1"].map(|name| number(engine, reader, name).unwrap());
        let [file, other] = [one, two].map(|n| engine.open(n).unwrap());
        for at in (0..blocks).step_by(2) {
            let block = [at as u8 | 1; BLOCK_SIZE];
            let to = (at * BLOCK_SIZE) as u64;
            engine.write(one, file, to, &block).unwrap();
            engine.write(two, other, to, &block).unwrap();
        }
        engine.release(file).unwrap();
        engine.release(other).unwrap();
        engine.checkpoint().unwrap();
    });
    let size = (blocks - 1) * BLOCK_SIZE;
    let from = 260 * BLOCK_SIZE;
    let mut before = vec![0; size];
    for at in (0..blocks).step_by(2) {
        before[at * BLOCK_SIZE..][..BLOCK_SIZE].fill(at as u8 | 1);
    }
    let after = |done: usize| {
        let mut all = before.clone();
        all[from..][..done].fill(0);
        all
    };
    let change = |engine: &Engine<'_>, file, fh| {
        engine.punch(file, fh, from as u64, (size - from) as u64)?;
        Ok(size - from)
    };
    let came = |now: &[u8]| {
        let left = now[from..].iter().position(|b| *b != 0);
        left.unwrap_or(size - from)
    };
    for short in [Short::Once, Short::Stays] {
        let (seen, control) = refuse_each_page(
            &first,
            (short, ALIKE),
            size - from,
            change,
            &before,
            after,
            came,
        );
        let [none, prefix, _] = sum_up("punch of 370 extents", short, &seen, control);
        assert!(control >= 2 && none >= 2, "{control}");
        assert_eq!(prefix != 0, short == Short::Stays, "{short:?}");
    }
}

/// The background thread waits out a shortage and then does its work.
#[test]
fn the_background_thread_outlives_a_shortage() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path, 512, &[1], Integrity::Off);
    on_group(&path, |engine, _| {
        let (attr, fh) = engine.file(1, b"new").unwrap();
        engine.write(attr.ino.0, fh, 0, &[3; 50_000]).unwrap();
        engine.release(fh).unwrap();
        engine.unlink(1, b"new", false).unwrap();
        assert_eq!(engine.stats().reclaim_steps, 0);
        thread::scope(|scope| {
            let keeper = scope.spawn(|| {
                refuse(0);
                engine.keep();
                still_waiting()
            });
            let start = Instant::now();
            while engine.stats().reclaim_steps == 0 && start.elapsed() < Duration::from_secs(20) {
                thread::sleep(Duration::from_millis(5));
            }
            engine.stop();
            assert!(!keeper.join().unwrap(), "nothing was refused");
        });
        assert_ne!(engine.stats().reclaim_steps, 0);
        engine.sync().unwrap();
    });
}

/// Open references up to the limit, and give them back.
fn fill(engine: &Engine<'_>, reader: &mut Reader) {
    let file = number(engine, reader, "f1").unwrap();
    let all: Vec<_> = (0..LIMITS.open_files)
        .map(|i| match i % 2 {
            0 => engine.open(file).unwrap(),
            _ => engine.open_directory(1).unwrap(),
        })
        .collect();
    assert_eq!(engine.open(file), Err(ENFILE));
    assert_eq!(engine.open_directory(1), Err(ENFILE));
    for fh in all {
        engine.release(fh).unwrap();
        assert_eq!(engine.release(fh), Err(EBADF));
    }
}

/// At the limit a create is refused before its transaction, and a truncate by name still
/// has its place. Nothing here asks for memory but the pages of the transactions.
#[test]
fn a_full_table_refuses_before_the_change() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path, 512, &[3], Integrity::Off);
    on_group(&path, |engine, reader| {
        let file = number(engine, reader, "f0").unwrap();
        for _ in 0..3 {
            let held: Vec<_> = (0..LIMITS.open_files)
                .map(|_| engine.open(file).unwrap())
                .collect();
            let (before, commits) = (names_by_lookup(engine, reader), engine.stats().commits);
            assert_eq!(engine.file(1, b"new").err(), Some(ENFILE));
            assert_eq!(engine.open(file), Err(ENFILE));
            assert_eq!(engine.stats().commits, commits);
            assert_eq!(names_by_lookup(engine, reader), before);
            // Twice, because the one place more has to come back.
            for size in [50, 100] {
                let other = number(engine, reader, "f1").unwrap();
                assert_eq!(
                    engine
                        .resize(other, None, size, &Wish::default())
                        .unwrap()
                        .size,
                    size
                );
            }
            // The limit is about references of the kernel only.
            engine.mkdir(1, b"dir").unwrap();
            engine.unlink(1, b"dir", true).unwrap();
            asked();
            for fh in held {
                engine.release(fh).unwrap();
            }
            assert_eq!(asked(), []);
        }
        let (_, fh) = engine.file(1, b"new").unwrap();
        engine.release(fh).unwrap();
        fill(engine, reader);
    });
}

/// No place has a number left, but one for a truncate by name: like a full table, and for
/// the rest of the mount. A create does not come to its transaction.
#[test]
fn without_numbers_a_create_is_refused_before_the_change() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path, 512, &[3], Integrity::Off);
    on_group(&path, |engine, reader| {
        // One place is used up, and the others have one number each.
        engine.age(3, &[1, 0, 1, 1]);
        let (file, other) = (
            number(engine, reader, "f0").unwrap(),
            number(engine, reader, "f1").unwrap(),
        );
        let (_, made) = engine.file(1, b"made").unwrap();
        let held = engine.open(file).unwrap();
        for step in 0..3 {
            match step {
                0 => {}
                1 => engine.release(made).unwrap(),
                _ => engine.release(held).unwrap(),
            }
            let (before, commits) = (names_by_lookup(engine, reader), engine.stats().commits);
            watch();
            assert_eq!(engine.file(1, b"new").err(), Some(ENFILE), "{step}");
            assert!(calls().iter().all(|(call, _)| *call == Call::Read));
            assert_eq!(engine.open(file), Err(ENFILE));
            assert_eq!(engine.open_directory(1), Err(ENFILE));
            assert_eq!(engine.stats().commits, commits);
            assert_eq!(names_by_lookup(engine, reader), before);
        }
        for stale in [made, held] {
            assert_eq!(engine.release(stale), Err(EBADF));
            assert_eq!(engine.write(file, stale, 0, b"x"), Err(EBADF));
            assert_eq!(engine.read(reader, file, stale, 0, 1).err(), Some(EBADF));
        }
        // The last number is for a truncate by name. After it that is refused as well, and
        // before its transaction.
        assert_eq!(
            engine
                .resize(other, None, 50, &Wish::default())
                .unwrap()
                .size,
            50
        );
        let commits = engine.stats().commits;
        assert_eq!(
            engine.resize(other, None, 60, &Wish::default()).err(),
            Some(ENFILE)
        );
        assert_eq!(engine.stats().commits, commits);
        assert_eq!(engine.getattr(reader, other).unwrap().size, 50);
        // What needs no open reference goes on, and no inode is held by a lost one.
        engine.mkdir(1, b"dir").unwrap();
        let gone = number(engine, reader, "f2").unwrap();
        engine.unlink(1, b"f2", false).unwrap();
        assert_eq!(engine.getattr(reader, gone).unwrap().nlink, 0);
        engine.sync().unwrap();
        engine.checkpoint().unwrap();
    });
    // Only this mount had no numbers.
    on_group(&path, |engine, reader| {
        assert!(names(engine, reader).contains_key("made"));
        engine.age(8, &[]);
        fill(engine, reader);
    });
}

fn names_by_lookup(engine: &Engine<'_>, reader: &mut Reader) -> Vec<Result<u64, i32>> {
    ["f0", "f1", "f2", "new"]
        .map(|name| number(engine, reader, name))
        .into()
}

/// Removed inodes: an open file keeps its own, a removed directory is known until the limit
/// pushes it out, and giving back what is gone never needs memory.
#[test]
fn what_is_removed_stays_known_up_to_the_limit() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path, 512, &[3], Integrity::Off);
    on_group(&path, |engine, reader| {
        let known = || engine.removed.load(std::sync::atomic::Ordering::Relaxed);
        // An open file loses its last name, by a rename onto it, and then its reference.
        let file = number(engine, reader, "f1").unwrap();
        let fh = engine.open(file).unwrap();
        engine.rename(1, b"f0", 1, b"f1", true).unwrap();
        assert_eq!(known(), 0);
        assert_eq!(engine.read(reader, file, fh, 0, 200).unwrap(), [1; 100]);
        asked();
        watch();
        engine.release(fh).unwrap();
        assert_eq!(asked(), []);
        assert!(calls().iter().all(|(call, _)| *call == Call::Read));
        assert_eq!(known(), 1);
        assert_eq!(engine.getattr(reader, file).unwrap().nlink, 0);
        assert_eq!(engine.open(file), Err(ESTALE));

        // An open directory goes, and a second open of it finds nothing in it.
        let gone = engine.mkdir(1, b"gone").unwrap().ino.0;
        let fh = engine.open_directory(gone).unwrap();
        engine.unlink(1, b"gone", true).unwrap();
        assert_eq!(known(), 2);
        let empty = engine.open_directory(gone).unwrap();
        for fh in [fh, empty] {
            let none = |_, _, _: &[u8], _| panic!("an entry of a removed directory");
            engine.readdir(reader, gone, fh, 0, none).unwrap();
            asked();
            engine.release(fh).unwrap();
            assert_eq!(asked(), []);
        }
        assert_eq!(known(), 2);

        // One more than the limit, twice around: the oldest goes each time.
        let mut all = vec![file, gone];
        for i in 0..2 * LIMITS.inode_state + 1 {
            let made = engine.mkdir(1, b"next").unwrap().ino.0;
            engine.unlink(1, b"next", true).unwrap();
            all.push(made);
            let first = all.len().saturating_sub(LIMITS.inode_state);
            for (at, number) in all.iter().enumerate() {
                let found = engine.getattr(reader, *number).map(|a| a.nlink);
                assert_eq!(
                    found,
                    if at < first { Err(ESTALE) } else { Ok(0) },
                    "{i} {at}"
                );
            }
            assert_eq!(known(), all.len().min(LIMITS.inode_state));
        }
        asked();
        for number in all {
            engine.forget(number);
        }
        assert_eq!((asked(), known()), (vec![], 0));
        assert_eq!(number(engine, reader, "gone"), Err(ENOENT));
        // Reclamation of all that runs, and the names that are left are the right ones.
        assert_eq!(
            names(engine, reader).into_keys().collect::<Vec<_>>(),
            ["f1", "f2"]
        );
        fill(engine, reader);
    });
}

/// Write into the record of inode `number` of an image at rest with one leaf of inodes, and
/// give all sums their new values.
fn plant(path: &Path, number: u64, at: usize, bytes: &[u8]) {
    let mut image = fs::read(path).unwrap();
    let word = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let anchor = &image[2 * BLOCK_SIZE..][..BLOCK_SIZE];
    assert_eq!((&anchor[..8], anchor[72]), (&b"AFS2ANCH"[..], 0));
    let home = word(anchor, 64) as usize * BLOCK_SIZE;
    let leaf: &mut Block = (&mut image[home..home + BLOCK_SIZE]).try_into().unwrap();
    let mut slots = leaf[64..].chunks_mut(256);
    let record = slots.find(|r| r[..8] == number.to_le_bytes()).unwrap();
    record[at..at + bytes.len()].copy_from_slice(bytes);
    let sum = record_crc((&*record).try_into().unwrap());
    record[252..].copy_from_slice(&sum.to_le_bytes());
    let sum = canonical(leaf);
    leaf[4092..].copy_from_slice(&sum.to_le_bytes());
    fs::write(path, image).unwrap();
}

/// A device number that Linux cannot have fails what shows it, before any change. All the
/// other inodes of the same leaf work.
#[test]
fn a_bad_device_number_fails_one_inode() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path, 512, &[2], Integrity::Off);
    let mut number = 0;
    on_group(&path, |engine, _| {
        let new = NewInode::CharDevice(Device::new(1, 3).unwrap());
        let made = engine.add(1, b"null", new, Engine::me()).unwrap();
        assert_eq!(made.attr.rdev, 0x103);
        number = made.attr.ino.0;
        engine.sync().unwrap();
        engine.checkpoint().unwrap();
    });
    // A group that was not unmounted has old totals, which is no damage.
    let codes = || -> Vec<_> {
        let checked = super::check(&path, Options::default()).unwrap().unwrap();
        let codes = checked.findings.iter().map(|f| f.code);
        codes.filter(|c| *c != Code::FreeCount).collect()
    };
    assert_eq!(codes(), []);
    plant(&path, number, 112, &4_096u32.to_le_bytes());
    assert_eq!(codes(), [Code::DeviceNumber]);
    on_group(&path, |engine, reader| {
        let commits = engine.stats().commits;
        assert_eq!(engine.lookup(reader, 1, b"null").err(), Some(EIO));
        assert_eq!(engine.getattr(reader, number).err(), Some(EIO));
        assert_eq!(engine.set(number, &MODE).err(), Some(EIO));
        assert_eq!(engine.link(number, 1, b"other").err(), Some(EIO));
        assert_eq!(engine.stats().commits, commits);
        let mut all = Vec::new();
        let fh = engine.open_directory(1).unwrap();
        let mut each = |inode, kind, name: &[u8], _| {
            all.push((name.to_vec(), inode, kind));
            true
        };
        engine.readdir(reader, 1, fh, 0, &mut each).unwrap();
        engine.release(fh).unwrap();
        assert!(all.contains(&(b"null".to_vec(), number, FileType::CharDevice)));
        let file = number_of(engine, reader, "f0");
        assert_eq!(engine.set(file, &MODE).unwrap().perm, 0o4711);
        // It can go. That needs no device number, and the change is no error.
        engine.unlink(1, b"null", false).unwrap();
        assert_eq!(engine.getattr(reader, number).err(), Some(ESTALE));
    });
    assert_eq!(codes(), []);
}

fn number_of(engine: &Engine<'_>, reader: &mut Reader, name: &str) -> u64 {
    number(engine, reader, name).unwrap()
}

/// The generation of an inode is the same in each answer, whatever changes and after a
/// restart. No other inode has the pair of number and generation.
#[test]
fn an_entry_has_the_generation_of_its_inode() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path, 512, &[0], Integrity::Off);
    let mut made = Vec::new();
    on_group(&path, |engine, _| {
        for name in [b"a", b"b"] {
            let (entry, fh) = engine.create(1, name, Engine::me()).unwrap();
            engine.release(fh).unwrap();
            made.push((entry.attr.ino.0, entry.generation));
        }
        let dir = engine.add(1, b"d", NewInode::Directory, Engine::me());
        let dir = dir.unwrap();
        let link = engine.symlink(1, b"l", b"to", Engine::me()).unwrap();
        made.push((dir.attr.ino.0, dir.generation));
        made.push((link.attr.ino.0, link.generation));
        let mut generations: Vec<_> = made.iter().map(|m| m.1).collect();
        generations.dedup();
        assert_eq!(generations.len(), 4, "each has a transaction of its own");
        let a = made[0];
        engine.set(a.0, &MODE).unwrap();
        engine.resize(a.0, None, 5_000, &MODE).unwrap();
        let linked = engine.link(a.0, dir.attr.ino.0, b"a2").unwrap();
        assert_eq!((linked.attr.ino.0, linked.generation), a);
        engine.rename(1, b"a", 1, b"b", true).unwrap();
    });
    on_group(&path, |engine, reader| {
        let found = |r: &mut Reader, dir, name: &[u8]| {
            let entry = engine.lookup(r, dir, name).unwrap();
            (entry.attr.ino.0, entry.generation)
        };
        assert_eq!(found(reader, 1, b"b"), made[0]);
        assert_eq!(found(reader, made[2].0, b"a2"), made[0]);
        assert_eq!(found(reader, 1, b"d"), made[2]);
        assert_eq!(found(reader, 1, b"l"), made[3]);
        // The number of the replaced file does not come back.
        let (new, fh) = engine.create(1, b"new", Engine::me()).unwrap();
        engine.release(fh).unwrap();
        assert!(made.iter().all(|m| m.0 < new.attr.ino.0));
        assert!(made.iter().all(|m| m.1 < new.generation));
    });
}

/// What the table of removed inodes knows is for `getattr`. A change of such an inode is
/// refused, and nothing brings it back.
#[test]
fn a_removed_inode_cannot_change() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path, 512, &[2], Integrity::Off);
    on_group(&path, |engine, reader| {
        let gone = number_of(engine, reader, "f0");
        let fifo = engine.add(1, b"p", NewInode::Fifo, Engine::me());
        let fifo = fifo.unwrap().attr.ino.0;
        for name in [&b"f0"[..], b"p"] {
            engine.unlink(1, name, false).unwrap();
        }
        engine.sync().unwrap();
        for number in [gone, fifo] {
            let old = engine.getattr(reader, number).unwrap();
            assert_eq!((old.nlink, old.blocks), (0, 0));
            let commits = engine.stats().commits;
            assert_eq!(engine.set(number, &MODE).err(), Some(ESTALE));
            assert!(engine.resize(number, None, 0, &MODE).is_err());
            assert!(engine.link(number, 1, b"back").is_err());
            assert_eq!(engine.stats().commits, commits);
            assert_eq!(engine.getattr(reader, number).unwrap(), old);
        }
        // A directory is the same after its last close. Until then it changes as ever.
        let made = engine.add(1, b"d", NewInode::Directory, Engine::me());
        let dir = made.unwrap().attr.ino.0;
        let open = engine.open_directory(dir).unwrap();
        engine.unlink(1, b"d", true).unwrap();
        let changed = engine.set(dir, &MODE).unwrap();
        assert_eq!(
            (changed.nlink, changed.perm),
            (0, MODE.mode.unwrap() as u16)
        );
        assert_eq!(engine.getattr(reader, dir).unwrap(), changed);
        engine.release(open).unwrap();
        assert_eq!(engine.set(dir, &MODE).err(), Some(ESTALE));
        assert_eq!(engine.getattr(reader, dir).unwrap(), changed);
        let file = number_of(engine, reader, "f1");
        // A refused part refuses the whole request.
        let before = engine.getattr(reader, file).unwrap();
        let wrong = Wish {
            gid: Some(u32::MAX),
            ..MODE
        };
        assert_eq!(engine.set(file, &wrong).err(), Some(EINVAL));
        assert_eq!(engine.resize(file, None, 1, &wrong).err(), Some(EINVAL));
        assert_eq!(engine.getattr(reader, file).unwrap(), before);
    });
}
