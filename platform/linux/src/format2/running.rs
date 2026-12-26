// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The memory of a running group, without FUSE: what an operation may ask for, what a
//! refusal leaves behind, and the two limits of the tables.

use super::{
    engine::{Engine, Reader, ReaderMemory},
    shortages::{LIMITS, asked, mounted, pending, refuse, still_waiting},
};
use crate::image::tests::{Call, calls, watch};
use astrafs_core::format2::mkfs::Integrity;
use nix::libc::{EBADF, ENFILE, ENOENT, ENOMEM, ESTALE};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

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
    found.map(|attr| attr.ino.0)
}

/// Every name of the root with its size and its links.
fn names(engine: &Engine<'_>, reader: &mut Reader) -> BTreeMap<String, (u64, u32)> {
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
        let attr = engine.lookup(reader, 1, name.as_bytes()).unwrap();
        found.insert(name, (attr.size, attr.nlink));
    }
    found
}

type Change = fn(&Engine<'_>, &mut Reader) -> Result<(), i32>;

/// Changes that need new pages in a group that has just been mounted.
const CHANGES: [(&str, Change); 6] = [
    ("create", |e, _| {
        let (_, fh) = e.create(1, b"new")?;
        e.release(fh)
    }),
    ("mkdir", |e, _| e.mkdir(1, b"new").map(drop)),
    ("symlink", |e, _| e.symlink(1, b"new", b"to").map(drop)),
    ("unlink", |e, _| e.unlink(1, b"f0", false)),
    ("rename", |e, _| e.rename(1, b"f0", 1, b"f1", true)),
    ("resize", |e, r| {
        let file = number(e, r, "f0")?;
        e.resize(file, None, 10).map(drop)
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
        let mut refused = 0;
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
                assert!(
                    requests.iter().all(|(what, _)| *what == "a metadata page"),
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
        println!("PAGES,{name},{refused} requests refused");
        assert!(refused >= 2, "{name}");
    }
}

/// A write goes on in smaller parts, or ends short, or has not happened. What it reports as
/// written is there, and nothing else.
#[test]
fn a_shortage_never_hides_what_is_written() {
    let dir = tempdir().unwrap();
    let (first, path) = (dir.path().join("first"), dir.path().join("image"));
    pending(&first, 512, &[2], Integrity::Off);
    let bytes: Vec<_> = (0..9_000_u32).map(|i| (i % 241) as u8 + 7).collect();
    let mut ends = BTreeMap::new();
    let mut missed = true;
    let mut refused = 0;
    while missed {
        fs::copy(&first, &path).unwrap();
        on_group(&path, |engine, reader| {
            let file = number(engine, reader, "f0").unwrap();
            let fh = engine.open(file).unwrap();
            let commits = engine.stats().commits;
            refuse(refused);
            let result = engine.write(file, fh, 0, &bytes);
            missed = !still_waiting();
            let mut expected = vec![1; 100];
            let end = match result {
                Ok(length) => {
                    let length = length as usize;
                    expected.resize(length.max(100), 0);
                    expected[..length].copy_from_slice(&bytes[..length]);
                    assert!(length == bytes.len() || missed);
                    if length == bytes.len() {
                        "whole"
                    } else {
                        "short"
                    }
                }
                Err(code) => {
                    assert_eq!((code, engine.stats().commits), (ENOMEM, commits));
                    "none"
                }
            };
            *ends.entry(end).or_insert(0) += 1;
            let found = engine.read(reader, file, fh, 0, 10_000).unwrap();
            assert!(found == expected, "{refused} {end}");
            assert_eq!(engine.write(file, fh, 0, &bytes), Ok(9_000));
            let found = engine.read(reader, file, fh, 0, 10_000).unwrap();
            assert!(found == bytes);
            engine.release(fh).unwrap();
            fill(engine, reader);
        });
        refused += 1;
    }
    println!("PAGES,write,{ends:?}");
    assert!(ends["none"] >= 2 && ends["whole"] >= 2, "{ends:?}");
}

/// The background thread waits out a shortage and then does its work.
#[test]
fn the_background_thread_outlives_a_shortage() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path, 512, &[1], Integrity::Off);
    on_group(&path, |engine, _| {
        let (attr, fh) = engine.create(1, b"new").unwrap();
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
            assert_eq!(engine.create(1, b"new").err(), Some(ENFILE));
            assert_eq!(engine.open(file), Err(ENFILE));
            assert_eq!(engine.stats().commits, commits);
            assert_eq!(names_by_lookup(engine, reader), before);
            // Twice, because the one place more has to come back.
            for size in [50, 100] {
                let other = number(engine, reader, "f1").unwrap();
                assert_eq!(engine.resize(other, None, size).unwrap().size, size);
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
        let (_, fh) = engine.create(1, b"new").unwrap();
        engine.release(fh).unwrap();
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
