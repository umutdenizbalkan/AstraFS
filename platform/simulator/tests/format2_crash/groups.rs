// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Three groups on one device. Each has its own session, and their writes meet in one
//! cache: a flush of one group makes the blocks of all durable. One group is cut in
//! a commit, a checkpoint or its recovery while the others hold live transactions.

use crate::{
    bench::{MODES, Mode},
    judge::{clean, goes_on, predicted},
    life::Pick,
    model::{BLOCK, FileOp},
    play::{Act, Cut, Point, SLOTS, Tape, session},
    rig::{Event, Kind, Rng, config, peek, store},
    truth::Truth,
    world::{Op, on, state_of},
};
use astrafs_core::{
    Block,
    format2::{Context, mkfs::format},
};
use astrafs_simulator::{Image, Simulator};
use std::{collections::BTreeMap, sync::Arc};

const GROUPS: usize = 3;

/// The same work in each group, one step further in each.
fn start(mode: Mode) -> (Image, Vec<(Cut, Context)>) {
    let mut config = config(2 + 3 * 900, GROUPS as u32, 512, mode.integrity);
    config.time = Default::default();
    let mut sim = Simulator::new(config.blocks).unwrap();
    let decoded = format(&mut sim, &config).unwrap();
    let mut image = sim.into_durable();
    let mut groups = Vec::new();
    for id in 1..=GROUPS as u32 {
        let ctx = Context::new(&decoded, id).unwrap();
        let state = Arc::new(state_of(&image, &ctx));
        let truth = Truth::new();
        let cut = Cut::rest(image.clone(), Point { state, truth });
        let acts = [
            Act::Name(Op::Create(1, b"a".to_vec())),
            Act::Name(Op::Mkdir(1, b"d".to_vec())),
            Act::Open(2),
            Act::File(2, FileOp::Write(0, vec![id as u8; 5 * 4096])),
            Act::Checkpoint,
        ];
        let end = session(&cut, &ctx, mode, SLOTS, &acts).end();
        image = end.image.clone();
        groups.push((end, ctx));
    }
    for (cut, _) in &mut groups {
        cut.image = image.clone();
    }
    (image, groups)
}

fn work(group: usize) -> Vec<Act> {
    let mut acts = vec![
        Act::Open(2),
        Act::File(2, FileOp::Write(BLOCK, vec![0x40 + group as u8; 2 * 4096])),
        Act::Name(Op::Rename(1, b"a".to_vec(), 3, b"b".to_vec(), true)),
        Act::File(2, FileOp::Truncate(BLOCK + 5)),
        Act::Name(Op::Create(3, b"c".to_vec())),
    ];
    if group == 1 {
        acts.push(Act::Checkpoint);
        acts.push(Act::Name(Op::Unlink(3, b"c".to_vec())));
    }
    acts
}

/// Events of all groups in one order. Each keeps its own.
fn mixed(tapes: &[Tape], rng: &mut Rng) -> Vec<(usize, usize)> {
    let mut next = [0; GROUPS];
    let mut out = Vec::new();
    loop {
        let open: Vec<_> = (0..tapes.len())
            .filter(|g| next[*g] < tapes[*g].history.log.len())
            .collect();
        if open.is_empty() {
            return out;
        }
        let g = open[rng.below(open.len() as u64) as usize];
        // Mostly a few events in a row.
        for _ in 0..1 + rng.below(6) {
            if next[g] < tapes[g].history.log.len() {
                out.push((g, next[g]));
                next[g] += 1;
            }
        }
    }
}

/// The device after the first `at` events of an order, with a part of the cache.
/// Returns the point of each group.
fn cut(
    tapes: &[Tape],
    order: &[(usize, usize)],
    at: usize,
    pick: Pick,
) -> (Image, [usize; GROUPS]) {
    let mut base = tapes[0].history.start.clone();
    let mut cache: BTreeMap<u64, Vec<Arc<Block>>> = BTreeMap::new();
    let mut done = [0; GROUPS];
    for (g, i) in &order[..at] {
        done[*g] = i + 1;
        match &tapes[*g].history.log[*i] {
            Event::Read => {}
            Event::Write(b, bytes) => cache.entry(*b).or_default().push(bytes.clone()),
            Event::Flush => {
                let all = cache.iter().map(|(b, v)| (*b, **v.last().unwrap()));
                base = store(&base, &all.collect::<Vec<_>>());
                cache.clear();
            }
        }
    }
    let how = pick(4);
    let mut kept = Vec::new();
    for (b, versions) in &cache {
        let n = match how {
            0 => 0,
            1 => versions.len() as u64,
            _ => pick(versions.len() as u64 + 1),
        };
        if let Some(n) = n.checked_sub(1) {
            kept.push((*b, *versions[n as usize]));
        }
    }
    let image = store(&base, &kept);
    // A flush of another group can complete a transaction before its own does.
    let points = std::array::from_fn(|g| {
        let history = &tapes[g].history;
        let mut point = 0;
        for (kind, events) in &history.steps {
            let Kind::Commit(n) = kind else { continue };
            let last = |b: u64| {
                let mut before = history.log[..done[g]].iter().rev();
                before.find_map(|e| match e {
                    Event::Write(block, bytes) if *block == b => Some(bytes.clone()),
                    _ => None,
                })
            };
            let writes = || {
                events.clone().filter_map(|i| match &history.log[i] {
                    Event::Write(b, _) => Some((i, *b)),
                    _ => None,
                })
            };
            let acknowledged = events.end <= done[g];
            let written = writes().all(|(i, _)| i < done[g]);
            let whole = || writes().all(|(_, b)| peek(&image, b) == *last(b).unwrap());
            if acknowledged || written && whole() {
                point = *n;
            }
        }
        point
    });
    (image, points)
}

/// Recover the groups in a turn, each while the others wait.
fn judge(image: &Image, tapes: &[Tape], points: &[usize; GROUPS], first: usize, further: bool) {
    for (g, tape) in tapes.iter().enumerate() {
        predicted(image, &tape.ctx, &tape.points[points[g]]);
    }
    let mut image = image.clone();
    for g in (0..GROUPS).map(|g| (g + first) % GROUPS) {
        let (tape, point) = (&tapes[g], &tapes[g].points[points[g]]);
        let (state, after) = on(&image, &tape.ctx, tape.mode.order, |w| w.state());
        assert!(state == *point.state, "group {}: another state", g + 1);
        image = after;
    }
    for (g, tape) in tapes.iter().enumerate() {
        clean(&image, &tape.ctx, &tape.points[points[g]]);
    }
    if further {
        goes_on(
            &image,
            &tapes[first].ctx,
            tapes[first].mode,
            &tapes[first].points[points[first]],
        );
    }
}

fn run(mode: Mode, orders: u64, every: u64, seed: u64) {
    let mut rng = Rng(seed);
    let (image, groups) = start(mode);
    let mut tapes = Vec::new();
    for (g, (cut, ctx)) in groups.iter().enumerate() {
        let mut cut = cut.clone();
        cut.image = image.clone();
        tapes.push(session(&cut, ctx, mode, SLOTS, &work(g)));
    }
    let (mut cuts, mut live, mut again) = (0, 0, 0);
    for _ in 0..orders {
        let order = mixed(&tapes, &mut rng);
        for at in 0..=order.len() {
            let read = at > 0 && {
                let (g, i) = order[at - 1];
                matches!(tapes[g].history.log[i], Event::Read)
            };
            if read || rng.below(every) != 0 {
                continue;
            }
            let (image, points) = cut(&tapes, &order, at, &mut |n| rng.below(n));
            let first = rng.below(GROUPS as u64) as usize;
            judge(&image, &tapes, &points, first, rng.below(20) == 0);
            cuts += 1;
            live += usize::from(points.iter().filter(|p| **p > 0).count() > 1);
            if rng.below(3) != 0 {
                continue;
            }
            // The recoveries are cut too, all at once.
            let next: Vec<_> = (0..GROUPS)
                .map(|g| {
                    let cut = Cut::rest(image.clone(), tapes[g].points[points[g]].clone());
                    session(&cut, &tapes[g].ctx, mode, SLOTS, &[])
                })
                .collect();
            let order = mixed(&next, &mut rng);
            let at = rng.below(order.len() as u64 + 1) as usize;
            let (image, points) = self::cut(&next, &order, at, &mut |n| rng.below(n));
            judge(&image, &next, &points, first, false);
            again += 1;
        }
    }
    println!(
        "GROUPS,{mode:?},seed={seed:#x},orders={orders},cuts={cuts},\
         more than one group with transactions={live},recoveries cut={again}"
    );
    assert!(live > 0 && again > 0);
}

macro_rules! runs {
    ($($short:ident $long:ident $mode:literal,)*) => { $(
        #[test]
        fn $short() {
            run(MODES[$mode], 2, 6, 0x2c60_4001);
        }

        #[test]
        #[ignore = "the long matrix has a job of its own"]
        fn $long() {
            run(MODES[$mode], 24, 1, 0x2c60_4002);
        }
    )* };
}

runs! {
    groups_plain long_groups_plain 0,
    groups_digests long_groups_digests 1,
    groups_data_check long_groups_data_check 2,
}
