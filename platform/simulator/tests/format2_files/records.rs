// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One mapping item over many records of its plan. Neighbors on disk join in the
//! mapping, but each call keeps its own record, so the commit has to look the item up
//! part by part.

use crate::{
    bench::{Bench, PLAIN, id, started, step, survives},
    desk::Sheets,
    evidence::{claim_at, edit, mapping_of, reserve, write},
    model::FileOp,
    world::open_with,
};
use astrafs_core::format2::{
    Context,
    alloc::{Moved, PlanError},
    query::OpenFile,
};
use astrafs_simulator::{Image, SimError, Simulator};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Records {
    /// A run of the ledger for each block.
    New,
    /// An entry of the conversion table for each block.
    Converted,
    /// The same, and a record of its move for each block.
    Moved,
}

/// Where the moved extent goes.
const AWAY: u64 = 5_000;

fn roomy<R>(
    image: &Image,
    ctx: &Context,
    n: usize,
    f: impl FnOnce(&mut Bench<'_, '_, '_, '_, Simulator>) -> R,
) -> (R, Image) {
    let mut sim = Simulator::reopen(image.clone());
    let result = open_with(&mut sim, ctx, PLAIN.order, n + 8, |w| {
        w.sheets = Sheets::new(250, n + 8);
        w.sheets.moved = vec![Moved::default(); n];
        let mut b = Bench::new(w);
        b.table = vec![(0, 0); n + 8];
        f(&mut b)
    });
    (result, sim.into_durable())
}

/// One plan with `n` records for the blocks of one item, and its commit.
fn commit(kind: Records, n: u64) {
    let (image, ctx) = started(2 * n + 300, PLAIN, 2);
    let ((), image) = roomy(&image, &ctx, n as usize, |b| {
        if kind != Records::New {
            b.run(2, &reserve(0, n)).unwrap();
        }
        b.w.checkpoint();
    });
    let (state, image) = roomy(&image, &ctx, n as usize, |b| {
        b.learn(2);
        let before = b.w.state();
        let first = if kind == Records::Moved { AWAY } else { 0 };
        let ops: Vec<FileOp> = match kind {
            Records::New => (0..n).map(|i| reserve(i, 1)).collect(),
            // From the end, so that no entry continues the last one.
            _ => (0..n).rev().map(|i| write(first + i, 1)).collect(),
        };
        let sequence = b.plan(|files, plan, open| {
            if kind == Records::Moved {
                for i in (0..n as u32).rev() {
                    let all = claim_at(files, plan, 2, 0);
                    let part = all.part(i, 1).unwrap();
                    let done: Result<(), PlanError<SimError>> =
                        files.ledger.relocate_extent(files.writer, plan, &part);
                    done.unwrap();
                }
                edit(files, plan, 2, |_, items| items[0].0.logical = AWAY);
            }
            let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
            for op in &ops {
                assert_eq!(step(files, plan, file, op, 9)?, op.length());
            }
            let mut view = plan.view(files.device, files.writer).unwrap();
            let items = mapping_of(&mut view, 2).1;
            assert_eq!(items.len(), 1);
            assert_eq!(u64::from(items[0].0.blocks), n);
            let converted = if kind == Records::New { 0 } else { n as usize };
            assert_eq!(plan.converted().len(), converted);
            Ok(plan.sequence())
        });
        let sequence = sequence.unwrap();
        let model = b.models.get_mut(&2).unwrap();
        if kind == Records::Moved {
            let slots = std::mem::take(&mut model.slots);
            model.slots = slots.into_iter().map(|(at, s)| (at + AWAY, s)).collect();
        }
        for op in &ops {
            model.apply(op, op.length(), sequence);
        }
        b.check_state(&before)
    });
    survives(&image, &ctx, &state);
}

/// The commit takes one item with a record for each of its blocks. The sizes are those
/// of the cost table in `doc/format2-mappings.md`.
#[test]
fn one_item_over_many_records() {
    let most = if cfg!(debug_assertions) { 256 } else { 1_024 };
    for kind in [Records::New, Records::Converted, Records::Moved] {
        for n in [32, 64, 128, 256, 512, 1_024] {
            if n <= most {
                println!("RECORDS,{kind:?},{n}");
                commit(kind, n);
            }
        }
    }
}
