// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The repair of summary blocks: preview, refusals, and a stop at every step.

use crate::{
    cases::{Edit, golden, image_of},
    grove::seal,
    rig::{Rng, peek, poke},
    world::{
        check::{self, check, repair_on},
        recovered, state_of,
    },
};
use astrafs_core::format2::{
    Context,
    fsck::{Code, RepairError, RepairRefusal, Status},
    mkfs,
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};

/// Three groups at rest, and their summary blocks.
fn volume() -> (Image, Vec<Context>, Vec<u64>) {
    let mut image = image_of(&golden("groups"));
    let choice = mkfs::open(&mut check::still(&image)).unwrap();
    let all: Vec<_> = (1..=3)
        .map(|id| Context::new(choice.decoded(), id).unwrap())
        .collect();
    for ctx in &all {
        image = recovered(&image, ctx).1;
    }
    let homes = all.iter().map(|c| c.group.summary_start()).collect();
    (image, all, homes)
}

/// Lost, garbage, and valid with a wrong entry.
fn damaged(image: &Image, homes: &[u64]) -> Image {
    let image = poke(image, homes[0], |b| b.fill(0));
    let image = poke(&image, homes[1], |b| b.fill(0xa5));
    poke(&image, homes[2], |b| {
        b[64] ^= 1;
        seal(b);
    })
}

fn whole(image: &Image, homes: &[u64], good: &Image) {
    for home in homes {
        let entries = |image| peek(image, *home)[64..4092].to_vec();
        assert!(entries(image) == entries(good), "{home}");
    }
    // Nothing else changed.
    let blocks = check::still(good).blocks;
    for block in (0..blocks).filter(|b| !homes.contains(b)) {
        assert_eq!(peek(image, block), peek(good, block), "{block}");
    }
    assert_eq!(check(image).0.status(), Status::Clean);
}

fn writes(sim: &Simulator) -> Vec<Operation> {
    let changes = |o: &&Operation| matches!(o, Operation::Write(_) | Operation::Flush);
    sim.trace().iter().filter(changes).copied().collect()
}

#[test]
fn preview_then_apply() {
    let (good, all, homes) = volume();
    let bad = damaged(&good, &homes);
    let (report, found) = check(&bad);
    assert_eq!(report.status(), Status::Degraded);
    let codes = [Code::SummaryBlock, Code::SummaryBlock, Code::SummaryEntry];
    assert_eq!(found.codes(), codes);

    let mut sim = Simulator::reopen(bad.clone());
    let (repair, planned) = repair_on(&mut sim, false);
    let repair = repair.unwrap();
    assert_eq!((repair.blocks, repair.applied), (3, false));
    assert_eq!(planned, homes);
    assert_eq!(writes(&sim), []);

    let (repair, planned) = repair_on(&mut sim, true);
    let repair = repair.unwrap();
    assert_eq!((repair.blocks, repair.applied), (3, true));
    assert_eq!(planned, homes);
    let mut expected: Vec<_> = homes.iter().map(|h| Operation::Write(*h)).collect();
    expected.push(Operation::Flush);
    assert_eq!(writes(&sim), expected);
    let end = sim.into_durable();
    whole(&end, &homes, &good);
    for ctx in &all {
        state_of(&end, ctx);
    }

    // A second repair has nothing to do.
    let mut sim = Simulator::reopen(end);
    let (repair, planned) = repair_on(&mut sim, true);
    let repair = repair.unwrap();
    assert_eq!((repair.blocks, repair.applied), (0, false));
    assert_eq!((planned, writes(&sim)), (vec![], vec![Operation::Flush]));
}

/// A stop before and after each operation from the start of the repair. The next
/// repair finishes, also with the old device cache. A debug build takes each write and
/// flush, and one read in 29.
fn interrupted(faults: fn(Edge) -> Fault) {
    let (good, _, homes) = volume();
    let bad = damaged(&good, &homes);
    let mut sim = Simulator::reopen(bad.clone());
    repair_on(&mut sim, true).0.unwrap();
    let steps = sim.trace().to_vec();
    let write = |o: &Operation| matches!(o, Operation::Write(_));
    let first = steps.iter().position(write).unwrap();
    // The first steps open the volume, outside the repair.
    for (i, step) in steps.iter().enumerate().skip(3) {
        if cfg!(debug_assertions) && matches!(step, Operation::Read(_)) && i % 29 != 0 {
            continue;
        }
        for fault in [Edge::Before, Edge::After].map(faults) {
            let mut sim = Simulator::reopen(bad.clone());
            sim.inject_at(i, fault).unwrap();
            let (result, _) = repair_on(&mut sim, true);
            let error = result.unwrap_err();
            if i < first {
                assert!(matches!(
                    error,
                    RepairError::Read(_) | RepairError::Io { .. }
                ));
                assert_eq!(writes(&sim), []);
                assert!(sim.into_durable() == bad);
                continue;
            }
            match error {
                RepairError::Io { .. } => assert_ne!(*step, Operation::Flush),
                RepairError::Flush(_) => assert_eq!(*step, Operation::Flush),
                RepairError::Recheck(_) => assert!(matches!(step, Operation::Read(_))),
                other => panic!("{other:?}"),
            }
            let mut next = match fault {
                Fault::Halt(_) => sim.restart(),
                _ => Simulator::reopen(sim.into_durable()),
            };
            let (report, found) = check::check_on(&mut next, Default::default()).unwrap();
            let only = |c: &Code| matches!(c, Code::SummaryBlock | Code::SummaryEntry);
            assert!(found.codes().iter().all(only));
            assert_eq!(report.pending, 0);
            repair_on(&mut next, true).0.unwrap();
            whole(&next.into_durable(), &homes, &good);
        }
    }
}

#[test]
fn an_error_at_every_step() {
    interrupted(Fault::Io);
}

#[test]
fn a_power_cut_at_every_step() {
    interrupted(Fault::PowerCut);
}

#[test]
fn a_kernel_crash_at_every_step() {
    interrupted(Fault::Halt);
}

/// Every subset of whole blocks, and each block torn at each sector, with the others
/// lost or written.
#[test]
fn torn_at_the_flush() {
    let (good, _, homes) = volume();
    let bad = damaged(&good, &homes);
    let mut sim = Simulator::reopen(bad.clone());
    repair_on(&mut sim, true).0.unwrap();
    let flush = sim.trace().iter().position(|o| *o == Operation::Flush);
    let mut masks: Vec<[u8; 3]> = Vec::new();
    for bits in 0..8u8 {
        masks.push([0, 1, 2].map(|i| if bits >> i & 1 == 1 { 255 } else { 0 }));
    }
    for at in 0..3 {
        for cut in 1..8 {
            for torn in [255u8 << cut, !(255 << cut)] {
                for rest in [0, 255] {
                    let mut mask = [rest; 3];
                    mask[at] = torn;
                    masks.push(mask);
                }
            }
        }
    }
    let mut rng = Rng(7);
    masks.extend((0..64).map(|_| [rng.next() as u8, rng.next() as u8, rng.next() as u8]));
    for mask in masks {
        let mut sim = Simulator::reopen(bad.clone());
        let sectors: Vec<_> = homes.iter().copied().zip(mask).collect();
        sim.inject_flush_cut_at(flush.unwrap(), &sectors).unwrap();
        let (result, _) = repair_on(&mut sim, true);
        assert_eq!(result, Err(RepairError::Flush(SimError::PowerLoss)));
        let mut next = Simulator::reopen(sim.into_durable());
        let (report, found) = check::check_on(&mut next, Default::default()).unwrap();
        let only = |c: &Code| matches!(c, Code::SummaryBlock | Code::SummaryEntry);
        assert!(found.codes().iter().all(only));
        assert_eq!(report.status() == Status::Clean, mask == [255; 3]);
        repair_on(&mut next, true).0.unwrap();
        whole(&next.into_durable(), &homes, &good);
    }
}

/// A write that lands elsewhere does not pass the check that follows.
#[test]
fn a_misdirected_write_fails_the_recheck() {
    let (good, all, homes) = volume();
    let bad = damaged(&good, &homes);
    let mut sim = Simulator::reopen(bad.clone());
    repair_on(&mut sim, true).0.unwrap();
    let at = |o: &Operation| matches!(o, Operation::Write(_));
    let first = sim.trace().iter().position(at).unwrap();
    for target in [all[0].group.bitmap_start(), all[0].group.end() - 1] {
        let mut sim = Simulator::reopen(bad.clone());
        sim.inject_at(first, Fault::Misdirect(target)).unwrap();
        assert_eq!(repair_on(&mut sim, true).0, Err(RepairError::Verification));
    }
}

#[test]
fn refusals_write_nothing() {
    let refused = |image: &Image, reason| {
        for apply in [false, true] {
            let mut sim = Simulator::reopen(image.clone());
            let (result, planned) = repair_on(&mut sim, apply);
            assert_eq!(result, Err(RepairError::Refused(reason)));
            assert_eq!((planned.len(), writes(&sim).len()), (0, 0));
        }
    };
    let (good, _, homes) = volume();
    let bad = damaged(&good, &homes);
    let finding = RepairRefusal::Finding;
    // Damage in one group stops the repair of all.
    let anchor = |group: usize| homes[group] - 2 - 512;
    for group in 0..3 {
        let image = poke(&bad, anchor(group), |b| b[99] ^= 1);
        refused(&image, finding(Code::Anchor));
    }
    let image = poke(&bad, homes[1] - 1, |b| b[99] ^= 1);
    refused(&image, finding(Code::Bitmap));
    let image = poke(&bad, 1, |b| b[99] ^= 1);
    refused(&image, finding(Code::HeaderCopy));

    let mut edit = Edit::new("pending-plain");
    let home = edit.ctx.group.summary_start();
    edit.image = poke(&edit.image, home, |b| b[70] ^= 1);
    // The home of a summary that the ring holds is not judged, so there is no finding.
    refused(&edit.image, RepairRefusal::Replay);
}

/// A wrong advisory free count is reported. The anchor stays as it is.
#[test]
fn the_free_count_stays() {
    let mut edit = Edit::new("filled-plain");
    let home = edit.anchor(|a| a.free_blocks -= 3);
    let summary = edit.ctx.group.summary_start();
    let good = edit.image.clone();
    let bad = poke(&good, summary, |b| b[70] ^= 1);
    let mut sim = Simulator::reopen(bad);
    let (repair, planned) = repair_on(&mut sim, true);
    let repair = repair.unwrap();
    assert_eq!(repair.report.counts.of(Code::FreeCount), 1);
    assert_eq!((repair.applied, planned), (true, vec![summary]));
    let end = sim.into_durable();
    assert_eq!(peek(&end, home), peek(&good, home));
    whole(&end, &[summary], &good);
    let (report, _) = check(&end);
    assert_eq!(report.counts.of(Code::FreeCount), 1);
}
