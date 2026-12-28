// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The largest steps, and steps with little memory. The lines that start with STEP
//! are the measured column of the budgets in `doc/format2-orphans.md`.

use crate::{
    bench::{PLAIN, clean, id, step},
    desk::Sheets,
    graft::{Ext, Shape, deeper, graft, stacked},
    lab::{Lab, lab},
    model::{BLOCK, FileOp},
    plant::{Plot, chain},
    tree::{full_path, orphanage},
    world::{ORDERS, Op, fresh, name, state_of},
};
use astrafs_core::{
    ReadBlocks,
    format2::{
        Context,
        alloc::PlanError,
        journal::storage::Resource,
        names::NameError,
        query::{FileError, OpenFile},
        reclaim::Reclaimed,
    },
};
use astrafs_simulator::{Image, Simulator};

const BITS: u64 = 32_224;

/// 45 leaves under seven levels of nodes, with blocks in as many bitmap blocks as the
/// group has from `from` on.
fn wide(ctx: &Context, from: u64) -> Shape {
    let regions = ctx.group.bitmap_blocks() - from - 2;
    let spot = |n: u64| ctx.group.start() + BITS * (from + n % regions) + 40 + n / regions;
    let leaf = |i: u64| {
        let own = (0..9).map(|j| -> Ext {
            let n = 9 * i + j;
            (3 * n, spot(n), 1, !n.is_multiple_of(4))
        });
        Shape::Leaf(27 * i, own.collect())
    };
    let halves = [0..22, 22..45].map(|r| deeper(stacked(r.map(leaf).collect(), 30), 5));
    let [a, b] = halves;
    Shape::Node(0, vec![a, b])
}

fn report(l: &Lab<'_, '_, '_, '_, '_, '_, Simulator>, what: &str) {
    let m = l.b.last;
    println!(
        "STEP,{what},images={},leaves={},bitmaps={},freed={},budget=195",
        m.images, m.leaves, m.bitmaps, l.b.w.last.freed
    );
    assert!(
        m.images <= 195 && m.leaves <= 32 && m.bitmaps <= 128,
        "{what}"
    );
}

/// The last file of an inode tree and an orphan tree of eight levels, each block in a
/// bitmap block of its own, with a mapping tree of eight levels over 130 more.
#[test]
fn the_largest_reclamation() {
    let two = |items| Plot::Node(vec![chain(6, items), chain(6, 1)]);
    let (new, ctx) = fresh(140 * BITS, ORDERS[0]);
    let mut plant = orphanage(&ctx, 2, vec![2, 3], two(1));
    plant.step = BITS + 1;
    plant.inode_plot = two(2);
    let image = plant.image(&new);
    let shape = wide(&ctx, 1);
    let image = graft(&image, &ctx, 3, 2_000 * BLOCK, &shape, ctx.group.end() - 1);
    assert_eq!(state_of(&image, &ctx).inodes[&3].tree.unwrap().1, 7);
    lab(&image, &ctx, PLAIN, |l| {
        l.b.w.sheets = Sheets::new(250, 256);
        let mut parts = 0;
        loop {
            let done = l.checked();
            report(l, "final reclamation");
            match done {
                Reclaimed::Part { inode: 3, .. } => parts += 1,
                Reclaimed::Removed { inode: 3, .. } => break,
                _ => {}
            }
        }
        assert!(parts >= 2, "{parts}");
    });
}

/// The first part of a truncate that also splits an orphan tree up to eight levels.
#[test]
fn the_largest_first_part() {
    let (image, ctx, file) = full_path(6, 140 * BITS);
    let shape = wide(&ctx, 1);
    let top = ctx.group.end() - 1;
    let image = graft(&image, &ctx, file, 2_000 * BLOCK, &shape, top);
    lab(&image, &ctx, PLAIN, |l| {
        l.b.w.sheets = Sheets::new(250, 256);
        l.b.learn(file);
        l.open(file);
        assert_eq!(l.chunk(file, &FileOp::Truncate(2 * BLOCK)), Ok(1));
        report(l, "first part of a truncate");
        let state = l.state();
        assert_eq!(state.orphan_root.1, 7);
        // The name goes, and the record changes in place.
        let before = l.b.w.last;
        l.name(&Op::Unlink(1, name(file - 2, 9))).unwrap();
        println!("STEP,unlink of a truncated file,images={}", l.b.last.images);
        assert!(l.b.last.images <= 53 && before.allocated > 0);
        while !matches!(l.reclaim().unwrap(), Reclaimed::Truncated { inode, .. } if inode == file) {
            l.b.check_state(&state);
        }
        report(l, "last part of a truncate");
    });
}

/// What the bitmap of the group says, without a list of blocks.
fn allocated(l: &mut Lab<'_, '_, '_, '_, '_, '_, Simulator>) -> u64 {
    let g = l.b.w.ctx.group;
    let homes = g.bitmap_start()..g.bitmap_start() + g.bitmap_blocks();
    homes
        .map(|home| {
            let page = raw(l, home);
            page[64..4092]
                .iter()
                .map(|b| u64::from(b.count_ones()))
                .sum::<u64>()
        })
        .sum()
}

fn raw(l: &mut Lab<'_, '_, '_, '_, '_, '_, Simulator>, home: u64) -> [u8; 4096] {
    if let Some(page) = l.b.w.writer.pinned(home) {
        return *page;
    }
    let mut page = [0; 4096];
    l.b.w.device.read(home, &mut page).unwrap();
    page
}

/// Blocks and size of inode 2, and its orphan record.
type Line = (u64, u64, Option<(u8, u64)>);
fn line(l: &mut Lab<'_, '_, '_, '_, '_, '_, Simulator>) -> Option<Line> {
    let anchor = raw(l, l.b.w.ctx.group.start());
    let word = |page: &[u8], at: usize| u64::from_le_bytes(page[at..at + 8].try_into().unwrap());
    let inodes = raw(l, word(&anchor, 64));
    let record = inodes[64..]
        .chunks(256)
        .take(15)
        .find(|r| word(r, 0) == 2)?;
    let orphan = match word(&anchor, 80) {
        0 => None,
        root => {
            let leaf = raw(l, root);
            assert_eq!(word(&leaf, 64), 2);
            Some((leaf[72], word(&leaf, 80)))
        }
    };
    Some((word(record, 48), word(record, 40), orphan))
}

/// An operation without the model, which keeps one entry for each block.
fn bare(l: &mut Lab<'_, '_, '_, '_, '_, '_, Simulator>, op: &FileOp) {
    let truncates = matches!(op, FileOp::Truncate(_));
    let mut left = op.clone();
    loop {
        let done =
            l.b.plan(|files, plan, open| {
                let file = open.entry(2).or_insert_with(|| OpenFile::new(id(2)));
                step(files, plan, file, &left, 5)
            })
            .unwrap();
        // The worker finishes a truncate.
        if done == left.length() || truncates {
            return;
        }
        left = left.after(done);
    }
}

/// Items with up to 2^21 blocks, more than one transaction may free. Each part ends at
/// a bitmap block, and the free bits, the block count and the cursor go together.
#[test]
fn an_extent_goes_in_portions() {
    let blocks = 134 * BITS;
    let (mut image, ctx) = clean(136 * BITS, PLAIN, 1);
    let length = blocks * BLOCK;
    (_, image) = lab(&image, &ctx, PLAIN, |l| {
        bare(l, &FileOp::Preallocate(0, length, false));
    });
    let step = |image: &Image, act: &dyn Fn(&mut Lab<'_, '_, '_, '_, '_, '_, Simulator>)| {
        lab(image, &ctx, PLAIN, |l| {
            let (old, bits) = (line(l), allocated(l));
            act(l);
            let (new, left) = (line(l), allocated(l));
            // No tree but the mapping can have changed, besides the orphan leaf.
            let trees = |l: &Option<Line>| u64::from(l.is_some_and(|l| l.2.is_some()));
            let count = |l: &Option<Line>| l.map_or(0, |l| l.0);
            assert_eq!(
                bits + count(&new) + trees(&new),
                left + count(&old) + trees(&old)
            );
            report(l, "a large extent");
            (count(&old) - count(&new), new)
        })
    };
    // Inside the first item.
    let cut = 100_001;
    let size = (cut - 1) * BLOCK + 9;
    let ((freed, new), mut image) = step(&image, &|l| {
        bare(l, &FileOp::Truncate(size));
    });
    let mut last = new.unwrap();
    let mut all = freed;
    let mut parts = 1;
    while let Some((2, cursor)) = last.2 {
        assert_eq!(last.1, size);
        let ((freed, new), next) = step(&image, &|l| {
            l.reclaim().unwrap();
        });
        assert!(freed > BITS);
        image = next;
        last = new.unwrap();
        assert!(last.2.is_none_or(|o| o.1 >= cursor + freed - 9));
        all += freed;
        parts += 1;
    }
    println!("PORTIONS,truncate,blocks={all},transactions={parts}");
    assert!(parts >= 2);
    assert_eq!((last.0, last.2), (cut, None));
    // Up again, and all of it by the removal of the inode.
    (_, image) = lab(&image, &ctx, PLAIN, |l| {
        bare(l, &FileOp::Preallocate(0, length, false));
        l.b.w.checkpoint();
        l.name(&crate::lab::unlink("file0")).unwrap();
    });
    let mut parts = 0;
    loop {
        let ((freed, new), next) = step(&image, &|l| {
            l.reclaim().unwrap();
        });
        assert!(freed > BITS);
        image = next;
        parts += 1;
        if new.is_none() {
            break;
        }
    }
    println!("PORTIONS,removal,transactions={parts}");
    let state = state_of(&crate::world::recovered(&image, &ctx).1, &ctx);
    assert_eq!((state.used.len(), parts >= 2), (1, true));
}

/// With any number of slots for released extents a step goes on or says what it
/// lacks, and never leaves the plan half done.
#[test]
fn small_tables_make_small_steps() {
    let (image, ctx) = crate::lab::fragmented(PLAIN, 61, 8);
    let mut least = None;
    for freed in 0..80 {
        let ((), image) = lab(&image, &ctx, PLAIN, |l| {
            l.b.learn(2);
            l.open(2);
            l.b.w.sheets = Sheets::new(250, freed);
            let before = l.state();
            let mut parts = 1;
            let cut = FileOp::Truncate(BLOCK);
            let mut result = l.chunk(2, &cut).map(|_| Reclaimed::Passed);
            let mut last = before;
            while !matches!(result, Ok(Reclaimed::Idle) | Err(_)) {
                last = l.state();
                result = l.reclaim();
                parts += 1;
            }
            match result {
                Ok(_) => {
                    least = least.or(Some(freed));
                    if freed % 10 == 0 {
                        println!("SMALL,slots={freed},transactions={parts}");
                    }
                    assert!(l.state().orphans.is_empty());
                }
                Err(FileError::Inode(NameError::Plan(PlanError::Resource(error)))) => {
                    assert!(least.is_none(), "{freed} is too few again");
                    assert_eq!(error.resource, Resource::Records);
                    assert!(error.limit == freed as u64 && error.needed > error.limit);
                    // Nothing has changed, and more slots help.
                    assert!(l.state() == last);
                    l.b.w.sheets = Sheets::new(250, 128);
                    if last.orphans.is_empty() {
                        l.chunk(2, &cut).unwrap();
                    }
                    l.finish_checked();
                    assert!(l.state().orphans.is_empty());
                }
                Err(other) => panic!("{other:?}"),
            }
        });
        crate::world::recovered(&image, &ctx);
    }
    println!("SMALL,least slots={least:?}");
    assert!(least.is_some_and(|n| n <= 12));
    // Fewer pages than the promise of a step.
    lab(&image, &ctx, PLAIN, |l| {
        l.b.learn(2);
        l.b.w.sheets = Sheets::new(194, 128);
        assert!(l.b.chunk(2, &FileOp::Truncate(BLOCK)).is_err());
        l.b.w.sheets = Sheets::new(195, 128);
        assert_eq!(l.b.chunk(2, &FileOp::Truncate(BLOCK)), Ok(1));
        assert!(l.finish_checked() > 0);
    });
}
