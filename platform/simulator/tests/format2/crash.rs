// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The crash matrix: every operation class of the specification, in both
//! commit orders, cut at every barrier of a commit, a follower and a
//! checkpoint, then recovered, with recovery itself interrupted again.

use crate::{
    fixture::{Op, Volume},
    rig::{
        Coverage, Do, History, Kind, Memory, Recorder, Rng, Survivor, formatted, reader, reopen,
        run, selected, survivors, tails,
    },
};
use astrafs_core::format2::journal::{recover::recover, writer::CommitOrder};
use astrafs_simulator::{Image, Simulator};

/// Whole-block subsets are complete up to this many per barrier.
const LIMIT: usize = 256;
/// Recoveries per run that are interrupted again, and how deep. The full
/// numbers run in release; a debug build checks one level of one recovery.
const NESTED: usize = if cfg!(debug_assertions) { 1 } else { 4 };
const DEPTH: usize = if cfg!(debug_assertions) { 1 } else { 3 };

/// Recover from the survivor's bytes and compare with the oracle's state:
/// exact homes, the logical view, ownership and the summary, then the tail.
/// An ordinary power cut never refuses.
fn verify(states: &[Volume], survivor: &Survivor) -> Image {
    let want = &states[survivor.expect];
    let ctx = &want.ctx;
    let before = selected(&survivor.image, ctx);
    let (recovery, image, damage) =
        reopen(&survivor.image, ctx).unwrap_or_else(|e| panic!("{}: {e:?}", survivor.label));
    assert!(damage.is_empty(), "{}", survivor.label);
    if let Err(e) = want.check(&mut reader(&image), &[]) {
        panic!("{}: {e}", survivor.label);
    }
    let after = selected(&image, ctx);
    assert_eq!(recovery.admission.tail(), &after);
    let installs = recovery.classification.transactions != 0;
    let floor = recovery.classification.needs_floor();
    assert_eq!(
        (after.k, after.c, after.epoch, after.floor, after.flags),
        (
            before.k + 1 + u64::from(floor),
            want.sequence,
            before.epoch + 1,
            0,
            0
        ),
        "{}",
        survivor.label
    );
    assert_eq!(
        recovery.traffic.flushes,
        2 + u64::from(installs) + u64::from(floor) + u64::from(recovery.tail_repairs != 0)
    );
    // A cut in a tail flush may leave one of its two copies.
    let lost = tails(&survivor.image, ctx).lost_copies().count() as u64;
    assert_eq!(recovery.tail_repairs, lost, "{}", survivor.label);
    assert_eq!(tails(&image, ctx).lost_copies().count(), 0);
    image
}

/// Interrupt the recovery of `image` at every barrier, and the recovery of a
/// sample of those survivors again, `depth` times in all.
fn interrupt(
    states: &[Volume],
    image: &Image,
    expect: usize,
    depth: usize,
    rng: &mut Rng,
) -> usize {
    let ctx = states[0].ctx;
    let mut device = Recorder::new(Simulator::reopen(image.clone()));
    recover(&mut device, &ctx, &mut Memory::new(&ctx).storage()).unwrap();
    let steps = vec![(Kind::Recovery, 0..device.log.len())];
    let history = History {
        start: image.clone(),
        log: device.log,
        steps,
        finished: device.sim.into_durable(),
    };
    let mut again = Vec::new();
    let mut count = 0;
    survivors(&history, expect, 64, rng.next() | 1, |survivor| {
        verify(states, &survivor);
        count += 1;
        if depth > 1 && again.len() < 2 && rng.below(40) == 0 {
            again.push(survivor.image);
        }
    });
    for image in again {
        count += interrupt(states, &image, expect, depth - 1, rng);
    }
    count
}

fn matrix(name: &str, setup: &[Op], targets: &[Op]) {
    for (order, seed) in [(CommitOrder::TwoFlush, 11), (CommitOrder::DataCheck, 12)] {
        let (image, _, mut volume) = formatted(order, 64);
        let mut states = vec![volume.clone()];
        let mut plan = vec![Do::Commit(volume.apply(setup)), Do::Checkpoint];
        volume.quarantine.clear();
        states.push(volume.clone());
        for op in targets.iter().cloned().chain([Op::Touch("keep")]) {
            plan.push(Do::Commit(volume.apply(&[op])));
            states.push(volume.clone());
        }
        plan.push(Do::Checkpoint);
        let history = run(&image, &states[0].ctx, &plan);
        volume
            .check(&mut reader(&history.finished), &[])
            .expect("the uncut history");

        let mut nested = Vec::new();
        let coverage: Coverage = survivors(&history, 0, LIMIT, seed, |survivor| {
            verify(&states, &survivor);
            // The whole transaction survived but was never acknowledged, or
            // a checkpoint stopped somewhere: interrupt these recoveries.
            let interesting = survivor.label.contains("subset") && survivor.expect > 1;
            if interesting && (survivor.label.starts_with("Checkpoint") || nested.len() < 8) {
                nested.push((survivor.image, survivor.expect));
            }
        });
        let mut rng = Rng(seed << 8 | 1);
        let mut repeated = 0;
        for k in 0..NESTED.min(nested.len()) {
            let (image, expect) = &nested[k * nested.len() / NESTED.min(nested.len())];
            repeated += interrupt(&states, image, *expect, DEPTH, &mut rng);
        }
        assert!(coverage.barriers >= 10 && repeated > 0);
        println!("CRASH,{name},{order:?},{coverage:?},repeated={repeated}");
    }
}

fn setup() -> Vec<Op> {
    vec![
        Op::Create("keep"),
        Op::Create("a"),
        Op::Write("a", 0, vec![1, 2]),
    ]
}

#[test]
fn create() {
    matrix("create", &setup(), &[Op::Create("b")]);
}

#[test]
fn write_into_a_hole() {
    matrix("hole", &setup(), &[Op::Write("a", 5, vec![3])]);
}

#[test]
fn copy_on_write_overwrite() {
    matrix("overwrite", &setup(), &[Op::Write("a", 0, vec![4, 5])]);
}

#[test]
fn unwritten_conversion() {
    let mut setup = setup();
    setup.push(Op::Reserve("a", 2, 3));
    matrix("convert", &setup, &[Op::Write("a", 3, vec![6])]);
}

#[test]
fn rename_with_replacement() {
    let mut setup = setup();
    setup.extend([Op::Create("b"), Op::Write("b", 0, vec![7])]);
    matrix("rename", &setup, &[Op::Rename("a", "b")]);
}

#[test]
fn unlink_while_open() {
    matrix("unlink", &setup(), &[Op::UnlinkOpen("a")]);
}

#[test]
fn truncate_in_steps() {
    let mut setup = setup();
    setup.push(Op::Write("a", 2, vec![8, 9]));
    let steps = [Op::TruncateBegin("a", 1, 3), Op::TruncateFinish("a")];
    matrix("truncate", &setup, &steps);
}

#[test]
fn mkdir() {
    matrix("mkdir", &setup(), &[Op::Mkdir("d")]);
}

#[test]
fn long_symlink() {
    matrix("symlink", &setup(), &[Op::LongSymlink("s", 10)]);
}
