// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One call of the worker looks at four leaves of the orphan tree at most, also when
//! its search comes past the end of the tree (F7 of AFS-META2c-FIX3).
//!
//! The visits come from two sources. The walks count each block that they judge, also
//! one from a pin. For homes the trace of the device has the reads of the leaves.

use crate::{
    bench::{DATA_CHECK, MODES, Mode, clean},
    lab::{Lab, lab_with, restart_and_finish, unlink},
};
use astrafs_core::{
    ReadBlocks,
    format2::{Context, reclaim::Reclaimed},
};
use astrafs_simulator::{Edge, Fault, Image, Operation, Simulator};
use std::collections::BTreeSet;

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

const FILES: u64 = 540;
const LEAVES: usize = 8;
/// What the module promises for one call.
const MOST: u64 = 4;

/// The leaves of the orphan tree: address and records, from the raw blocks.
#[derive(Clone)]
struct Leaves(Vec<(u64, Vec<u64>)>);

impl Leaves {
    /// At rest, when all homes are current.
    fn of(l: &mut L<'_, '_, '_, '_, '_, '_>) -> Self {
        let state = l.state();
        let (root, level) = state.orphan_root;
        assert_eq!(level, 1);
        let mut node = [0; 4096];
        l.b.w.device.read(root, &mut node).unwrap();
        let word =
            |page: &[u8], at: usize| u64::from_le_bytes(page[at..at + 8].try_into().unwrap());
        let all: Vec<_> = (0..state.orphan_blocks.1)
            .map(|i| (word(&node, 64 + 16 * i), word(&node, 72 + 16 * i)))
            .collect();
        let list = all.iter().enumerate().map(|(i, (low, address))| {
            let end = all.get(i + 1).map_or(u64::MAX, |n| n.0);
            let keys = state.orphans.range(low..&end).map(|o| *o.0).collect();
            (*address, keys)
        });
        let own = Self(list.collect());
        let sum: usize = own.0.iter().map(|l| l.1.len()).sum();
        assert_eq!(sum, state.orphans.len());
        own
    }

    fn middle(&self, leaf: usize) -> u64 {
        let keys = &self.0[leaf].1;
        keys[keys.len() / 2]
    }
}

/// Files 2 and up in use and without names, in eight leaves.
fn crowd(
    mode: Mode,
    homes: bool,
    f: impl FnOnce(&mut L<'_, '_, '_, '_, '_, '_>, Leaves),
) -> (Image, Context) {
    let (image, ctx) = clean(2_000, mode, 0);
    let ((), image) = lab_with(&image, &ctx, mode, FILES as usize, |l| {
        let all: Vec<_> = (0..FILES).map(|i| l.make(&format!("{i}"))).collect();
        all.iter().for_each(|n| l.open(*n));
        for i in 0..FILES {
            l.name(&unlink(&format!("{i}"))).unwrap();
        }
        l.b.w.checkpoint();
        let leaves = Leaves::of(l);
        assert_eq!(leaves.0.len(), LEAVES);
        if !homes {
            // Every leaf changes once more and stays in the ring.
            for (_, records) in &leaves.0 {
                remove(l, records[1]);
            }
        }
        f(l, leaves);
    });
    (image, ctx)
}

/// One call, with the leaves that its search has looked at, and those of them that it
/// has read from the device. What a removal reads afterwards does not count: that
/// begins with the inode tree.
fn call(l: &mut L<'_, '_, '_, '_, '_, '_>, leaves: &Leaves) -> (Reclaimed, Option<u64>, u64) {
    let from = l.b.w.device.trace().len();
    let done = l.reclaim().unwrap();
    let trace = &l.b.w.device.trace()[from..];
    let orphan = |b: &u64| leaves.0.iter().any(|leaf| leaf.0 == *b);
    let mut reads = 0;
    let mut other = 0;
    for operation in trace {
        match operation {
            Operation::Read(b) if orphan(b) => reads += 1,
            Operation::Read(_) if reads != 0 => {
                other += 1;
                // The root again after the wrap, and then only leaves.
                if other > 1 {
                    break;
                }
            }
            _ => {}
        }
    }
    let idle = matches!(done, Reclaimed::Passed | Reclaimed::Idle);
    // A walk of a call without a find judges a root and leaves. A second walk begins
    // with the root again, at the wrap.
    let judged = l.b.w.last.walks.visits;
    (done, idle.then_some(judged), reads)
}

/// Call until there is nothing to do. Returns the calls.
fn round(l: &mut L<'_, '_, '_, '_, '_, '_>, leaves: &Leaves, homes: bool, what: &str) -> Vec<u64> {
    let mut calls = Vec::new();
    loop {
        let (done, judged, reads) = call(l, leaves);
        let judged = judged.unwrap();
        // One root at least, and two at most.
        let most = MOST + 2;
        if homes {
            assert!(reads <= MOST, "{what}: {reads} leaves in one call");
            assert!(judged - reads <= 2 && judged > reads, "{what}");
        }
        assert!(judged <= most, "{what}: {judged} blocks in one call");
        calls.push(judged);
        match done {
            Reclaimed::Idle => return calls,
            Reclaimed::Passed => assert!(calls.len() < 4, "{what}: no end"),
            other => panic!("{what}: {other:?}"),
        }
    }
}

/// End the use of `number` and let the worker take it. The next search begins there.
fn remove(l: &mut L<'_, '_, '_, '_, '_, '_>, number: u64) {
    assert!(l.close(number));
    let mut calls = 0;
    loop {
        calls += 1;
        match l.reclaim().unwrap() {
            Reclaimed::Passed => assert!(calls < 4),
            done => {
                assert!(matches!(done, Reclaimed::Removed { inode, .. } if inode == number));
                return;
            }
        }
    }
}

/// All records stay in use. The search begins in the middle of each leaf, at the first
/// record of one and behind the last one.
#[test]
fn a_search_stops_after_four_leaves_on_both_sides_of_the_end() {
    for mode in MODES {
        // The pins and the homes give the same calls.
        let mut both = [true, false].map(|_| Vec::new());
        for (all_calls, homes) in both.iter_mut().zip([true, false]) {
            let mut most = 0;
            crowd(mode, homes, |l, leaves| {
                let mut starts: Vec<_> = (0..LEAVES).map(|i| leaves.middle(i)).collect();
                starts.push(*leaves.0[4].1.last().unwrap());
                starts.push(*leaves.0[7].1.last().unwrap());
                for number in starts {
                    remove(l, number);
                    if homes {
                        l.b.w.checkpoint();
                    }
                    let what = format!("{mode:?}, homes={homes}, behind {number}");
                    let calls = round(l, &leaves, homes, &what);
                    // All leaves, and the first one once more at most.
                    let all: u64 = calls.iter().sum();
                    assert!(all >= LEAVES as u64 + 2, "{what}: {calls:?}");
                    assert!((2..=3).contains(&calls.len()), "{what}: {calls:?}");
                    most = most.max(*calls.iter().max().unwrap());
                    println!("TURNS,{what},{calls:?}");
                    all_calls.push((number, calls));
                    // Idle again, and never a call without an end.
                    let again = round(l, &leaves, homes, &what);
                    assert_eq!(again.len(), 2, "{what}: from the first leaf");
                }
            });
            println!("TURNS,most={most}");
        }
        assert_eq!(both[0], both[1]);
    }
}

/// Records with something to do on both sides of the start and of the end of the tree
/// are found in turn, and none is passed over.
#[test]
fn a_search_finds_what_lies_beside_the_end() {
    for mode in MODES {
        for homes in [true, false] {
            let (image, ctx) = crowd(mode, homes, |l, leaves| {
                let first = |i: usize| leaves.0[i].1[0];
                let last = |i: usize| *leaves.0[i].1.last().unwrap();
                let start = leaves.middle(4);
                remove(l, start);
                // In the order in which the search has to come to them.
                let due = [
                    start + 1,
                    last(4),
                    first(5),
                    last(7),
                    first(0),
                    last(0),
                    first(3),
                    last(3),
                    first(4),
                    start - 1,
                ];
                due.iter().for_each(|n| assert!(l.close(*n)));
                for number in due {
                    let mut calls = 1;
                    let done = loop {
                        let (done, judged, reads) = call(l, &leaves);
                        assert!(reads <= MOST && judged.is_none_or(|j| j <= MOST + 2));
                        if done != Reclaimed::Passed {
                            break done;
                        }
                        calls += 1;
                    };
                    assert_eq!(
                        done,
                        Reclaimed::Removed {
                            inode: number,
                            blocks: 0
                        }
                    );
                    assert!(calls <= 2, "{number} after {calls} calls");
                }
                round(l, &leaves, false, "after all");
            });
            let left = FILES as usize - 11 - if homes { 0 } else { LEAVES };
            let (state, steps, _) = restart_and_finish(&image, &ctx, mode);
            assert_eq!(steps, left);
            assert_eq!(state.inodes.len(), 1);
        }
    }
}

/// The last use of a record ends while a search is on its way. Wherever that record is,
/// the search finds it, and it does not come to an end before.
#[test]
fn a_close_during_a_search_is_not_lost() {
    for homes in [true, false] {
        crowd(DATA_CHECK, homes, |l, leaves| {
            for (i, passed) in [(0, 1), (3, 1), (4, 1), (7, 1), (1, 2), (4, 2), (6, 2)] {
                // Not a record that the crowd or an earlier case has taken.
                let keys = &leaves.0[4].1;
                remove(l, keys[10 + 2 * i + 20 * (passed - 1)]);
                for _ in 0..passed {
                    let (done, ..) = call(l, &leaves);
                    assert_eq!(done, Reclaimed::Passed);
                }
                let number = leaves.0[i].1[5 + passed];
                assert!(l.close(number));
                let mut calls = 0;
                loop {
                    calls += 1;
                    let (done, ..) = call(l, &leaves);
                    match done {
                        Reclaimed::Passed => assert!(calls < 4),
                        done => {
                            assert_eq!(
                                done,
                                Reclaimed::Removed {
                                    inode: number,
                                    blocks: 0
                                }
                            );
                            break;
                        }
                    }
                }
                round(l, &leaves, false, "after a close");
            }
        });
    }
}

/// A failed read ends one call. The next ones still find the record, or the end.
#[test]
fn a_failed_read_skips_nothing() {
    crowd(DATA_CHECK, true, |l, leaves| {
        let mut seen = BTreeSet::new();
        for (turn, at) in (0..14).flat_map(|at| [(0, at), (1, at)]) {
            let keys = &leaves.0[4].1;
            remove(l, keys[2 * at + turn + 5]);
            l.b.w.checkpoint();
            // With something to do before the start, and without.
            let due = (turn == 1).then(|| leaves.0[3].1[3 + at]);
            if let Some(number) = due {
                assert!(l.close(number));
            }
            let now = l.b.w.device.trace().len();
            l.b.w
                .device
                .inject_at(now + at, Fault::Io(Edge::Before))
                .unwrap();
            let (mut failed, mut calls) = (0, 0);
            loop {
                calls += 1;
                assert!(calls <= 5, "no end");
                match l.reclaim() {
                    Err(_) => failed += 1,
                    Ok(Reclaimed::Passed) => {}
                    Ok(Reclaimed::Idle) => {
                        assert_eq!(due, None, "passed over after read {at}");
                        break;
                    }
                    Ok(done) => {
                        let inode = due.unwrap();
                        assert_eq!(done, Reclaimed::Removed { inode, blocks: 0 });
                        break;
                    }
                }
            }
            assert!(failed <= 1 && !l.b.w.writer.is_stopped());
            if failed == 1 {
                seen.insert((turn, at));
            }
            if l.b.w.device.trace().len() <= now + at {
                // The fault is still to come. A state reads enough to take it.
                break;
            }
        }
        println!("TURNS,failed reads={}", seen.len());
        assert!(seen.len() >= 16);
    });
}
