// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The reply to a change belongs to its commit (AFS-POSIX1). It has to be ready before
//! that, because a change that is durable must not come back as an error.
//!
//! No kernel splits a request here and no thread works in the background. The image has
//! been checkpointed and opened again without a metadata cache, so every block that is not
//! in the change itself has to be read, the anchor and the nodes of the tree included.

use super::{
    super::{
        attributes::Wish,
        memory::MountLimits,
        mount::{Format2, format},
        shortages::{LIMITS, mounted_with},
        tests::raw,
    },
    Engine, FileAttr, Open, Reader, ReaderMemory, Result,
};
use crate::image::tests::{Call, calls, fail_after, has_not_failed, watch};
use astrafs_core::format2::{
    fsck::{Options, Status},
    inode::Device,
    mkfs::Integrity,
    namespace::NewInode,
};
use fuser::TimeOrNow;
use nix::libc::{EIO, S_IFREG};
use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::tempdir;

const MODES: [Integrity; 3] = [
    Integrity::Off,
    Integrity::Experimental { data_check: false },
    Integrity::Experimental { data_check: true },
];
/// Every request reads what it needs.
const NO_CACHE: MountLimits = MountLimits {
    cache_bytes: 0,
    ..LIMITS
};
const JOURNAL: u32 = 1_024;
/// Files, so that the inode tree has a node above its leaves.
const FILES: u64 = 300;
/// Two files with their blocks in turn, so that a truncate frees many extents.
const LONG: u64 = 2;
const OTHER: u64 = 3;
const PIECES: u64 = 700;
/// An inode in a leaf that is not the one of the root.
const FILE: u64 = 150;

/// One group on the image, as after a new mount.
fn opened<R>(image: &Path, f: impl FnOnce(&Engine<'_>, &mut Reader) -> R) -> R {
    mounted_with(image, &[1], &NO_CACHE, |ready| {
        let engine = &ready[0].engine;
        let mut reader = engine.reader(ReaderMemory::new().unwrap());
        f(engine, &mut reader)
    })
    .unwrap()
}

/// An image at rest.
fn volume(image: &Path, integrity: Integrity) {
    let options = Format2 {
        groups: 1,
        journal: JOURNAL,
        integrity,
    };
    format(image, 6_000, &options).unwrap();
    opened(image, |engine, _| {
        for i in 0..FILES {
            let (attr, fh) = engine.file(1, format!("f{i}").as_bytes()).unwrap();
            assert_eq!(attr.ino.0, LONG + i);
            engine.release(fh).unwrap();
        }
        let handles = [LONG, OTHER, FILE].map(|n| (n, engine.open(n).unwrap()));
        for i in 0..PIECES {
            for (n, fh) in &handles[..2] {
                engine.write(*n, *fh, i * 4096, &[i as u8; 4096]).unwrap();
            }
        }
        engine.write(FILE, handles[2].1, 0, &[7; 3 * 4096]).unwrap();
        for (_, fh) in handles {
            engine.release(fh).unwrap();
        }
        engine.checkpoint().unwrap();
    });
}

const fn wish(mode: u32) -> Wish {
    Wish {
        mode: Some(S_IFREG | mode),
        uid: None,
        gid: None,
        atime: None,
        mtime: None,
    }
}

fn times() -> Wish {
    Wish {
        atime: Some(TimeOrNow::SpecificTime(
            UNIX_EPOCH - Duration::from_millis(500),
        )),
        mtime: Some(TimeOrNow::SpecificTime(
            UNIX_EPOCH + Duration::new(4_102_444_800, 999_999_999),
        )),
        uid: Some(70_000),
        gid: Some(70_001),
        ..Wish::default()
    }
}

fn both() -> Wish {
    Wish {
        mode: Some(S_IFREG | 0o4711),
        ..times()
    }
}

/// One request, and what it needs before.
struct Case {
    name: &'static str,
    number: u64,
    /// Whether the request comes with an open reference.
    held: bool,
    /// Whether the file has lost its name.
    unnamed: bool,
    run: fn(&Engine<'_>, Option<u64>) -> Result<Reply>,
}

/// What a run has seen right before its request. The image is at rest there.
struct Before {
    /// The record of the inode of the case, by the decoder that knows the bytes alone.
    old: Option<raw::Raw>,
    /// The sequence of the next transaction.
    next: u64,
    /// The clock of the kernel that the engine asks.
    from: (i64, i64),
}

/// The attributes, and an open reference that the request has made.
type Reply = (FileAttr, Option<u64>);

const fn case(
    name: &'static str,
    number: u64,
    run: fn(&Engine<'_>, Option<u64>) -> Result<Reply>,
) -> Case {
    Case {
        name,
        number,
        held: false,
        unnamed: false,
        run,
    }
}

const fn held(case: Case) -> Case {
    Case { held: true, ..case }
}

const NEW: u64 = FILES + 2;
const PAGE: u64 = 4096;

fn only(attr: Result<FileAttr>) -> Result<Reply> {
    Ok((attr?, None))
}

fn cases() -> Vec<Case> {
    vec![
        case("chmod", FILE, |e, _| only(e.set(FILE, &wish(0o4711)))),
        case("chmod of the root", 1, |e, _| only(e.set(1, &wish(0o1700)))),
        case("owner and times", FILE, |e, _| only(e.set(FILE, &times()))),
        case("empty wish", FILE, |e, _| {
            only(e.set(FILE, &Wish::default()))
        }),
        Case {
            unnamed: true,
            ..held(case("chmod without a name", FILE, |e, _| {
                only(e.set(FILE, &both()))
            }))
        },
        held(case("ftruncate", FILE, |e, fh| {
            only(e.resize(FILE, fh, 5_000, &Wish::default()))
        })),
        case("truncate", FILE, |e, fh| {
            only(e.resize(FILE, fh, 5_000, &Wish::default()))
        }),
        held(case("ftruncate with attributes", FILE, |e, fh| {
            only(e.resize(FILE, fh, 5_000, &both()))
        })),
        case("truncate with attributes", FILE, |e, fh| {
            only(e.resize(FILE, fh, 5_000, &both()))
        }),
        case("longer with attributes", FILE, |e, fh| {
            only(e.resize(FILE, fh, (1 << 32) + 77, &both()))
        }),
        case("equal", FILE, |e, fh| {
            only(e.resize(FILE, fh, 3 * PAGE, &Wish::default()))
        }),
        case("to nothing", FILE, |e, fh| {
            only(e.resize(FILE, fh, 0, &Wish::default()))
        }),
        Case {
            unnamed: true,
            ..held(case("ftruncate without a name", FILE, |e, fh| {
                only(e.resize(FILE, fh, 9, &both()))
            }))
        },
        held(case("long ftruncate", LONG, |e, fh| {
            only(e.resize(LONG, fh, 5, &both()))
        })),
        case("long truncate", LONG, |e, fh| {
            only(e.resize(LONG, fh, 5, &both()))
        }),
        case("create", NEW, |e, _| {
            let (attr, fh) = e.file(1, b"new")?;
            Ok((attr, Some(fh)))
        }),
        case("mkdir", NEW, |e, _| only(e.mkdir(1, b"new"))),
        case("mknod", NEW, |e, _| {
            let device = NewInode::CharDevice(Device::new(259, 65_537).unwrap());
            only(e.add(1, b"new", device, Engine::me()).map(|e| e.attr))
        }),
        case("symlink", NEW, |e, _| {
            only(
                e.symlink(1, b"new", b"target", Engine::me())
                    .map(|e| e.attr),
            )
        }),
        case("long symlink", NEW, |e, _| {
            only(
                e.symlink(1, b"new", &[b'x'; 900], Engine::me())
                    .map(|e| e.attr),
            )
        }),
        case("link", FILE, |e, _| {
            only(e.link(FILE, 1, b"new").map(|e| e.attr))
        }),
    ]
}

type Calls = Vec<(Call, u64)>;

struct Seen {
    before: Before,
    /// The clock right after the request.
    until: (i64, i64),
    result: Result<FileAttr>,
    /// Of the request alone.
    calls: Calls,
    /// Whether the call that had to fail has come.
    failed: bool,
    /// What the engine shows right after a success.
    shown: Option<FileAttr>,
}

/// Run a request on the image. `fail` is the call of it that fails.
fn request(image: &Path, case: &Case, fail: Option<usize>) -> Seen {
    opened(image, |engine, reader| {
        let fh = case.held.then(|| engine.open(case.number).unwrap());
        if case.unnamed {
            let name = format!("f{}", case.number - LONG);
            engine.unlink(1, name.as_bytes(), false).unwrap();
            engine.checkpoint().unwrap();
        }
        // Reads and writes of this file are none of the image.
        let old = raw::records(image).remove(0).remove(&case.number);
        let next = engine.state.read().unwrap().writer.newest() + 1;
        let before = engine.stats();
        watch();
        let from = seconds(SystemTime::now());
        if let Some(nth) = fail {
            fail_after(nth);
        }
        let result = (case.run)(engine, fh);
        let until = seconds(SystemTime::now());
        let made = result.ok().and_then(|(_, fh)| fh);
        let result = result.map(|(attr, _)| attr);
        let failed = !has_not_failed() && fail.is_some();
        let calls = calls();
        let commits = engine.stats().commits - before.commits;
        assert!(commits <= 1 && engine.stats().checkpoints == before.checkpoints);
        assert_eq!(
            engine.stats().checkpoint_flushes,
            before.checkpoint_flushes,
            "no other work"
        );
        let shown = result.ok().map(|_| {
            let shown = engine.getattr(reader, case.number);
            shown.unwrap()
        });
        // Nothing of the request stays open.
        for fh in fh.into_iter().chain(made) {
            engine.release(fh).unwrap();
        }
        let state = engine.state.read().unwrap();
        assert!(state.opens.is_empty(), "{}", case.name);
        for fh in 0..8 {
            assert!(!matches!(state.handles.get(fh), Some(Open::Inode(_))));
        }
        Seen {
            before: Before { old, next, from },
            until,
            result,
            calls,
            failed,
            shown,
        }
    })
}

fn seconds(time: SystemTime) -> (i64, i64) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos().into()),
        Err(e) => {
            let ns = -(e.duration().as_nanos() as i128);
            let ns = |f: fn(i128, i128) -> i128| f(ns, 1_000_000_000) as i64;
            (ns(i128::div_euclid), ns(i128::rem_euclid))
        }
    }
}

/// A reply in the terms of the decoder that knows the image alone.
fn told(attr: &FileAttr) -> raw::Raw {
    let kind = match attr.kind {
        fuser::FileType::Directory => 0o040_000,
        fuser::FileType::Symlink => 0o120_000,
        fuser::FileType::CharDevice => 0o020_000,
        _ => 0o100_000,
    };
    raw::Raw {
        mode: kind | u32::from(attr.perm),
        links: attr.nlink.into(),
        uid: attr.uid,
        gid: attr.gid,
        size: attr.size,
        blocks: attr.blocks,
        times: [attr.atime, attr.mtime, attr.ctime].map(seconds),
        birth: seconds(attr.crtime),
        device: if attr.rdev == 0 {
            (0, 0)
        } else {
            let minor = (attr.rdev & 0xff) | ((attr.rdev >> 12) & 0xf_ff00);
            (((attr.rdev >> 8) & 0xfff).into(), minor.into())
        },
        change: 0,
        generation: 0,
    }
}

/// The record that a recovery finds, from a copy of the bytes. The copy is then sound.
fn recovered(image: &Path, number: u64) -> Option<raw::Raw> {
    let copy = image.with_extension("copy");
    fs::copy(image, &copy).unwrap();
    opened(&copy, |engine, _| engine.checkpoint().unwrap());
    let checked = crate::format2::check(&copy, Options::default());
    let checked = checked.unwrap().unwrap();
    assert_eq!(checked.report.status(), Status::Clean);
    let all = raw::records(&copy).remove(0);
    all.get(&number).cloned()
}

fn plain(mut record: raw::Raw) -> raw::Raw {
    (record.change, record.generation) = (0, 0);
    record
}

/// What a block of the image is.
fn kind(image: &[u8], block: u64) -> String {
    let b = &image[block as usize * 4096..][..4096];
    match &b[..8] {
        b"AFS2ANCH" => "anchor".into(),
        b"AFS2INOD" => format!("inode tree, level {}", b[36]),
        other => String::from_utf8_lossy(other).into_owned(),
    }
}

fn is_read(call: &(Call, u64)) -> bool {
    call.0 == Call::Read
}

/// After the flush that makes a change durable, nothing is asked of the device any more,
/// so nothing can fail. The reply is the record as committed and as recovered.
#[test]
fn a_durable_change_has_its_reply() {
    let dir = tempdir().unwrap();
    let mut late = BTreeSet::new();
    for integrity in MODES {
        let image = dir.path().join("image");
        let _ = fs::remove_file(&image);
        volume(&image, integrity);
        let base = fs::read(&image).unwrap();
        for case in cases() {
            fs::write(&image, &base).unwrap();
            let name = case.name;
            let seen = request(&image, &case, None);
            let reply = seen.result.unwrap();
            assert_eq!(seen.shown, Some(reply), "{name}");
            assert_eq!(reply.ino.0, case.number);
            let stored = recovered(&image, case.number).unwrap();
            assert_eq!(told(&reply), plain(stored), "{integrity:?} {name}");

            let flushes = seen.calls.iter().filter(|c| c.0 == Call::EnterSync).count();
            let writes = seen.calls.iter().filter(|c| c.0 == Call::Write).count();
            let noop = matches!(name, "empty wish" | "equal");
            // File data can need a flush of its own before the commit.
            assert!(if noop {
                flushes == 0
            } else {
                matches!(flushes, 1 | 2)
            });
            let last = seen.calls.iter().rposition(|c| !is_read(c));
            let (before, after) = match last {
                Some(at) => seen.calls.split_at(at + 1),
                None => (&seen.calls[..], &[][..]),
            };
            let reads = before.iter().filter(|c| is_read(c)).count();
            println!(
                "REPLY,{integrity:?},{name},reads={reads},writes={writes},flushes={flushes},reads behind the commit={}",
                after.len()
            );
            if let Some((_, block)) = after.first() {
                // What the application is told if this one fails.
                fs::write(&image, &base).unwrap();
                let nth = before.len();
                let failed = request(&image, &case, Some(nth));
                assert!(failed.failed);
                let stored = plain(recovered(&image, case.number).unwrap());
                println!(
                    "LATE,{integrity:?},{name},call {nth} is a read of block {block} ({}): reply={:?}, recovered mode={:o} size={} ctime={:?}",
                    kind(&base, *block),
                    failed.result.map(|a| a.ino),
                    stored.mode,
                    stored.size,
                    stored.times[2],
                );
                late.insert(name);
            }
        }
    }
    assert!(late.is_empty(), "reads behind the commit: {late:?}");
}

/// The one record that a case may leave, from the one before and the request alone. The
/// clock is asked once for each request, so all times that come from it are `now`.
/// `blocks` is the count of a truncate that needs more than one step.
fn asked_for(name: &str, before: &Before, now: (i64, i64), blocks: u64) -> raw::Raw {
    let fixed = |r: raw::Raw| raw::Raw {
        uid: 70_000,
        gid: 70_001,
        mode: 0o104_711,
        times: [(-1, 500_000_000), (4_102_444_800, 999_999_999), now],
        ..r
    };
    if let Some(old) = &before.old {
        let old = raw::Raw {
            change: old.change + 1,
            times: [old.times[0], old.times[1], now],
            ..old.clone()
        };
        return match name {
            "chmod" => raw::Raw {
                mode: 0o104_711,
                ..old
            },
            "chmod without a name" => fixed(old),
            "ftruncate with attributes" | "truncate with attributes" => raw::Raw {
                size: 5_000,
                blocks: 2 * 8,
                ..fixed(old)
            },
            "long truncate" => raw::Raw {
                size: 5,
                blocks,
                ..fixed(old)
            },
            "link" => raw::Raw {
                links: old.links + 1,
                ..old
            },
            _ => unreachable!("{name}"),
        };
    }
    let me = Engine::me();
    let (mode, size) = match name {
        "create" => (0o100_700, 0),
        "long symlink" => (0o120_700, 900),
        _ => unreachable!("{name}"),
    };
    raw::Raw {
        mode,
        links: 1,
        uid: me.owner.uid,
        gid: me.owner.gid,
        size,
        blocks: 8 * u64::from(size != 0),
        times: [now; 3],
        birth: now,
        device: (0, 0),
        change: 1,
        generation: before.next,
    }
}

/// What a recovery has found, against the two states that a request allows. Each field of
/// the record counts, the one of `ctime` with the bounds of this very request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Old,
    New,
    Neither,
}

fn judge(name: &str, seen: &Seen, blocks: u64, stored: Option<&raw::Raw>) -> State {
    if stored == seen.before.old.as_ref() {
        return State::Old;
    }
    let Some(stored) = stored else {
        return State::Neither;
    };
    let now = stored.times[2];
    let in_time = seen.before.from <= now && now <= seen.until;
    if in_time && *stored == asked_for(name, &seen.before, now, blocks) {
        return State::New;
    }
    State::Neither
}

/// Records that are neither state, each with one field of the other one or a stale one.
fn mixtures(old: &raw::Raw, new: &raw::Raw) -> Vec<(&'static str, raw::Raw)> {
    let with = |f: &dyn Fn(&mut raw::Raw)| {
        let mut r = old.clone();
        f(&mut r);
        r
    };
    let but = |f: &dyn Fn(&mut raw::Raw)| {
        let mut r = new.clone();
        f(&mut r);
        r
    };
    vec![
        ("the UID alone", with(&|r| r.uid = new.uid)),
        ("the GID alone", with(&|r| r.gid = new.gid)),
        ("the mode alone", with(&|r| r.mode = new.mode)),
        ("the counter alone", with(&|r| r.change = new.change)),
        ("atime alone", with(&|r| r.times[0] = new.times[0])),
        ("mtime alone", with(&|r| r.times[1] = new.times[1])),
        ("ctime alone", with(&|r| r.times[2] = new.times[2])),
        (
            "the seconds of mtime",
            with(&|r| r.times[1].0 = new.times[1].0),
        ),
        ("all but the UID", but(&|r| r.uid = old.uid)),
        ("a stale counter", but(&|r| r.change = old.change)),
        ("a counter too far", but(&|r| r.change += 1)),
        (
            "the old nanoseconds of mtime",
            but(&|r| r.times[1].1 = old.times[1].1),
        ),
        ("the old atime", but(&|r| r.times[0] = old.times[0])),
        ("the old ctime", but(&|r| r.times[2] = old.times[2])),
        ("a later ctime", but(&|r| r.times[2].0 += 1)),
        ("another birth", but(&|r| r.birth.1 ^= 1)),
        ("another generation", but(&|r| r.generation += 1)),
        ("a block less", but(&|r| r.blocks -= 8)),
        ("a link", but(&|r| r.links += 1)),
    ]
}

/// Each call of a request fails once. Before the first write nothing is written.
/// Later the group has stopped, and a recovery finds the exact record of before or the one
/// that was asked for. In no case is there a reply. Without a failure there is one.
fn each_call_fails_once(integrity: Integrity) {
    let dir = tempdir().unwrap();
    let image = dir.path().join("image");
    volume(&image, integrity);
    let base = fs::read(&image).unwrap();
    // One for each way through the engine. The kinds of new inodes share theirs.
    let some = [
        "chmod",
        "chmod without a name",
        "ftruncate with attributes",
        "truncate with attributes",
        "long truncate",
        "create",
        "long symlink",
        "link",
    ];
    for case in cases().iter().filter(|c| some.contains(&c.name)) {
        let name = case.name;
        fs::write(&image, &base).unwrap();
        let sound = request(&image, case, None);
        let reply = sound.result.unwrap();
        // How far the first step of a long truncate comes is the work of the core tests.
        let blocks = reply.blocks;
        let new = recovered(&image, case.number).unwrap();
        assert_eq!(
            judge(name, &sound, blocks, Some(&new)),
            State::New,
            "{name}: {new:?}"
        );
        assert_eq!(told(&reply), plain(new.clone()), "{name}");
        if case.unnamed {
            let old = sound.before.old.clone().unwrap();
            assert_eq!((old.links, new.links), (0, 0));
            assert_eq!(judge(name, &sound, blocks, Some(&old)), State::Old);
            assert_eq!(judge(name, &sound, blocks, None), State::Neither);
            // The former question took a record for the old one if these three agreed.
            let former = |r: &raw::Raw| (r.mode, r.size, r.links) == (old.mode, old.size, 0);
            let passed = mixtures(&old, &new).iter().filter(|m| former(&m.1)).count();
            println!("MIXED,{integrity:?},former question passes {passed}");
            assert!(former(&mixtures(&old, &new)[0].1), "the UID alone");
            for (what, mixed) in mixtures(&old, &new) {
                let state = judge(name, &sound, blocks, Some(&mixed));
                assert_eq!(state, State::Neither, "{what}: {mixed:?}");
            }
        }
        let first = sound.calls.iter().position(|c| !is_read(c)).unwrap();
        let (mut refused, mut stopped, mut both) = (0, 0, [0; 2]);
        for (nth, (call, _)) in sound.calls.iter().enumerate() {
            fs::write(&image, &base).unwrap();
            let failed = request(&image, case, Some(nth));
            assert!(failed.failed, "{name}, {nth}");
            assert_eq!(failed.result, Err(EIO), "{name}, {nth} {call:?}");
            assert_eq!(failed.calls[..=nth], sound.calls[..=nth], "{name}");
            assert_eq!(failed.calls.len(), nth + 1, "nothing after the failure");
            if nth < first {
                refused += 1;
                assert!(failed.calls.iter().all(is_read), "{name}, {nth}: {call:?}");
            } else {
                stopped += 1;
            }
            let stored = recovered(&image, case.number);
            let state = judge(name, &failed, blocks, stored.as_ref());
            assert_ne!(state, State::Neither, "{name}, {nth}: {stored:?}");
            assert!(
                state == State::Old || nth >= first,
                "{name}, {nth}: {stored:?}"
            );
            both[usize::from(state == State::New)] += 1;
        }
        println!(
            "FAILED,{integrity:?},{name},refused={refused},stopped={stopped},recovered old={},new={}",
            both[0], both[1]
        );
        assert!(refused > 0 && stopped >= 3);
    }
}

#[test]
fn a_request_that_fails_has_no_reply() {
    each_call_fails_once(MODES[0]);
}

#[test]
fn a_request_that_fails_has_no_reply_with_digests() {
    each_call_fails_once(MODES[1]);
}

#[test]
fn a_request_that_fails_has_no_reply_with_data_check() {
    each_call_fails_once(MODES[2]);
}

/// Requests one after the other in a small ring, where some need a checkpoint first. Each
/// reply is the state that this request has left, never an older or a planned one.
#[test]
fn every_reply_is_the_newest_state() {
    let dir = tempdir().unwrap();
    for integrity in MODES {
        let image = dir.path().join("image");
        let _ = fs::remove_file(&image);
        volume(&image, integrity);
        opened(&image, |engine, reader| {
            let fh = engine.open(LONG).unwrap();
            let mut last = None;
            for i in 0..700u32 {
                let replies = match i % 5 {
                    0 => vec![engine.set(LONG, &wish(i & 0o777)).unwrap()],
                    1 => vec![engine.resize(LONG, None, u64::from(i), &times()).unwrap()],
                    2 => vec![engine.resize(LONG, Some(fh), 1 << 32, &both()).unwrap()],
                    3 => {
                        let name = format!("new {i}");
                        let (attr, fh) = engine.file(1, name.as_bytes()).unwrap();
                        engine.release(fh).unwrap();
                        vec![attr]
                    }
                    _ => {
                        let name = format!("link {i}");
                        vec![engine.link(LONG, 1, name.as_bytes()).unwrap().attr]
                    }
                };
                for reply in replies {
                    assert_eq!(engine.getattr(reader, reply.ino.0), Ok(reply), "{i}");
                    if reply.ino.0 == LONG {
                        assert!(last.is_none_or(|l: FileAttr| l.ctime < reply.ctime));
                        last = Some(reply);
                    }
                }
            }
            engine.release(fh).unwrap();
            // Of the files of this loop no reference is left, also not of an attempt that
            // needed a checkpoint first.
            assert!(engine.state.read().unwrap().opens.is_empty());
            let stats = engine.stats();
            println!(
                "NEWEST,{integrity:?},commits={},checkpoints={}",
                stats.commits, stats.checkpoints
            );
            assert!(stats.checkpoints > 1);
        });
    }
}
