// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The allocator's contract, one rule per test: runs and boundaries, wrong
//! hints, the kinds of refusal, the reserve, image limits, releases, reuse
//! after data-check commits, and memory.

use crate::{
    desk::{
        Change, Desk, Sheets, Writer, bitmap, change_file, data, file, metadata, move_root,
        plan_move, plant_file, readdress, root_leaf, session, sight, summary_home, volume,
    },
    grove::{VOLUME, leaf, seal},
    rig::{Heap, Memory, mutations, poke, reopen},
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context, Error, Field, Problem, Structure,
        alloc::{
            Allocator, Buffers, Need, Operation as Budgeted, Plan, PlanError, PlanStorage, Purpose,
            ReleaseError, Report, Request,
        },
        anchor::Anchor,
        envelope::BODY,
        free::{Bitmap, Summary, SummaryEntry},
        header::{Features, VolumeHeader},
        journal::{
            recover::recover,
            storage::Resource,
            tail::Tail,
            writer::{Clean, CommitOrder, GroupWriter, Trigger, WriteError},
        },
        layout::TailSlot,
        mkfs::Integrity,
        tree::{Inodes, Orphans},
        view::{View, ViewError},
    },
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};
use std::collections::BTreeMap;

type Failure = PlanError<SimError>;

const fn entry(free: u16, longest: u16) -> SummaryEntry {
    SummaryEntry { free, longest }
}

fn ask(goal: u64, blocks: u32, least: u32) -> Request {
    Request {
        purpose: Purpose::Deletion,
        ..data(goal, blocks, least)
    }
}

/// Give the summary home entry `k` a wrong value with a right checksum.
fn bend(image: &Image, ctx: &Context, k: u64, e: SummaryEntry) -> Image {
    poke(image, ctx.group.summary_start() + k / 1007, |b| {
        let at = 64 + 4 * (k % 1007) as usize;
        b[at..at + 2].copy_from_slice(&e.free.to_le_bytes());
        b[at + 2..at + 4].copy_from_slice(&e.longest.to_le_bytes());
        seal(b);
    })
}

/// Use a ledger on `image` and check that nothing was written before `f`
/// says so.
fn on<R>(
    image: &Image,
    ctx: &Context,
    f: impl FnOnce(&mut Simulator, &mut Writer<'_>, &mut Allocator<'_>) -> R,
) -> (R, Image) {
    let mut sim = Simulator::reopen(image.clone());
    let (_, result) = session(&mut sim, ctx, f).unwrap();
    (result, sim.into_durable())
}

fn begin<'p>(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    ledger: &mut Allocator<'_>,
    sheets: &'p mut Sheets,
    purpose: Purpose,
    blocks: u32,
) -> Result<Plan<'p, Heap>, Failure> {
    let images = sheets.homes.len() as u16;
    let need = Need::images(images).with(purpose, blocks);
    ledger.begin(sim, writer, sheets.storage(), &need)
}

/// A run ends where its bitmap block ends. The rest starts right behind.
#[test]
fn runs_stop_at_bitmap_boundaries() {
    let (image, ctx) = volume(2 + 32_224 + 100, Integrity::Off);
    let g = ctx.group;
    assert_eq!((g.bitmap_blocks(), g.end() - g.start()), (2, 32_324));
    let boundary = g.start() + 32_224;
    let first = g.data_start() + 1;
    on(&image, &ctx, |sim, writer, ledger| {
        let mut sheets = Sheets::new(4, 0);
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Deletion, 31_800).unwrap();
        // All of the first bitmap block, then the rest from the second.
        let a = ledger
            .allocate(sim, writer, &mut plan, &ask(first, 31_800, 1))
            .unwrap();
        assert_eq!((a.start(), a.end()), (first, boundary));
        let left = 31_800 - a.blocks();
        let b = ledger
            .allocate(sim, writer, &mut plan, &ask(a.end(), left, 1))
            .unwrap();
        assert_eq!((b.start(), b.blocks()), (boundary, left));
        assert_eq!(plan.images(), 2);
        ledger.abort(plan);

        // The last bit of one block and the first of the next.
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Deletion, 300).unwrap();
        let mut one = |goal, blocks, least| {
            ledger
                .allocate(sim, writer, &mut plan, &ask(goal, blocks, least))
                .map(|a| (a.start(), a.blocks()))
        };
        assert_eq!(one(boundary - 1, 1, 1), Ok((boundary - 1, 1)));
        assert_eq!(one(boundary, 1, 1), Ok((boundary, 1)));
        // Two blocks there do not exist in one bitmap block any more. The
        // rest of that bitmap block comes before the next one.
        assert_eq!(one(boundary - 1, 2, 2), Ok((first, 2)));
        // The last block of the group, and never one past it.
        assert_eq!(one(g.end() - 1, 1, 1), Ok((g.end() - 1, 1)));
        assert_eq!(one(g.end() - 1, 2, 2), Ok((boundary + 1, 2)));
        // A goal outside the dynamic area means its start.
        for goal in [0, g.start(), g.data_start() - 1, g.end(), u64::MAX] {
            let (start, _) = one(goal, 1, 1).unwrap();
            assert!((first + 2..first + 7).contains(&start), "{start}");
        }
        // Not even an empty request.
        assert!(matches!(
            one(first, 0, 0),
            Err(PlanError::Unreserved { .. })
        ));
        assert!(matches!(
            one(first, 2, 3),
            Err(PlanError::Unreserved { .. })
        ));
        ledger.abort(plan);
        assert_eq!(mutations(&sim.trace()[sim.trace().len()..]), 0);
    });
}

/// Every single block of a small group, then exhaustion. Fixed blocks and
/// blocks past the end never come out, and nothing comes out twice.
#[test]
fn a_group_empties_exactly_once() {
    let (image, ctx) = volume(581, Integrity::Off);
    on(&image, &ctx, |sim, writer, ledger| {
        let mut sheets = Sheets::new(1, 0);
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Deletion, 63).unwrap();
        let mut seen: Vec<_> = (0..63)
            .map(|i| {
                let goal = 517 + i * 37 % 64;
                let got = ledger.allocate(sim, writer, &mut plan, &ask(goal, 1, 1));
                got.unwrap().start()
            })
            .collect();
        seen.sort_unstable();
        assert!(seen.into_iter().eq(518..581));
        let mut other = Sheets::new(1, 0);
        let refused = begin(sim, writer, ledger, &mut other, Purpose::Deletion, 1).err();
        assert!(matches!(
            refused,
            Some(PlanError::NoSpace {
                promised: 63,
                free: 63,
                withheld: 0,
                ..
            })
        ));
        ledger.abort(plan);
    });
}

/// Entries that say too little. The bitmap still has the space, so neither
/// the promise nor the run may fail. The extra reads are counted apart.
#[test]
fn hints_that_say_too_little() {
    let (image, ctx) = volume(581, Integrity::Off);
    let right = entry(63, 63);
    for (hint, least, fallbacks) in [
        (right, 20, 0),
        (entry(0, 0), 20, 1),
        (entry(63, 0), 20, 1),
        // Named as the best of the short ones, if a short run would do.
        (entry(63, 5), 5, 0),
        (entry(63, 5), 6, 1),
        (entry(20, 20), 20, 0),
    ] {
        let wanted = 20;
        let bent = bend(&image, &ctx, 0, hint);
        on(&bent, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(1, 0);
            let mut plan =
                begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, wanted).unwrap();
            let request = data(530, wanted, least);
            let got = ledger.allocate(sim, writer, &mut plan, &request).unwrap();
            assert_eq!((got.start(), got.blocks()), (530, wanted), "{hint:?}");
            let s = ledger.stats;
            assert_eq!(
                (s.count_reads, s.fallback_reads),
                (1, fallbacks),
                "{hint:?}"
            );
            assert_eq!(s.summary_reads, 1);
            let report = ledger.take_report();
            let want = (hint != right).then_some(Report::Entry {
                bitmap: 0,
                stored: hint,
                computed: right,
            });
            assert_eq!(report, want);
            assert_eq!(ledger.audit(sim, writer, 0), Ok(hint == right));
            println!("COST,hint {hint:?},{s:?}");
            // Reads only. The wrong entry stays where it is.
            assert_eq!(sim.pending().count(), 0);
            assert!(!writer.is_stopped());
            ledger.abort(plan);
        });
    }
}

/// Entries that say too much, on a group with 10 free blocks in runs of at
/// most 4. The bitmap has the last word on every run.
#[test]
fn hints_that_say_too_much() {
    let (image, ctx) = volume(581, Integrity::Off);
    let holes = [520, 521, 522, 523, 540, 541, 550, 560, 570, 580];
    let full = poke(&image, 515, |b| {
        for block in (517..581).filter(|b| !holes.contains(b)) {
            let i = (block - 2) as usize;
            b[64 + i / 8] |= 1 << (i % 8);
        }
        seal(b);
    });
    let (used, entries) = bitmap(&ctx, 1, |b| full.block(b).unwrap());
    assert_eq!((used.len(), entries[0]), (54, entry(10, 4)));
    for hint in [entry(10, 4), entry(63, 63), entry(10, 10), entry(30, 4)] {
        let bent = bend(&full, &ctx, 0, hint);
        on(&bent, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(1, 0);
            let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Deletion, 10).unwrap();
            let mut one = |goal, blocks, least| {
                ledger
                    .allocate(sim, writer, &mut plan, &ask(goal, blocks, least))
                    .map(|a| (a.start(), a.blocks()))
            };
            assert_eq!(one(560, 6, 5), Err(PlanError::Fragmented { longest: 4 }));
            assert_eq!(one(560, 6, 2), Ok((520, 4)));
            for want in [560, 570, 580, 540, 541, 550] {
                assert_eq!(one(560, 1, 1), Ok((want, 1)));
            }
            ledger.abort(plan);
        });
        // Whatever the entry says, the promise counts the bitmap.
        on(&bent, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(1, 0);
            let refused = begin(sim, writer, ledger, &mut sheets, Purpose::Deletion, 11).err();
            assert!(matches!(refused, Some(PlanError::NoSpace { free: 10, .. })));
            assert_eq!(ledger.stats.count_reads, 1);
        });
    }
}

/// The reserve holds against an entry that says too much: 10 blocks are
/// free, 32 are reserved and the summary says 63.
#[test]
fn a_wrong_summary_cannot_open_the_reserve() {
    let (image, ctx) = volume(581, Integrity::Off);
    let full = poke(&image, 515, |b| {
        for i in 515..569 {
            b[64 + i / 8] |= 1 << (i % 8);
        }
        seal(b);
    });
    let (_, entries) = bitmap(&ctx, 1, |b| full.block(b).unwrap());
    assert_eq!(entries[0], entry(10, 10));
    let bent = bend(&full, &ctx, 0, entry(63, 63));
    on(&bent, &ctx, |sim, writer, ledger| {
        let from = sim.trace().len();
        let [mut a, mut b] = [Sheets::new(3, 0), Sheets::new(3, 0)];
        let short = |purpose, needed, promised, withheld| PlanError::NoSpace {
            purpose,
            needed,
            free: 10,
            promised,
            withheld,
        };
        let one = Need::images(1).with(Purpose::Ordinary, 1);
        let refused = ledger.begin(sim, writer, a.storage(), &one).err();
        assert_eq!(refused, Some(short(Purpose::Ordinary, 1, 0, 32)));
        assert_eq!(
            (ledger.promised(Purpose::Ordinary), a.heap.pages.len()),
            (0, 0)
        );

        // Deletion may use the reserve.
        let need = Need::images(1).with(Purpose::Deletion, 6);
        let mut plan = ledger.begin(sim, writer, a.storage(), &need).unwrap();
        let first = ledger
            .allocate(sim, writer, &mut plan, &ask(0, 2, 2))
            .unwrap();
        // A join that fails changes nothing, for each purpose and the mix.
        for (need, error) in [
            (one, short(Purpose::Ordinary, 1, 6, 32)),
            (
                Need::images(1).with(Purpose::TreeGrowth, 1),
                short(Purpose::TreeGrowth, 1, 6, 8),
            ),
            (
                Need::images(1).with(Purpose::Deletion, 5),
                short(Purpose::Deletion, 5, 6, 0),
            ),
            (
                one.with(Purpose::Deletion, 1),
                short(Purpose::Ordinary, 2, 6, 32),
            ),
        ] {
            assert_eq!(ledger.join(sim, writer, &mut plan, &need), Err(error));
            assert_eq!(plan.drawn(Purpose::Deletion), (2, 6));
            assert_eq!(plan.drawn(Purpose::Ordinary), (0, 0));
            assert_eq!(ledger.promised(Purpose::Deletion), 6);
            assert_eq!((plan.images(), plan.limit()), (1, 1));
        }
        // Promises compete, used or not.
        let refused = begin(sim, writer, ledger, &mut b, Purpose::Deletion, 5).err();
        assert_eq!(refused, Some(short(Purpose::Deletion, 5, 6, 0)));
        let mut other = begin(sim, writer, ledger, &mut b, Purpose::Deletion, 4).unwrap();
        let rest = ledger
            .allocate(sim, writer, &mut plan, &ask(0, 4, 4))
            .unwrap();
        let last = ledger
            .allocate(sim, writer, &mut other, &ask(0, 4, 4))
            .unwrap();
        assert_eq!((first.end(), rest.end()), (rest.start(), last.start()));
        assert_eq!(last.end(), 581);
        assert_eq!(ledger.stats.count_reads, 1, "one count serves all");
        ledger.abort(plan);
        ledger.abort(other);
        assert_eq!(mutations(&sim.trace()[from..]), 0);
        assert!(ledger.take_report().is_some());
        // A committed plan moves the count along.
        let mut plan = begin(sim, writer, ledger, &mut a, Purpose::Deletion, 10).unwrap();
        ledger
            .allocate(sim, writer, &mut plan, &ask(0, 7, 7))
            .unwrap();
        ledger
            .commit(sim, writer, &mut plan, &[], CommitOrder::TwoFlush)
            .unwrap();
        let refused = begin(sim, writer, ledger, &mut b, Purpose::Deletion, 4).err();
        assert!(matches!(
            refused,
            Some(PlanError::NoSpace {
                free: 3,
                promised: 0,
                ..
            })
        ));
        begin(sim, writer, ledger, &mut b, Purpose::Deletion, 3).unwrap();
        assert_eq!(ledger.stats.count_reads, 1);
    });
}

/// A summary block that fails its checks gives no hints, is reported once
/// and is not repaired by a read. The checkpoint that installs its bitmap
/// block rebuilds it, as the journal always did.
#[test]
fn a_damaged_summary_block_only_costs_reads() {
    let (image, ctx) = volume(581, Integrity::Off);
    let torn = poke(&image, 516, |b| b[600] ^= 1);
    let (_, end) = on(&torn, &ctx, |sim, writer, ledger| {
        assert_eq!(move_root(sim, writer, ledger, 540), Ok(540));
        let s = ledger.stats;
        assert_eq!(
            (s.summary_reads, s.count_reads, s.fallback_reads),
            (1, 1, 1)
        );
        assert!(matches!(
            ledger.take_report(),
            Some(Report::Summary(e)) if e.address == Some(516) && e.field == Field::Checksum
        ));
        assert_eq!(ledger.take_report(), None);
        assert_eq!(ledger.audit(sim, writer, 0), Ok(false));
        let done = writer.checkpoint(sim, Clean::Never).unwrap();
        assert_eq!(done.summaries_rebuilt, 1);
        assert_eq!(ledger.audit(sim, writer, 0), Ok(true));
    });
    assert_eq!(summary_home(&end, &ctx, 0), entry(63, 40));
}

/// Before a checkpoint the summary home lags behind the pinned bitmap. That
/// is no mismatch. Damage is found all the same, because both homes are
/// compared with each other.
#[test]
fn lag_is_not_damage() {
    let (image, ctx) = volume(581, Integrity::Off);
    for (hint, sound) in [(entry(63, 63), true), (entry(62, 62), false)] {
        let bent = bend(&image, &ctx, 0, hint);
        on(&bent, &ctx, |sim, writer, ledger| {
            move_root(sim, writer, ledger, 540).unwrap();
            // The first read of the home compared it.
            assert_eq!(ledger.take_report().is_none(), sound);
            let reports = ledger.stats.reports;
            move_root(sim, writer, ledger, 541).unwrap();
            assert_eq!(ledger.stats.reports, reports, "the lag was reported");
            assert_ne!(sight(sim, writer, &ctx).entries[0], hint);
            assert_eq!(ledger.audit(sim, writer, 0), Ok(sound));
            writer.checkpoint(sim, Clean::Never).unwrap();
            assert_eq!(ledger.audit(sim, writer, 0), Ok(true));
        });
    }
}

/// The boundary of repair. A wrong entry of a bitmap block that no
/// transaction changes survives a checkpoint of its neighbour on the same
/// summary block. Online checks report it without a write or a flush.
/// Offline FSCK repairs it (META2c.5).
#[test]
fn untouched_entries_stay_wrong() {
    let (image, ctx) = volume(2 + 32_224 + 100, Integrity::Off);
    let bent = bend(&image, &ctx, 1, entry(0, 0));
    let (_, end) = on(&bent, &ctx, |sim, writer, ledger| {
        move_root(sim, writer, ledger, 600).unwrap();
        writer.checkpoint(sim, Clean::Never).unwrap();
        let from = sim.trace().len();
        assert_eq!(ledger.audit(sim, writer, 0), Ok(true));
        assert_eq!(ledger.audit(sim, writer, 1), Ok(false));
        // The check only reads: one bitmap block each and the summary once.
        let summary = ctx.group.summary_start();
        let bitmap = ctx.group.bitmap_start();
        assert_eq!(
            sim.trace()[from..],
            [bitmap, summary, bitmap + 1].map(Operation::Read)
        );
        assert_eq!(
            ledger.take_report(),
            Some(Report::Entry {
                bitmap: 1,
                stored: entry(0, 0),
                computed: entry(100, 100)
            })
        );
    });
    assert_eq!(summary_home(&end, &ctx, 1), entry(0, 0));
    // A change of that bitmap block repairs the entry on the way.
    let last = ctx.group.end() - 1;
    let (_, end) = on(&end, &ctx, |sim, writer, ledger| {
        // The entry hides the goal from a plain request.
        assert_ne!(move_root(sim, writer, ledger, last), Ok(last));
        let mut sheets = Sheets::new(2, 0);
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Deletion, 31_800).unwrap();
        let mut left = 31_800;
        while left > 0 {
            let got = ledger.allocate(sim, writer, &mut plan, &ask(0, left, 1));
            left -= got.unwrap().blocks();
        }
        assert_eq!(ledger.stats.fallback_reads, 1);
        ledger
            .commit(sim, writer, &mut plan, &[], CommitOrder::TwoFlush)
            .unwrap();
        writer.checkpoint(sim, Clean::Never).unwrap();
        assert_eq!(ledger.audit(sim, writer, 1), Ok(true));
    });
    assert_ne!(summary_home(&end, &ctx, 1), entry(0, 0));
}

/// Four different ends: a budget, a failed read, a full bitmap and blocks
/// that only wait for a checkpoint. None is mistaken for another.
#[test]
fn refusals_are_distinct() {
    let (image, ctx) = volume(2 + 32_224 + 100, Integrity::Off);
    let g = ctx.group;
    // Both entries lie, so only the bitmap can answer.
    let bent = bend(&bend(&image, &ctx, 0, entry(0, 0)), &ctx, 1, entry(0, 0));
    on(&bent, &ctx, |sim, writer, ledger| {
        ledger.set_budget(1);
        let mut sheets = Sheets::new(2, 0);
        // The first block has 31,709 free, so this promise needs both.
        let refused = begin(sim, writer, ledger, &mut sheets, Purpose::Deletion, 31_800).err();
        let resume = g.start() + 32_224;
        assert_eq!(refused, Some(PlanError::Budget { resume }));
        // The count goes on where it stopped.
        let plan = begin(sim, writer, ledger, &mut sheets, Purpose::Deletion, 31_800).unwrap();
        assert_eq!(ledger.stats.count_reads, 2);
        ledger.abort(plan);
        // The second block has 100 at most, so the search must go on.
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 200).unwrap();
        let request = data(g.end() - 1, 200, 200);
        let refused = ledger.allocate(sim, writer, &mut plan, &request);
        let resume = g.data_start();
        assert_eq!(refused, Err(PlanError::Budget { resume }));
        let got = ledger.allocate(sim, writer, &mut plan, &request).unwrap();
        assert_eq!(got.start(), g.data_start() + 1);
        ledger.abort(plan);
    });

    on(&image, &ctx, |sim, writer, ledger| {
        let [mut sheets, mut other] = [Sheets::new(2, 0), Sheets::new(2, 0)];
        for home in [g.start(), g.summary_start(), g.bitmap_start()] {
            // The next read of each home fails once, wherever it comes.
            let mut plan = None;
            if home == g.bitmap_start() {
                plan = Some(begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 1).unwrap());
            }
            let skip = usize::from(home == g.summary_start());
            sim.inject_at(sim.trace().len() + skip, Fault::Io(Edge::Before))
                .unwrap();
            let failed = match &mut plan {
                Some(plan) => ledger.allocate(sim, writer, plan, &data(0, 1, 1)).err(),
                None => begin(sim, writer, ledger, &mut other, Purpose::Ordinary, 1).err(),
            };
            let error = SimError::InjectedIo;
            assert_eq!(
                failed,
                Some(PlanError::View(ViewError::Read { block: home, error }))
            );
            // Nothing was judged, so the group goes on.
            assert!(!writer.is_stopped());
            if let Some(mut plan) = plan {
                ledger
                    .allocate(sim, writer, &mut plan, &data(0, 1, 1))
                    .unwrap();
                ledger.abort(plan);
            }
        }
    });
}

/// The reserve by purpose, over two plans at once.
#[test]
fn reserve_by_purpose() {
    let (image, ctx) = volume(581, Integrity::Off);
    // 63 free, 32 in reserve: what each purpose can take alone.
    for (purpose, most) in [
        (Purpose::Ordinary, 31),
        (Purpose::Overwrite, 47),
        (Purpose::TreeGrowth, 55),
        (Purpose::Deletion, 63),
    ] {
        assert_eq!(purpose.withheld(32), u64::from(63 - most));
        on(&image, &ctx, |sim, writer, ledger| {
            let mut sheets = Sheets::new(1, 0);
            let refused = begin(sim, writer, ledger, &mut sheets, purpose, most + 1).err();
            assert!(matches!(refused, Some(PlanError::NoSpace { .. })));
            let plan = begin(sim, writer, ledger, &mut sheets, purpose, most).unwrap();
            assert_eq!(ledger.promised(purpose), most.into());
            assert_eq!(plan.drawn(purpose), (0, most.into()));
            ledger.abort(plan);
        });
    }
    on(&image, &ctx, |sim, writer, ledger| {
        let mut sheets: [Sheets; 5] = core::array::from_fn(|_| Sheets::new(1, 0));
        let [a, b, c, d, e] = &mut sheets;
        let ordinary = begin(sim, writer, ledger, a, Purpose::Ordinary, 31).unwrap();
        // The other plan counts, whatever it has allocated so far.
        let refused = begin(sim, writer, ledger, b, Purpose::Ordinary, 1).err();
        assert!(matches!(
            refused,
            Some(PlanError::NoSpace {
                promised: 31,
                withheld: 32,
                ..
            })
        ));
        let overwrite = begin(sim, writer, ledger, b, Purpose::Overwrite, 16).unwrap();
        let growth = begin(sim, writer, ledger, c, Purpose::TreeGrowth, 8).unwrap();
        // A full group can still delete.
        for purpose in [Purpose::Ordinary, Purpose::Overwrite, Purpose::TreeGrowth] {
            assert!(begin(sim, writer, ledger, d, purpose, 1).is_err());
        }
        let mut last = begin(sim, writer, ledger, d, Purpose::Deletion, 8).unwrap();
        assert!(begin(sim, writer, ledger, e, Purpose::Deletion, 1).is_err());
        // The promise holds: eight blocks are there.
        for _ in 0..8 {
            ledger
                .allocate(sim, writer, &mut last, &ask(0, 1, 1))
                .unwrap();
        }
        // A promise for one purpose gives nothing to another.
        assert!(matches!(
            ledger.allocate(sim, writer, &mut last, &data(0, 1, 1)),
            Err(PlanError::Unreserved { left: 0, .. })
        ));
        // Dropping one gives back exactly its part.
        ledger.abort(ordinary);
        let again = begin(sim, writer, ledger, a, Purpose::Ordinary, 1).err();
        assert!(matches!(
            again,
            Some(PlanError::NoSpace { promised: 32, .. })
        ));
        assert_eq!(ledger.promised(Purpose::Ordinary), 0);
        for plan in [overwrite, growth, last] {
            ledger.abort(plan);
        }
        begin(sim, writer, ledger, a, Purpose::Ordinary, 31).unwrap();
    });
}

/// Release under pressure: with every other block in use, a deletion runs
/// and its space comes back at the commit, not before.
#[test]
fn a_full_group_can_delete_and_recover_space() {
    let integrity = Integrity::Experimental { data_check: false };
    let (image, ctx) = volume(581, integrity);
    on(&image, &ctx, |sim, writer, ledger| {
        plant_file(sim, writer, ledger, &ctx).unwrap();
        let order = CommitOrder::TwoFlush;
        let write = |logical, tag| Change {
            add: vec![(logical, 15, 0, 15)],
            tag,
            ..Change::default()
        };
        // 62 free, 32 withheld.
        change_file(sim, writer, ledger, &ctx, order, &write(0, 1)).unwrap();
        change_file(sim, writer, ledger, &ctx, order, &write(100, 2)).unwrap();
        let refused = change_file(sim, writer, ledger, &ctx, order, &write(200, 3));
        assert!(matches!(refused, Err(PlanError::NoSpace { free: 32, .. })));
        // Released blocks do not pay for the same transaction.
        let mut swap = write(200, 3);
        swap.drop = vec![0];
        let refused = change_file(sim, writer, ledger, &ctx, order, &swap);
        assert!(matches!(refused, Err(PlanError::NoSpace { free: 32, .. })));
        let drop = Change {
            drop: vec![0],
            ..Change::default()
        };
        change_file(sim, writer, ledger, &ctx, order, &drop).unwrap();
        change_file(sim, writer, ledger, &ctx, order, &write(200, 3)).unwrap();
        let (_, items) = file(&mut View::new(sim, writer), &ctx).unwrap();
        let logical: Vec<_> = items.iter().map(|i| i.0.logical).collect();
        assert_eq!(logical, [100, 200]);
    });
}

/// The budget table, and 250 distinct images exactly. One more is refused
/// before anything is staged or issued.
#[test]
fn image_limits() {
    let table = [
        (Budgeted::Create, 54),
        (Budgeted::LongSymlink, 56),
        (Budgeted::Link, 28),
        (Budgeted::Unlink, 53),
        (Budgeted::ReplacingRename, 81),
        (Budgeted::AttributeChange, 1),
        (Budgeted::WriteChunk, 98),
        (Budgeted::TruncateStep, 195),
        (Budgeted::FinalRemoval, 49),
    ];
    let (image, ctx) = volume(2_000, Integrity::Off);
    let (_, end) = on(&image, &ctx, |sim, writer, ledger| {
        let from = sim.trace().len();
        let mut sheets = Sheets::new(256, 0);
        for (operation, images) in table {
            assert_eq!(operation.images(), images);
            let need = Need::operation(operation);
            let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
            // As many more as fit together.
            let more = 250 / images - 1;
            for _ in 0..more {
                ledger.join(sim, writer, &mut plan, &need).unwrap();
            }
            assert_eq!(
                ledger.join(sim, writer, &mut plan, &need),
                Err(PlanError::Images {
                    needed: usize::from(images) * usize::from(more + 2),
                    limit: 250
                })
            );
            ledger.abort(plan);
        }
        let refused = ledger.begin(sim, writer, sheets.storage(), &Need::images(251));
        assert_eq!(
            refused.err(),
            Some(PlanError::Images {
                needed: 251,
                limit: 250
            })
        );
        assert_eq!(sheets.heap.pages.len(), 250, "no memory for a refusal");

        // 248 tree blocks, one bitmap block and the anchor.
        let need = Need::images(250).with(Purpose::Deletion, 249);
        let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
        let request = Request {
            blocks: 249,
            least: 249,
            ..metadata(600, Purpose::Deletion)
        };
        let run = ledger.allocate(sim, writer, &mut plan, &request).unwrap();
        let sequence = plan.sequence();
        let block = |at: u64| leaf::<Orphans>(&ctx, at, sequence, &[at]);
        let anchor = *plan.anchor();
        ledger
            .set_anchor::<SimError, _, _>(writer, &mut plan, &anchor)
            .unwrap();
        for at in run.start()..run.end() - 1 {
            // Twice: a second version takes no second place.
            for _ in 0..2 {
                let put = ledger.put_new::<SimError, _, _>(writer, &mut plan, at, &block(at));
                put.unwrap();
            }
        }
        assert_eq!(plan.images(), 250);
        let last = run.end() - 1;
        let put = ledger.put_new::<SimError, _, _>(writer, &mut plan, last, &block(last));
        assert_eq!(
            put,
            Err(PlanError::Images {
                needed: 251,
                limit: 250
            })
        );
        // And the block without an image is not leaked.
        assert_eq!(
            ledger.commit(sim, writer, &mut plan, &[], CommitOrder::TwoFlush),
            Err(PlanError::Unused { block: last })
        );
        assert_eq!(mutations(&sim.trace()[from..]), 0);
        ledger.abort(plan);

        let need = Need::images(250).with(Purpose::Deletion, 248);
        let mut plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
        let request = Request {
            blocks: 248,
            least: 248,
            ..request
        };
        let run = ledger.allocate(sim, writer, &mut plan, &request).unwrap();
        for at in run.start()..run.end() {
            let put = ledger.put_new::<SimError, _, _>(writer, &mut plan, at, &block(at));
            put.unwrap();
        }
        ledger
            .set_anchor::<SimError, _, _>(writer, &mut plan, &anchor)
            .unwrap();
        let done = ledger
            .commit(sim, writer, &mut plan, &[], CommitOrder::TwoFlush)
            .unwrap();
        assert_eq!((done.traffic.writes, done.traffic.flushes), (251, 1));
        let anchor = View::new(sim, writer).anchor(&mut [0; 4096]).unwrap();
        let free = ctx.group.end() - ctx.group.data_start() - 1 - 248;
        assert_eq!(anchor.free_blocks, free);
    });
    let (recovery, _, _) = reopen(&end, &ctx).unwrap();
    assert_eq!(recovery.classification.images, 250);
}

/// Every way to release something wrongly, with a real file.
#[test]
fn releases_need_the_right_evidence() {
    let (image, ctx) = volume(1_200, Integrity::Off);
    let g = ctx.group;
    on(&image, &ctx, |sim, writer, ledger| {
        plant_file(sim, writer, ledger, &ctx).unwrap();
        let order = CommitOrder::TwoFlush;
        let change = Change {
            add: vec![(0, 16, 600, 16), (50, 8, 700, 8)],
            ..Change::default()
        };
        change_file(sim, writer, ledger, &ctx, order, &change).unwrap();
        let (leaf, items) = file(&mut View::new(sim, writer), &ctx).unwrap();
        let (first, second) = (items[0].2, items[1].2);
        assert_eq!((first.start(), first.blocks(), first.inode()), (600, 16, 2));
        assert_eq!(first.allocation_generation(), 3);
        assert_eq!(first.part(0, 0), None);
        assert_eq!(first.part(10, 7), None);
        assert_eq!(first.part(u32::MAX, 2), None);

        let from = sim.trace().len();
        let mut sheets = Sheets::new(4, 3);
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 1).unwrap();
        let mut release = |claim: &_, plan: &mut Plan<'_, Heap>, sim: &mut Simulator| {
            ledger.release_extent(sim, writer, plan, claim)
        };
        let twice = |block| {
            Err(PlanError::Release {
                block,
                reason: ReleaseError::Twice,
            })
        };
        // The middle first, then everything that touches it.
        release(&first.part(4, 4).unwrap(), &mut plan, sim).unwrap();
        assert_eq!(release(&first, &mut plan, sim), twice(604));
        assert_eq!(
            release(&first.part(7, 2).unwrap(), &mut plan, sim),
            twice(607)
        );
        release(&first.part(0, 4).unwrap(), &mut plan, sim).unwrap();
        release(&first.part(8, 8).unwrap(), &mut plan, sim).unwrap();
        assert_eq!(plan.released(), [(604, 4), (600, 4), (608, 8)]);
        // One slot per extent.
        assert!(matches!(
            release(&second, &mut plan, sim),
            Err(PlanError::Resource(e)) if e.resource == Resource::Records && e.limit == 3
        ));
        ledger.abort(plan);

        // Released blocks stay busy in their own plan.
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 1).unwrap();
        ledger
            .release_extent(sim, writer, &mut plan, &first)
            .unwrap();
        let request = data(600, 1, 1);
        let got = ledger.allocate(sim, writer, &mut plan, &request).unwrap();
        assert_eq!(got.start(), 616);
        // A staged block is not released, and a released one is not staged.
        let mut page = [0; 4096];
        sim.read(leaf.address(), &mut page).unwrap();
        page.copy_from_slice(writer.pinned(leaf.address()).unwrap());
        readdress(&mut page, leaf.address(), plan.sequence());
        ledger
            .put::<SimError, _, _>(writer, &mut plan, &leaf, &page)
            .unwrap();
        assert_eq!(
            ledger.release_block(sim, writer, &mut plan, &leaf),
            Err(PlanError::Release {
                block: leaf.address(),
                reason: ReleaseError::Staged
            })
        );
        ledger.abort(plan);
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 1).unwrap();
        ledger.release_block(sim, writer, &mut plan, &leaf).unwrap();
        assert_eq!(
            ledger.put::<SimError, _, _>(writer, &mut plan, &leaf, &page),
            Err(PlanError::Home {
                block: leaf.address()
            })
        );
        // Another owner cannot take over the block.
        let (_, root, mut bytes) = root_leaf(&mut View::new(sim, writer)).unwrap();
        readdress(&mut bytes, root.address(), plan.sequence());
        bytes[40] = 9;
        seal(&mut bytes);
        assert!(
            ledger
                .put::<SimError, _, _>(writer, &mut plan, &root, &bytes)
                .is_err()
        );
        ledger.abort(plan);
        assert_eq!(mutations(&sim.trace()[from..]), 0);

        // The claims die with the state that they describe.
        move_root(sim, writer, ledger, 900).unwrap();
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 1).unwrap();
        assert_eq!(
            ledger.release_extent(sim, writer, &mut plan, &first),
            Err(PlanError::Stale)
        );
        assert_eq!(
            ledger.release_block(sim, writer, &mut plan, &leaf),
            Err(PlanError::Stale)
        );
        assert_eq!(
            ledger.put::<SimError, _, _>(writer, &mut plan, &leaf, &page),
            Err(PlanError::Stale)
        );
        ledger.abort(plan);
        assert!(!writer.is_stopped());

        // A block that the tree names and the bitmap calls free.
        let (_, items) = file(&mut View::new(sim, writer), &ctx).unwrap();
        writer.checkpoint(sim, Clean::Never).unwrap();
        let mut home = [0; 4096];
        sim.read(g.bitmap_start(), &mut home).unwrap();
        let bit = 603 - 2;
        home[64 + bit / 8] ^= 1 << (bit % 8);
        seal(&mut home);
        sim.write(g.bitmap_start(), &home).unwrap();
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 1).unwrap();
        let error = Error {
            structure: Structure::Bitmap,
            address: Some(g.bitmap_start()),
            index: Some(601),
            field: Field::Bits,
            problem: Problem::Expected {
                expected: 1,
                actual: 0,
            },
        };
        assert_eq!(
            ledger.release_extent(sim, writer, &mut plan, &items[0].2),
            Err(PlanError::View(ViewError::Structure(error)))
        );
        assert!(writer.is_stopped());
        assert_eq!(plan.images(), 0);
    });
}

/// One mapping item over two bitmap blocks. Its release stages both, and a
/// failure at the second one leaves no release behind.
#[test]
fn a_release_can_cross_bitmap_blocks() {
    let (image, ctx) = volume(2 + 32_224 + 100, Integrity::Off);
    let g = ctx.group;
    let boundary = g.start() + 32_224;
    on(&image, &ctx, |sim, writer, ledger| {
        plant_file(sim, writer, ledger, &ctx).unwrap();
        let order = CommitOrder::TwoFlush;
        let change = Change {
            add: vec![(0, 4, boundary - 4, 4), (4, 4, boundary, 4)],
            ..Change::default()
        };
        change_file(sim, writer, ledger, &ctx, order, &change).unwrap();
        writer.checkpoint(sim, Clean::Never).unwrap();
        let (_, items) = file(&mut View::new(sim, writer), &ctx).unwrap();
        assert_eq!(items.len(), 1);
        let claim = items[0].2;
        assert_eq!((claim.start(), claim.blocks()), (boundary - 4, 8));

        let mut sheets = Sheets::new(1, 1);
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 0).unwrap();
        assert_eq!(
            ledger.release_extent(sim, writer, &mut plan, &claim),
            Err(PlanError::Images {
                needed: 2,
                limit: 1
            })
        );
        assert_eq!(plan.images(), 0);
        ledger.abort(plan);
        let mut sheets = Sheets::new(2, 1);
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 0).unwrap();
        sim.inject_at(sim.trace().len() + 1, Fault::Io(Edge::Before))
            .unwrap();
        let failed = ledger.release_extent(sim, writer, &mut plan, &claim);
        let block = g.bitmap_start() + 1;
        assert!(matches!(
            failed,
            Err(PlanError::View(ViewError::Read { block: b, .. })) if b == block
        ));
        assert_eq!((plan.images(), plan.released()), (1, &[][..]));
        ledger
            .release_extent(sim, writer, &mut plan, &claim)
            .unwrap();
        assert_eq!(plan.images(), 2);
        ledger.abort(plan);

        let used = sight(sim, writer, &ctx).used.len();
        let drop = Change {
            drop: vec![0],
            ..Change::default()
        };
        change_file(sim, writer, ledger, &ctx, order, &drop).unwrap();
        let seen = sight(sim, writer, &ctx);
        assert_eq!(seen.used.len(), used - 8);
        assert_eq!(seen.entries[1], entry(100, 100));
    });
}

/// A fresh block is given back by an abort, not by a release.
#[test]
fn fresh_blocks_are_not_released() {
    let (image, ctx) = volume(581, Integrity::Off);
    on(&image, &ctx, |sim, writer, ledger| {
        let mut sheets = Sheets::new(3, 2);
        let (mut plan, new) = plan_move(sim, writer, ledger, &mut sheets, 530).unwrap();
        // The plan's own view reaches the new root and proves that much.
        let (_, claim, _) = root_leaf(&mut plan.view(sim, writer).unwrap()).unwrap();
        assert_eq!(claim.address(), new.start());
        assert_eq!(
            ledger.release_block(sim, writer, &mut plan, &claim),
            Err(PlanError::Release {
                block: 530,
                reason: ReleaseError::Fresh
            })
        );
        ledger.abort(plan);
    });
}

/// The reuse rules of a real data-check commit. Its written and freed blocks
/// take nothing new, data or metadata, until a checkpoint tail is durable. In
/// the other order only new data waits, and only for the next commit.
#[test]
fn data_check_commits_hold_their_blocks() {
    let integrity = Integrity::Experimental { data_check: true };
    let (image, ctx) = volume(1_200, integrity);
    let g = ctx.group;
    for order in [CommitOrder::DataCheck, CommitOrder::TwoFlush] {
        let holds = order == CommitOrder::DataCheck;
        on(&image, &ctx, |sim, writer, ledger| {
            plant_file(sim, writer, ledger, &ctx).unwrap();
            let add = |logical, goal| Change {
                add: vec![(logical, 4, goal, 4)],
                tag: logical + 1,
                ..Change::default()
            };
            change_file(sim, writer, ledger, &ctx, order, &add(0, 600)).unwrap();
            writer.checkpoint(sim, Clean::Never).unwrap();
            // An overwrite: new blocks at 700, the old ones at 600 freed.
            let from = sim.trace().len();
            let mut change = add(0, 700);
            change.drop = vec![0];
            change_file(sim, writer, ledger, &ctx, order, &change).unwrap();
            let flushes = sim.trace()[from..]
                .iter()
                .filter(|op| **op == Operation::Flush)
                .count();
            assert_eq!(flushes, if holds { 1 } else { 2 });

            let probe = |sim: &mut Simulator,
                         writer: &Writer<'_>,
                         ledger: &mut Allocator<'_>,
                         request: Request| {
                let mut sheets = Sheets::new(1, 0);
                let mut plan =
                    begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 1).unwrap();
                let got = ledger.allocate(sim, writer, &mut plan, &request).unwrap();
                ledger.abort(plan);
                got.start()
            };
            let freed = if holds { 604 } else { 600 };
            assert_eq!(probe(sim, writer, ledger, data(600, 1, 1)), 604);
            let request = metadata(600, Purpose::Ordinary);
            assert_eq!(probe(sim, writer, ledger, request), freed);

            // A move commits no data, so the order adds no hold to it. Its
            // old home still keeps direct data out. It ends the short hold.
            let old = g.data_start();
            move_root(sim, writer, ledger, 800).unwrap();
            assert_eq!(probe(sim, writer, ledger, data(600, 1, 1)), freed);
            assert_eq!(
                probe(sim, writer, ledger, metadata(old, Purpose::Ordinary)),
                old
            );
            move_root(sim, writer, ledger, 801).unwrap();
            assert_eq!(
                probe(sim, writer, ledger, metadata(800, Purpose::Ordinary)),
                800
            );
            assert_ne!(probe(sim, writer, ledger, data(800, 1, 1)), 800);
            writer.checkpoint(sim, Clean::Never).unwrap();
            for goal in [600, 800] {
                assert_eq!(probe(sim, writer, ledger, data(goal, 1, 1)), goal);
            }
        });
    }
}

/// Free blocks that only the ring keeps are not a full group. One
/// checkpoint makes them usable, and the trace shows it as its own step.
#[test]
fn held_space_asks_for_a_checkpoint() {
    let integrity = Integrity::Experimental { data_check: true };
    let (image, ctx) = volume(581, integrity);
    on(&image, &ctx, |sim, writer, ledger| {
        plant_file(sim, writer, ledger, &ctx).unwrap();
        let order = CommitOrder::DataCheck;
        let change = |add: Vec<_>, drop: Vec<_>| Change { add, drop, tag: 1 };
        let first = change(vec![(0, 15, 0, 15), (32, 15, 0, 15)], vec![]);
        change_file(sim, writer, ledger, &ctx, order, &first).unwrap();
        writer.checkpoint(sim, Clean::Never).unwrap();
        // 32 free. Overwrite 1 and free 15 more: 46 free, 16 of them held.
        let second = change(vec![], vec![0]);
        change_file(sim, writer, ledger, &ctx, order, &second).unwrap();
        let third = change(vec![(64, 14, 0, 14)], vec![32]);
        change_file(sim, writer, ledger, &ctx, order, &third).unwrap();
        let from = sim.trace().len();
        let mut sheets = Sheets::new(1, 0);
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Deletion, 48).unwrap();
        let mut got = 0;
        let block = loop {
            match ledger.allocate(sim, writer, &mut plan, &ask(0, 1, 1)) {
                Ok(_) => got += 1,
                Err(PlanError::CheckpointRequired(Trigger::Reuse { block })) => break block,
                Err(e) => panic!("{e:?}"),
            }
        };
        assert_eq!(got, 33, "15 freed blocks are held");
        assert!((517..581).contains(&block));
        assert_eq!(mutations(&sim.trace()[from..]), 0);
        writer.checkpoint(sim, Clean::Never).unwrap();
        // The plan goes on: a checkpoint changes no metadata.
        for _ in got..48 {
            ledger
                .allocate(sim, writer, &mut plan, &ask(0, 1, 1))
                .unwrap();
        }
        ledger.abort(plan);
    });
}

/// Each table and the page store run out at their own step. The plan can be
/// dropped every time, nothing is issued, and the next one works.
#[test]
fn memory_runs_out_step_by_step() {
    let (image, ctx) = volume(581, Integrity::Off);
    let mut sim = Simulator::reopen(image);
    let mut memory = Memory::new(&ctx);
    let admission = recover(&mut sim, &ctx, &mut memory.storage())
        .unwrap()
        .admission;
    let (storage, held) = memory.split();
    let mut writer = GroupWriter::new(admission, storage, held);
    let mut desk = Desk::new(1);
    let mut ledger = desk.open(&mut writer);
    // One writer, one ledger.
    let mut second = Desk::new(1);
    assert!(Allocator::new(&mut writer, &mut second.buffers, &mut second.reserved).is_none());

    let from = sim.trace().len();
    let need = |images| Need::images(images).with(Purpose::Ordinary, 2);
    for (homes, cap, images, resource) in [
        (2, 9, 3, Some(Resource::Records)),
        (3, 2, 3, Some(Resource::Pages)),
        (3, 3, 3, None),
    ] {
        let mut sheets = Sheets::new(homes, 0);
        sheets.heap.cap = Some(cap);
        let result = ledger.begin(&mut sim, &writer, sheets.storage(), &need(images));
        match resource {
            None => ledger.abort(result.unwrap()),
            Some(want) => match result.err() {
                Some(PlanError::Resource(e)) => {
                    assert_eq!((e.resource, e.needed), (want, 3));
                }
                other => panic!("{other:?}"),
            },
        }
        assert_eq!(ledger.promised(Purpose::Ordinary), 0);
    }
    let mut sheets = Sheets::new(1, 0);
    let mut plan = ledger
        .begin(&mut sim, &writer, sheets.storage(), &need(1))
        .unwrap();
    let request = metadata(0, Purpose::Ordinary);
    ledger
        .allocate(&mut sim, &writer, &mut plan, &request)
        .unwrap();
    // The table of runs is full, before a bit changes.
    let refused = ledger.allocate(&mut sim, &writer, &mut plan, &request);
    assert!(matches!(
        refused,
        Err(PlanError::Resource(e)) if e.limit == 1 && e.needed == 2
    ));
    assert_eq!(plan.drawn(Purpose::Ordinary), (1, 2));
    ledger.abort(plan);
    // No image left for the bitmap block.
    let mut none = Sheets::new(0, 0);
    let mut plan = ledger
        .begin(&mut sim, &writer, none.storage(), &need(0))
        .unwrap();
    assert_eq!(
        ledger.allocate(&mut sim, &writer, &mut plan, &request),
        Err(PlanError::Images {
            needed: 1,
            limit: 0
        })
    );
    assert_eq!(plan.drawn(Purpose::Ordinary), (0, 2));
    ledger.abort(plan);
    assert_eq!(mutations(&sim.trace()[from..]), 0);
    move_root(&mut sim, &mut writer, &mut ledger, 530).unwrap();
    println!(
        "MEMORY,ledger {} bytes and {} per run,plan {} bytes and 4096+8 per image,stack {}",
        size_of::<Buffers>() + size_of::<Allocator<'_>>(),
        size_of::<astrafs_core::format2::alloc::Reserved>(),
        size_of::<Plan<'_, Heap>>(),
        size_of::<[(u64, &Block); 250]>(),
    );
}

/// Commit checks what the plan can know: data only in its own data blocks,
/// images only in its own metadata blocks. The writer checks the items.
#[test]
fn commits_check_the_plan() {
    let (image, ctx) = volume(581, Integrity::Off);
    on(&image, &ctx, |sim, writer, ledger| {
        let from = sim.trace().len();
        let mut sheets = Sheets::new(3, 1);
        let mut plan = begin(sim, writer, ledger, &mut sheets, Purpose::Ordinary, 2).unwrap();
        let block = [7; 4096];
        let run = ledger
            .allocate(sim, writer, &mut plan, &data(530, 1, 1))
            .unwrap();
        for at in [529, 531, 515] {
            let refused = ledger.commit(
                sim,
                writer,
                &mut plan,
                &[(at, &block)],
                CommitOrder::TwoFlush,
            );
            assert_eq!(refused, Err(PlanError::Data { block: at }));
        }
        // No image goes to a data block or to somebody else's.
        let sequence = plan.sequence();
        for at in [run.start(), 517, 515] {
            let image = leaf::<Inodes>(&ctx, 540, sequence, &[1]);
            assert_eq!(
                ledger.put_new::<SimError, _, _>(writer, &mut plan, at, &image),
                Err(PlanError::Home { block: at })
            );
        }
        let new = ledger
            .allocate(sim, writer, &mut plan, &metadata(540, Purpose::Ordinary))
            .unwrap();
        // An image for another address or of another sequence.
        for (at, sequence) in [(541, sequence), (540, sequence - 1)] {
            let image = leaf::<Inodes>(&ctx, at, sequence, &[1]);
            let put = ledger.put_new::<SimError, _, _>(writer, &mut plan, new.start(), &image);
            assert!(matches!(put, Err(PlanError::Image(_))));
        }
        let anchor = Anchor {
            inode_root: 1,
            ..*plan.anchor()
        };
        assert!(matches!(
            ledger.set_anchor::<SimError, _, _>(writer, &mut plan, &anchor),
            Err(PlanError::Image(e)) if e.field == Field::InodeRoot
        ));
        assert_eq!(plan.anchor().inode_root, 517);
        // The counts that belong to the allocator stay.
        let anchor = Anchor {
            free_blocks: 1,
            reserve_blocks: 1,
            next_inode: 9,
            ..*plan.anchor()
        };
        ledger
            .set_anchor::<SimError, _, _>(writer, &mut plan, &anchor)
            .unwrap();
        let staged = plan.anchor();
        assert_eq!(
            (staged.free_blocks, staged.reserve_blocks, staged.next_inode),
            (63, 32, 9)
        );
        // Data that no item names: the writer refuses, and the plan is
        // sealed but can still be dropped.
        let image = leaf::<Inodes>(&ctx, 540, sequence, &[1]);
        ledger
            .put_new::<SimError, _, _>(writer, &mut plan, 540, &image)
            .unwrap();
        let refused = ledger.commit(
            sim,
            writer,
            &mut plan,
            &[(530, &block)],
            CommitOrder::TwoFlush,
        );
        assert!(matches!(
            refused,
            Err(PlanError::Write(WriteError::Invalid(_)))
        ));
        assert_eq!(
            ledger.allocate(sim, writer, &mut plan, &data(0, 1, 1)),
            Err(PlanError::Closed)
        );
        ledger.abort(plan);
        assert_eq!(mutations(&sim.trace()[from..]), 0);
        assert!(!writer.is_stopped());
        move_root(sim, writer, ledger, 530).unwrap();
    });
}

/// A group of 2^33 blocks that starts at 2^33. Only blocks that differ from
/// a fresh format are stored.
struct Far {
    blocks: BTreeMap<u64, Block>,
    ctx: Context,
    trace: Vec<Operation>,
}

impl Far {
    fn new() -> Self {
        let header = VolumeHeader {
            blocks: 1 << 34,
            volume_id: VOLUME,
            generation: 1,
            features: Features {
                compat: 0,
                ro_compat: 0,
                incompat: 0,
            },
            groups: 2,
            journal: 512,
            hash_key: [0; 16],
            label: [0; 64],
        };
        let mut block = [0; 4096];
        let ctx = Context::new(&header.encode(0, &mut block).unwrap(), 2).unwrap();
        let g = ctx.group;
        let mut blocks = BTreeMap::new();
        let tail = Tail {
            k: 1,
            c: 1,
            next: g.ring_start(),
            chain: 0,
            flags: 0,
            epoch: 1,
            floor: 0,
        };
        for slot in tail.slot().copies() {
            tail.encode_at(slot, &ctx, &mut block).unwrap();
            blocks.insert(g.tail_address(slot), block);
        }
        assert_eq!(tail.slot(), TailSlot::B);
        let anchor = Anchor {
            inode_root: g.data_start(),
            next_inode: 2,
            inodes: 1,
            directories: 1,
            free_blocks: g.end() - g.data_start() - 1,
            reserve_blocks: 262_144,
            ..Anchor::default()
        };
        anchor.encode(1, &ctx, &mut block).unwrap();
        blocks.insert(g.start(), block);
        blocks.insert(
            g.data_start(),
            leaf::<Inodes>(&ctx, g.data_start(), 1, &[1]),
        );
        Self {
            blocks,
            ctx,
            trace: Vec::new(),
        }
    }

    fn fresh_bitmap(&self, k: u64) -> Block {
        let g = self.ctx.group;
        let mut bits = [0; BODY];
        let first = k * 32_224;
        let fixed = g.data_start() + 1 - g.start();
        for i in (0..32_224).filter(|i| first + i < fixed || first + i >= g.size()) {
            bits[(i / 8) as usize] |= 1 << (i % 8);
        }
        let mut out = [0; 4096];
        Bitmap::encode(k, &bits, 1, &self.ctx, &mut out).unwrap();
        out
    }
}

impl ReadBlocks for Far {
    type Error = SimError;
    fn capacity(&mut self) -> Result<u64, SimError> {
        Ok(1 << 34)
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), SimError> {
        self.trace.push(Operation::Read(block));
        let g = self.ctx.group;
        *out = if let Some(stored) = self.blocks.get(&block) {
            *stored
        } else if let Some(k) = g.bitmap_index(block) {
            self.fresh_bitmap(k)
        } else if let Some(j) = g.summary_index(block) {
            let last = g.bitmap_blocks() - 1;
            let values: Vec<_> = (j * 1007..((j + 1) * 1007).min(last + 1))
                .map(|k| {
                    // One run behind the fixed blocks and the root leaf,
                    // which fill the first bitmap blocks here.
                    let fixed = g.data_start() + 1 - g.start();
                    let end = ((k + 1) * 32_224).min(g.size());
                    let free = end.saturating_sub(fixed.max(k * 32_224));
                    entry(free as u16, free as u16)
                })
                .collect();
            let mut out = [0; 4096];
            Summary::encode(j, &values, 1, &self.ctx, &mut out).unwrap();
            out
        } else {
            [0; 4096]
        };
        Ok(())
    }
}

impl BlockDevice for Far {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), SimError> {
        self.trace.push(Operation::Write(block));
        self.blocks.insert(block, *data);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), SimError> {
        self.trace.push(Operation::Flush);
        Ok(())
    }
}

/// What promises read on the large group: the summaries once, and bitmap
/// blocks until the promise and its floor are covered.
#[test]
fn promises_read_little_of_a_large_group() {
    // Fixed blocks fill the first eight bitmap blocks and part of the ninth.
    for (purpose, count) in [
        (Purpose::Ordinary, 17),
        (Purpose::Overwrite, 13),
        (Purpose::TreeGrowth, 11),
        (Purpose::Deletion, 9),
    ] {
        let mut far = Far::new();
        let ctx = far.ctx;
        let s = ctx.group.summary_blocks();
        session(&mut far, &ctx, |far, writer, ledger| {
            let mut sheets: [Sheets; 3] = core::array::from_fn(|_| Sheets::new(4, 1));
            let [a, b, c] = &mut sheets;
            let need = Need::images(1).with(purpose, 1);
            let from = far.trace.len();
            let mut first = ledger.begin(far, writer, a.storage(), &need).unwrap();
            // The anchor comes on top. The first summary block is read again
            // to compare its entries with the counted blocks.
            let s = s + 1;
            assert_eq!(far.trace.len() - from, 1 + (s + count) as usize);
            assert_eq!(
                (ledger.stats.summary_reads, ledger.stats.count_reads),
                (s, count)
            );
            println!("COST,large group,{purpose:?},first promise,{s} summary,{count} bitmap");
            let from = far.trace.len();
            let second = ledger.begin(far, writer, b.storage(), &need).unwrap();
            assert_eq!(far.trace.len() - from, 1, "only the anchor");
            ledger.join(far, writer, &mut first, &need).unwrap();
            assert_eq!(far.trace.len() - from, 1);
            ledger.abort(first);
            ledger.abort(second);
            // A commit and a checkpoint keep the count.
            move_root(far, writer, ledger, 0).unwrap();
            let counted = ledger.stats.count_reads;
            assert_eq!(counted, count.max(11));
            writer.checkpoint(far, Clean::Never).unwrap();
            let summaries = ledger.stats.summary_reads;
            ledger.begin(far, writer, c.storage(), &need).unwrap();
            assert_eq!(ledger.stats.count_reads, counted);
            assert_eq!(ledger.stats.summary_reads, summaries);
        })
        .unwrap();
    }
}

/// Addresses beyond 2^32, 266,570 bitmap blocks, and the step from summary
/// block 0 to 1 between bitmap blocks 1,006 and 1,007.
#[test]
fn a_large_group() {
    let mut far = Far::new();
    let ctx = far.ctx;
    let g = ctx.group;
    assert!(g.start() >= 1 << 33 && g.size() > 1 << 32);
    let (m, s) = (g.bitmap_blocks(), g.summary_blocks());
    session(&mut far, &ctx, |far, writer, ledger| {
        let goals = [1_006, 1_007].map(|k| g.start() + k * 32_224);
        let from = far.trace.len();
        assert_eq!(
            move_root(far, writer, ledger, goals[1] - 1),
            Ok(goals[1] - 1)
        );
        let stats = ledger.stats;
        // The first promise adds up all summary blocks, as a mount does. The
        // search reads its summary block again if another one is in memory.
        assert_eq!((stats.summary_reads, stats.bitmap_reads), (s + 1, 2));
        // The promise also counts the bitmap up to the block, the floor of
        // tree growth and no further. Fixed blocks fill the first eight.
        assert_eq!((stats.fallback_reads, stats.count_reads), (0, 11));
        println!("COST,{m} bitmap blocks,first plan,{stats:?}");
        // Also the anchor for the promise and for the walk, and the leaf.
        let reads = far.trace[from..]
            .iter()
            .filter(|op| matches!(op, Operation::Read(_)))
            .count();
        assert_eq!(reads as u64, s + 1 + 2 + 11 + 3);
        assert_eq!(move_root(far, writer, ledger, goals[1]), Ok(goals[1]));
        assert_eq!(ledger.stats.summary_reads, s + 2);
        // Later promises go on from the same count.
        assert_eq!(ledger.stats.count_reads, 11);
        assert_eq!(move_root(far, writer, ledger, goals[0]), Ok(goals[0]));
        assert_eq!(move_root(far, writer, ledger, g.end() - 1), Ok(g.end() - 1));
        let from = far.trace.len();
        writer.checkpoint(far, Clean::Never).unwrap();
        let summaries: Vec<_> = far.trace[from..]
            .iter()
            .filter_map(|op| match op {
                Operation::Write(b) => g.summary_index(*b),
                _ => None,
            })
            .collect();
        assert_eq!(summaries, [0, 1, s - 1]);
        for k in [0, 1_006, 1_007, m - 1] {
            assert_eq!(ledger.audit(far, writer, k), Ok(true));
        }
        assert_eq!(ledger.take_report(), None);

        // A request that no bitmap block can meet ends at the budget. It
        // never reads all of the group in one call.
        let mut heap = Heap::default();
        let (mut homes, mut freed) = ([0; 1], [(0, 0); 0]);
        let storage = PlanStorage {
            pages: &mut heap,
            homes: &mut homes,
            freed: &mut freed,
            converted: &mut [],
            moved: &mut [],
        };
        // More than the group has: the refusal must count, piece by piece.
        let need = Need::images(1)
            .with(Purpose::Ordinary, u32::MAX)
            .with(Purpose::Deletion, u32::MAX);
        let before = ledger.stats.count_reads;
        let refused = ledger.begin(far, writer, storage, &need).err();
        // One of the 1,024 further blocks has a pin.
        let resume = g.start() + (11 + 1_024) * 32_224;
        assert_eq!(refused, Some(PlanError::Budget { resume }));
        assert_eq!(ledger.stats.count_reads - before, 1_024);
    })
    .unwrap();
}
