// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Reads for a caller that takes a short answer for the end of the file. The
//! prefix read hides an error behind the bytes before it, and the whole read
//! returns it. Both meet the same blocks in the same order.

use crate::{
    bench::{Bench, DATA_CHECK, DIGESTS, MODES, Mode, id, started, with, with_device},
    evidence::{Failed, reserve, write},
    model::{BLOCK, FileOp},
    world::recovered,
};
use astrafs_core::{
    BlockDevice, ReadBlocks,
    format2::{
        mutate::Workspace,
        query::{FileData, FileError, OpenFile, read, read_whole},
        view::View,
    },
};
use astrafs_simulator::{Edge, Fault, Operation, SimError, Simulator};

type Lab<'b, 'w, 'a, 'l> = Bench<'b, 'w, 'a, 'l, Simulator>;

struct Case {
    what: &'static str,
    ops: Vec<FileOp>,
    offset: u64,
    length: usize,
    /// Blocks to harm, one at a time.
    bad: Vec<u64>,
}

const B: usize = BLOCK as usize;
/// The largest request of the Linux mount, not aligned.
const MOST: usize = 128 * 1024;

fn cases() -> Vec<Case> {
    let far = 1 << 20;
    let tail = |at: u64, bytes: usize| FileOp::Write(at * BLOCK, vec![0x5a; bytes]);
    vec![
        Case {
            what: "three blocks",
            ops: vec![write(0, 3)],
            offset: 0,
            length: 3 * B,
            bad: vec![0, 1, 2],
        },
        Case {
            what: "from inside a block to inside another",
            ops: vec![write(0, 4)],
            offset: 100,
            length: 3 * B - 300,
            bad: vec![0, 1, 2],
        },
        Case {
            what: "a hole first",
            ops: vec![write(2, 2)],
            offset: 0,
            length: 4 * B,
            bad: vec![2, 3],
        },
        Case {
            what: "unwritten blocks first",
            ops: vec![reserve(0, 2), write(2, 2)],
            offset: 0,
            length: 4 * B,
            bad: vec![2, 3],
        },
        Case {
            what: "the end of the file inside",
            ops: vec![write(0, 2), tail(2, 1_000)],
            offset: 0,
            length: 5 * B,
            bad: vec![0, 1, 2],
        },
        Case {
            what: "behind the end of the file",
            ops: vec![write(0, 2)],
            offset: 3 * BLOCK,
            length: 2 * B,
            bad: vec![],
        },
        Case {
            what: "the largest request, not aligned",
            ops: vec![write(0, 40)],
            offset: 50,
            length: MOST,
            bad: vec![0, 1, 17, 32],
        },
        Case {
            what: "a mapping tree with holes",
            ops: (0..12).map(|i| write(2 * i, 1)).collect(),
            offset: BLOCK,
            length: 20 * B,
            bad: vec![2, 10, 20],
        },
        Case {
            what: "across 4 GiB",
            ops: vec![write(far - 1, 3)],
            offset: (far - 2) * BLOCK,
            length: 6 * B,
            bad: vec![far - 1, far, far + 1],
        },
    ]
}

/// What an answer was, the bytes, and the device operations it took.
fn ask(b: &mut Lab<'_, '_, '_, '_>, case: &Case, whole: bool) -> Answer {
    ask_at(b, case.offset, case.length, whole)
}

type Answer = (Result<usize, Failed>, Vec<u8>, Vec<Operation>);

fn ask_at(b: &mut Lab<'_, '_, '_, '_>, offset: u64, length: usize, whole: bool) -> Answer {
    let mut out = vec![0xee; length];
    let from = b.w.device.trace().len();
    let file = OpenFile::new(id(2));
    let mut work = Box::<Workspace>::default();
    let mut view = View::new(&mut *b.w.device, b.w.writer);
    let staged = None::<&FileData<'_, crate::rig::Heap>>;
    let result = if whole {
        read_whole(&mut view, staged, &file, offset, &mut out, &mut work)
    } else {
        read(&mut view, staged, &file, offset, &mut out, &mut work)
    };
    let trace = b.w.device.trace()[from..].to_vec();
    let reads = |o: &Operation| matches!(o, Operation::Read(_));
    assert!(trace.iter().all(reads), "a read wrote something");
    (result, out, trace)
}

/// Where the state rests when the reads come.
#[derive(Clone, Copy, Debug)]
enum At {
    /// In the journal. The mapping is pinned.
    Commit,
    Checkpoint,
    /// Recovered from the journal.
    Recovery,
}

fn each(mode: Mode, case: &Case, at: At, f: impl FnOnce(&mut Lab<'_, '_, '_, '_>)) {
    let (image, ctx) = started(300, mode, 1);
    let prepare = |b: &mut Lab<'_, '_, '_, '_>| {
        for op in &case.ops {
            b.run(2, op).unwrap();
        }
    };
    match at {
        At::Commit | At::Checkpoint => {
            let mut sim = Simulator::reopen(image);
            with_device(&mut sim, &ctx, mode, |b| {
                prepare(b);
                if matches!(at, At::Checkpoint) {
                    b.w.checkpoint();
                }
                f(b);
            });
        }
        At::Recovery => {
            let (_, image) = with(&image, &ctx, mode, |b| {
                case.ops.iter().for_each(|op| {
                    b.run(2, op).unwrap();
                });
            });
            let mut sim = Simulator::reopen(recovered(&image, &ctx).1);
            with_device(&mut sim, &ctx, mode, |b| {
                b.learn(2);
                f(b);
            });
        }
    }
}

/// The prefix that both reads agree on before block `bad`.
fn before(case: &Case, bad: u64) -> usize {
    (bad * BLOCK).saturating_sub(case.offset) as usize
}

fn healthy(b: &mut Lab<'_, '_, '_, '_>, case: &Case, what: &str) -> Vec<Operation> {
    let model = b.models[&2].bytes(case.offset, case.length);
    let (result, out, reads) = ask(b, case, true);
    assert_eq!(result, Ok(model.len()), "{what}");
    assert!(out[..model.len()] == model, "{what}");
    assert!(out[model.len()..].iter().all(|x| *x == 0xee), "{what}");
    // The old read takes the same blocks in the same order.
    let (result, _, others) = ask(b, case, false);
    assert_eq!((result, &others), (Ok(model.len()), &reads), "{what}");
    reads
}

/// A harmed block fails the whole read with its own error, wherever it lies, and
/// stops no group. Every other block can be read alone.
fn harm(mode: Mode, device: bool) {
    let mut count = 0;
    for case in cases() {
        for at in [At::Commit, At::Checkpoint, At::Recovery] {
            each(mode, &case, at, |b| {
                let what = format!("{mode:?}, {}, {at:?}", case.what);
                let sound = healthy(b, &case, &what);
                if case.bad.is_empty() {
                    assert!(!sound.is_empty());
                }
                let cells = b.w.state().files[&2].cells.clone();
                for bad in case.bad.iter().copied() {
                    count += 1;
                    let what = format!("{what}, block {bad}");
                    let physical = cells[&bad].physical;
                    let place = sound.iter().position(|o| *o == Operation::Read(physical));
                    let place = place.unwrap();
                    let mut good = [0; B];
                    b.w.device.read(physical, &mut good).unwrap();
                    let (inode, logical) = (2, bad);
                    let expected: Failed = if device {
                        FileError::Unread {
                            inode,
                            logical,
                            physical,
                            error: SimError::InjectedIo,
                        }
                    } else {
                        let mut page = good;
                        page[900] ^= 0x10;
                        b.w.device.write(physical, &page).unwrap();
                        FileError::Damaged {
                            inode,
                            logical,
                            physical,
                        }
                    };
                    let arm = |b: &mut Lab<'_, '_, '_, '_>| {
                        if device {
                            let next = b.w.device.trace().len() + place;
                            let fault = Fault::Io(Edge::Before);
                            b.w.device.inject_at(next, fault).unwrap();
                        }
                    };
                    arm(b);
                    let (result, _, reads) = ask(b, &case, true);
                    assert_eq!(result, Err(expected), "{what}");
                    // It ended there. No second walk, no repetition.
                    assert_eq!(reads, sound[..=place], "{what}");
                    assert!(!b.w.writer.is_stopped(), "{what}");

                    // The prefix read keeps its contract.
                    arm(b);
                    let (result, out, _) = ask(b, &case, false);
                    let prefix = before(&case, bad);
                    if prefix == 0 {
                        assert_eq!(result, Err(expected), "{what}");
                    } else {
                        assert_eq!(result, Ok(prefix), "{what}");
                        let model = b.models[&2].bytes(case.offset, prefix);
                        assert!(out[..prefix] == model, "{what}");
                    }

                    // Block by block only the harmed one fails, and only while it
                    // is harmed.
                    let end = (case.offset + case.length as u64).div_ceil(BLOCK);
                    for block in case.offset / BLOCK..end {
                        let model = b.models[&2].bytes(block * BLOCK, B);
                        let (result, out, _) = ask_at(b, block * BLOCK, B, true);
                        if block == bad && !device {
                            assert_eq!(result, Err(expected), "{what}");
                        } else {
                            assert_eq!(result, Ok(model.len()), "{what} {block}");
                            assert!(out[..model.len()] == model, "{what} {block}");
                        }
                    }
                    b.w.device.write(physical, &good).unwrap();
                    assert!(!b.w.writer.is_stopped(), "{what}");
                }
                healthy(b, &case, &what);
            });
        }
    }
    println!("WHOLE,{mode:?},device={device},harmed={count}");
}

#[test]
fn a_wrong_digest_fails_the_whole_read() {
    for mode in [DIGESTS, DATA_CHECK] {
        harm(mode, false);
    }
}

#[test]
fn a_failed_read_fails_the_whole_read() {
    for mode in MODES {
        harm(mode, true);
    }
}
