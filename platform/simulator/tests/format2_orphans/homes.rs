// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Every bitmap block that a truncate or a removal changes, also those of the tree
//! blocks that go in its last step (F5 of AFS-META2c-FIX3). What a transaction has
//! changed is read from the bytes that went to the device.

use crate::{
    bench::{DATA_CHECK, DIGESTS, MODES, Mode, PLAIN, clean, survives},
    desk::Sheets,
    generated::bytes,
    graft::{Ext, Shape, deeper, graft, stacked},
    grove::seal,
    lab::{Lab, lab, lab_on, unlink},
    model::{BLOCK, FileOp},
    plant::{Plot, chain},
    rig::{Coverage, Event, History, Kind, Reach, Recorder, Rng, peek, store, survivors_in},
    tree::orphanage,
    world::{Op, check::check, recovered, state_of},
};
use astrafs_core::format2::{
    Context,
    envelope::Generation,
    free::{Bitmap, Summary},
    fsck::{Code, Status},
    inode::record_crc,
    reclaim::Reclaimed,
};
use astrafs_simulator::{Image, Simulator};
use std::collections::BTreeSet;

const BITS: u64 = 32_224;
/// What one truncate may change, and what one transaction of it may log.
const HOMES: usize = 128;
const IMAGES: usize = 195;

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Recorder>;

/// The first block of bitmap block `k` that nobody uses here, with room for `more`.
fn spot(ctx: &Context, k: u64, more: u64) -> u64 {
    ctx.group.start() + BITS * k + 40 + more
}

/// The bitmap homes among the images that went to the ring from event `from` on, and
/// the number of all images. Nothing here asks the writer or the plan.
fn logged(ctx: &Context, log: &[Event]) -> (BTreeSet<u64>, usize) {
    let ring = ctx.group.ring_start()..ctx.group.bitmap_start();
    let mut homes = BTreeSet::new();
    let mut images = 0;
    for event in log {
        let Event::Write(at, page) = event else {
            continue;
        };
        if !ring.contains(at) || page.starts_with(b"AFS2JDSC") {
            continue;
        }
        images += 1;
        if page.starts_with(b"AFS2BMAP") {
            homes.insert(u64::from_le_bytes(page[8..16].try_into().unwrap()));
        }
    }
    (homes, images)
}

/// The bitmap homes whose bits differ between two images at rest.
fn changed(ctx: &Context, old: &Image, new: &Image) -> BTreeSet<u64> {
    let g = ctx.group;
    let homes = g.bitmap_start()..g.bitmap_start() + g.bitmap_blocks();
    let bits = |image: &Image, home| peek(image, home)[64..4092].to_vec();
    homes.filter(|h| bits(old, *h) != bits(new, *h)).collect()
}

/// One transaction on an image at rest: `act`, a power loss right after it, a recovery
/// from the bytes and the comparison of the three ways to count its bitmap homes.
fn transaction<R>(
    image: &Image,
    ctx: &Context,
    mode: Mode,
    what: &str,
    act: impl FnOnce(&mut L<'_, '_, '_, '_, '_, '_>) -> R,
) -> (R, Image, usize) {
    let mut device = Recorder::new(Simulator::reopen(image.clone()));
    let (result, from, most, freed) = lab_on(&mut device, ctx, mode, |l| {
        l.b.w.sheets = Sheets::new(250, 256);
        let from = l.b.w.device.log.len();
        let result = act(l);
        assert!(l.b.w.writer.checkpoint_due().is_none());
        (result, from, l.b.last, l.b.w.last.freed)
    });
    let (homes, images) = logged(ctx, &device.log[from..]);
    let after = device.sim.into_durable();
    let (after, _) = recover(&after, ctx, mode);
    let bits = changed(ctx, image, &after);
    println!(
        "HOMES,{what},{mode:?},homes={},changed={},images={images},freed={freed}",
        homes.len(),
        bits.len(),
    );
    assert_eq!(homes.len(), most.bitmaps, "{what}");
    assert_eq!(images, most.images, "{what}");
    // A bitmap block without a changed bit is one whose changes cancel out.
    assert!(bits.is_subset(&homes), "{what}");
    assert!(homes.len() <= HOMES, "{what}: {} homes", homes.len());
    assert!(images <= IMAGES && most.leaves <= 32, "{what}");
    (result, after, homes.len())
}

/// Recover from the bytes alone and rest again.
fn recover(image: &Image, ctx: &Context, mode: Mode) -> (Image, u64) {
    let (sequence, image) = lab(image, ctx, mode, |l| l.b.w.writer.newest());
    (image, sequence)
}

/// What the checker says of an image at rest. The count in the anchor may be behind, as
/// long as no allocation has asked for it.
fn is_clean(image: &Image, what: &str) {
    let (report, mut found) = check(image);
    found.all.retain(|f| f.code != Code::FreeCount);
    assert_eq!(
        (report.status(), found.all),
        (Status::Clean, Vec::new()),
        "{what}"
    );
}

/// Give the group its only orphan record, a truncate of file 2 that has come to block 9.
/// The leaf lies at `to`.
fn record(image: &Image, ctx: &Context, to: u64) -> Image {
    let g = ctx.group;
    let mut anchor = peek(image, g.start());
    assert_eq!(anchor[80..88], [0; 8]);
    let inodes = u64::from_le_bytes(anchor[64..72].try_into().unwrap());
    // The envelope is that of the inode leaf, which also belongs to the group.
    let mut leaf = peek(image, inodes);
    leaf[..8].copy_from_slice(b"AFS2ORPH");
    leaf[8..16].copy_from_slice(&to.to_le_bytes());
    leaf[38..40].copy_from_slice(&1u16.to_le_bytes());
    leaf[64..].fill(0);
    leaf[64] = 2;
    leaf[72] = 2;
    leaf[80] = 9;
    anchor[80..88].copy_from_slice(&to.to_le_bytes());
    seal(&mut leaf);
    seal(&mut anchor);
    let image = store(image, &[(to, leaf), (g.start(), anchor)]);
    bits(&image, ctx, &[(to, 1, true)])
}

/// Set or clear ranges of bits, and write the summaries and the count for that.
fn bits(image: &Image, ctx: &Context, ranges: &[(u64, u64, bool)]) -> Image {
    let g = ctx.group;
    let mut blocks = Vec::new();
    let mut entries = Vec::new();
    let mut free = 0;
    for k in 0..g.bitmap_blocks() {
        let home = g.bitmap_start() + k;
        let own = g.start() + BITS * k..g.start() + BITS * (k + 1);
        let mut page = peek(image, home);
        for &(start, count, on) in ranges {
            for block in start.max(own.start)..(start + count).min(own.end) {
                let i = block - own.start;
                let byte = &mut page[64 + (i / 8) as usize];
                assert_ne!(*byte & 1 << (i % 8) != 0, on, "block {block}");
                *byte ^= 1 << (i % 8);
            }
        }
        seal(&mut page);
        let bitmap = Bitmap::decode(&page, home, Generation::AtMost(u64::MAX), ctx).unwrap();
        entries.push(bitmap.summary());
        free += u64::from(bitmap.summary().free);
        blocks.push((home, page));
    }
    for (j, values) in (0..).zip(entries.chunks(1007)) {
        let mut page = [0; 4096];
        Summary::encode(j, values, 1, ctx, &mut page).unwrap();
        blocks.push((g.summary_start() + j, page));
    }
    let mut anchor = peek(image, g.start());
    anchor[120..128].copy_from_slice(&free.to_le_bytes());
    seal(&mut anchor);
    blocks.push((g.start(), anchor));
    store(image, &blocks)
}

/// What the orphan record of the file will say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    /// A truncate to size 0. [`record`] adds it once the file has blocks.
    Truncate,
    /// No name.
    Unlinked,
}

/// A group with the empty file 2, where every tree block has a bitmap block of its own.
fn planted(mode: Mode, work: Work, regions: u64, trees: u8) -> (Image, Context) {
    let (new, ctx) = clean(regions * BITS, mode, 0);
    let mut plant = match (work, trees) {
        (Work::Truncate, 0) => {
            let mut plant = orphanage(&ctx, 1, vec![], Plot::Leaf(0));
            plant.orphans = None;
            plant
        }
        (Work::Unlinked, 0) => orphanage(&ctx, 1, vec![2], Plot::Leaf(1)),
        // The record and the inode of the file are the last below their chains. The
        // other ones belong to a directory without a name.
        (_, level) => {
            let two = |items| Plot::Node(vec![chain(level - 1, items), chain(level - 1, 1)]);
            let mut plant = orphanage(&ctx, 2, vec![2, 3], two(1));
            plant.inode_plot = two(2);
            plant
        }
    };
    plant.step = BITS + 1;
    (plant.image(&new), ctx)
}

/// The leaves of a file with one block in each bitmap block from `first` on, `count` of
/// them, and `more` blocks next to the first ones.
fn spread(ctx: &Context, first: u64, count: u64, more: u64) -> Vec<Shape> {
    let all: Vec<Ext> = (0..count + more)
        .map(|n| {
            let k = first + n % count;
            // Behind the cursor, with holes in between. Some of them are written.
            (20 + 2 * n, spot(ctx, k, 200 + n / count), 1, n % 3 == 0)
        })
        .collect();
    all.chunks(9)
        .map(|c| Shape::Leaf(c[0].0, c.to_vec()))
        .collect()
}

/// Same-size truncates over 126 to 131 bitmap blocks in all: those of the data, one for
/// the mapping tree and one for the leaf of the orphan tree, which can also share one of
/// the others.
#[test]
fn a_truncate_counts_the_record_that_it_removes() {
    for mode in MODES {
        for shares in [false, true] {
            for total in 126..=131 {
                let (image, ctx) = planted(mode, Work::Truncate, 136, 0);
                let data = total - 1 - u64::from(!shares);
                let shape = stacked(spread(&ctx, 3, data, 20), 40);
                let top = ctx.group.end() - 1;
                let image = graft(&image, &ctx, 2, 0, &shape, top);
                let leaf = if shares { 40 } else { 2 };
                let image = record(&image, &ctx, spot(&ctx, leaf, 0));
                is_clean(&image, "the start");
                let what = format!("truncate over {total}, shared={shares}");
                let (pending, mut image, homes) = transaction(&image, &ctx, mode, &what, |l| {
                    l.b.learn(2);
                    l.open(2);
                    l.chunk(2, &FileOp::Truncate(0)).unwrap()
                });
                is_clean(&image, &what);
                // What fits goes at once, and nothing else does.
                assert_eq!(pending == 0, total <= 128, "{what}");
                if pending == 0 {
                    assert_eq!(homes as u64, total, "{what}");
                }
                let mut parts = 1;
                while !recovered(&image, &ctx).0.orphans.is_empty() {
                    let done;
                    (done, image, _) = transaction(&image, &ctx, mode, &what, |l| l.checked());
                    assert_ne!(done, Reclaimed::Idle);
                    is_clean(&image, &what);
                    parts += 1;
                }
                assert_eq!(parts, 1 + pending, "{what}");
                let state = state_of(&image, &ctx);
                assert_eq!((state.inodes[&2].blocks, state.used.len()), (0, 2));
            }
        }
    }
}

/// The last part of an inode also removes records from two trees. Their blocks lie in
/// bitmap blocks of their own, or in those of the data.
fn removals(mode: Mode, levels: [u8; 3]) {
    let mut most = 0;
    for trees in levels {
        // Bitmap blocks of the tree blocks that go with the two records. With those
        // of the data and one for the mapping tree they are 127, 128 and 129.
        let ends = if trees == 0 { 1 } else { 4 * u64::from(trees) };
        // The room for the last step on the mapping tree counts each block of its
        // path by itself and asks for one more, so a part can end a few blocks
        // before the limit.
        let path = if trees > 1 { 7 } else { 3 };
        let fits = 128 - 1 - path - ends - 1;
        for data in [fits, fits + 1, 126 - ends, 127 - ends, 128 - ends] {
            // Also with the first data in the blocks of the trees.
            for shares in [false, true] {
                if shares && data != 128 - ends {
                    continue;
                }
                let own = if trees == 0 {
                    3
                } else {
                    2 + 4 * u64::from(trees)
                };
                let (image, ctx) = planted(mode, Work::Unlinked, own + 136, trees);
                let file = if trees == 0 { 2 } else { 3 };
                let first = if shares { 1 } else { own };
                let mut leaves = spread(&ctx, first, data, 30);
                let shape = if trees > 1 {
                    // Four levels, of which one half goes before the other.
                    let more = leaves.split_off(leaves.len() / 2);
                    let halves = [leaves, more].map(|half| deeper(stacked(half, 40), 1));
                    Shape::Node(halves[0].key(), halves.to_vec())
                } else {
                    stacked(leaves, 40)
                };
                let top = ctx.group.end() - 1;
                let image = graft(&image, &ctx, file, 99 * BLOCK, &shape, top);
                let mut image = bits(&image, &ctx, &[]);
                is_clean(&image, "the start");
                let what = format!("removal, trees={trees}, data={data}, shared={shares}");
                let mut parts = 0;
                loop {
                    let ((), next, homes) = transaction(&image, &ctx, mode, &what, |l| {
                        let before = l.state();
                        let opens = &mut l.opens;
                        let done =
                            l.b.plan(|files, plan, _| files.reclaim_inode(plan, opens, file))
                                .unwrap();
                        crate::lab::moved_on(&before, &l.state(), done);
                    });
                    most = most.max(homes);
                    parts += 1;
                    image = next;
                    is_clean(&image, &what);
                    if !recovered(&image, &ctx).0.inodes.contains_key(&file) {
                        break;
                    }
                }
                assert!(parts <= 2, "{what}: {parts}");
                assert!(data > fits || parts == 1, "{what}: {parts}, {fits}");
            }
        }
    }
    println!("HOMES,most in a removal={most}");
    assert!(most > 120);
}

#[test]
fn a_removal_counts_the_trees_that_collapse_plain() {
    removals(PLAIN, [0, 1, 4]);
}

#[test]
fn a_removal_counts_the_trees_that_collapse_digests() {
    removals(DIGESTS, [0, 2, 5]);
}

#[test]
fn a_removal_counts_the_trees_that_collapse_data_check() {
    removals(DATA_CHECK, [0, 3, 7]);
}

/// The mapping of file 2 in its inode: two unwritten extents.
fn inline(image: &Image, ctx: &Context, items: [(u64, u64, u32); 2]) -> Image {
    let home = {
        let anchor = peek(image, ctx.group.start());
        u64::from_le_bytes(anchor[64..72].try_into().unwrap())
    };
    let mut page = peek(image, home);
    let record = page[64..64 + 15 * 256]
        .chunks_mut(256)
        .find(|r| r[..8] == 2u64.to_le_bytes())
        .unwrap();
    record[18] = 1;
    let blocks: u64 = items.iter().map(|i| u64::from(i.2)).sum();
    record[48..56].copy_from_slice(&blocks.to_le_bytes());
    record[122..124].copy_from_slice(&80u16.to_le_bytes());
    for (i, (logical, physical, blocks)) in items.into_iter().enumerate() {
        let item = &mut record[136 + 40 * i..176 + 40 * i];
        item[..8].copy_from_slice(&logical.to_le_bytes());
        item[8..16].copy_from_slice(&physical.to_le_bytes());
        item[16..20].copy_from_slice(&blocks.to_le_bytes());
        item[20] = 2;
        item[24..32].copy_from_slice(&1u64.to_le_bytes());
    }
    let crc = record_crc((&*record).try_into().unwrap());
    record[252..].copy_from_slice(&crc.to_le_bytes());
    seal(&mut page);
    let image = store(image, &[(home, page)]);
    let ranges = items.map(|i| (i.1, u64::from(i.2), true));
    bits(&image, ctx, &ranges)
}

/// Two extents of 64 whole bitmap blocks each, and the only leaf of the orphan tree in
/// the 129th.
#[test]
fn two_huge_extents_and_the_leaf_of_the_record() {
    for mode in MODES {
        let each = 64 * BITS as u32;
        assert_eq!(each, 2_062_336);
        // The controls: the leaf in a bitmap block of the data, which leaves out one
        // block for it, and one bitmap block of data less.
        for (what, second, leaf, total) in [
            ("two huge extents", each, 2, 129),
            ("and the leaf in the same place", each - 100, 130, 128),
            ("and one bitmap block less", each - BITS as u32, 2, 128),
        ] {
            let (image, ctx) = planted(mode, Work::Truncate, 134, 0);
            let start = |k: u64| ctx.group.start() + BITS * k;
            let first = (20, start(3), each);
            let next = (9_000_000, start(67), second);
            let image = inline(&image, &ctx, [first, next]);
            let mut image = record(&image, &ctx, start(leaf + 1) - 50);
            is_clean(&image, what);
            let mut parts = 0;
            loop {
                let homes;
                ((), image, homes) = transaction(&image, &ctx, mode, what, |l| {
                    if parts == 0 {
                        // The call that names the size it has.
                        l.b.plan(|files, plan, open| {
                            let file = open.entry(2).or_insert_with(|| {
                                astrafs_core::format2::query::OpenFile::new(crate::bench::id(2))
                            });
                            crate::bench::step(files, plan, file, &FileOp::Truncate(0), 5)
                        })
                        .unwrap();
                    } else {
                        l.reclaim().unwrap();
                    }
                });
                parts += 1;
                is_clean(&image, what);
                let anchor = peek(&image, ctx.group.start());
                if anchor[80..88] == [0; 8] {
                    break;
                }
                assert!(homes > 100, "{what}: a part does as much as it can");
            }
            assert_eq!(parts, if total > 128 { 2 } else { 1 }, "{what}");
            let state = state_of(&image, &ctx);
            assert_eq!((state.inodes[&2].blocks, state.used.len()), (0, 2));
        }
    }
}

/// Work whose end no longer fits, cut off at every barrier. Each image goes on to the
/// same end.
fn divided(mode: Mode, seed: u64) {
    let mut total = Coverage::default();
    let mut recoveries = 0;
    for work in [Work::Truncate, Work::Unlinked] {
        let (image, ctx) = planted(mode, work, 136, 0);
        let shape = stacked(spread(&ctx, 3, 127, 20), 40);
        let size = if work == Work::Truncate {
            0
        } else {
            99 * BLOCK
        };
        let top = ctx.group.end() - 1;
        let image = graft(&image, &ctx, 2, size, &shape, top);
        let image = match work {
            Work::Truncate => record(&image, &ctx, spot(&ctx, 2, 0)),
            Work::Unlinked => bits(&image, &ctx, &[]),
        };
        let mut device = Recorder::new(Simulator::reopen(image.clone()));
        let (steps, states) = lab_on(&mut device, &ctx, mode, |l| {
            l.b.w.sheets = Sheets::new(250, 256);
            let mut steps = Vec::new();
            let mut states = vec![l.state()];
            // The recovery of the start is no part of this.
            l.b.w.device.log.clear();
            while !states.last().unwrap().orphans.is_empty() {
                let from = l.b.w.device.log.len();
                l.checked();
                steps.push((Kind::Commit(states.len()), from..l.b.w.device.log.len()));
                states.push(l.state());
            }
            let from = l.b.w.device.log.len();
            l.b.w.checkpoint();
            steps.push((Kind::Checkpoint, from..l.b.w.device.log.len()));
            (steps, states)
        });
        assert_eq!(states.len(), 3, "two transactions");
        let (start, _) = recover(&image, &ctx, mode);
        let history = History {
            start,
            log: device.log,
            steps,
            finished: device.sim.into_durable(),
        };
        let last = states.last().unwrap();
        let mut seen = [0; 3];
        // Whole blocks, and random sectors of all of them. Every seventh one goes
        // through a recovery.
        let reach = Reach {
            limit: 64,
            random: 32,
            tears: false,
            masks: 16,
        };
        let mut n = 0;
        let coverage = survivors_in(&history, 0, &reach, seed, |survivor| {
            n += 1;
            if n % 7 != 0 && seen[survivor.expect] != 0 {
                return;
            }
            let (state, image) = recovered(&survivor.image, &ctx);
            assert!(state == states[survivor.expect], "{}", survivor.label);
            seen[survivor.expect] += 1;
            if seen[survivor.expect] < 3 {
                let (end, image) = lab(&image, &ctx, mode, |l| {
                    l.finish_checked();
                    l.state()
                });
                assert!(end == *last);
                survives(&image, &ctx, &end);
            }
        });
        assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
        total.barriers += coverage.barriers;
        total.exhaustive += coverage.exhaustive;
        total.whole += coverage.whole;
        total.torn += coverage.torn;
        total.sampled += coverage.sampled;
        recoveries += seen.iter().sum::<usize>();
    }
    println!("HOMES,crash,{mode:?},seed={seed:#x},{total:?},recoveries={recoveries}");
}

#[test]
fn a_divided_end_survives_power_losses_plain() {
    divided(PLAIN, 0x5f05);
}

#[test]
fn a_divided_end_survives_power_losses_digests() {
    divided(DIGESTS, 0x5f06);
}

#[test]
fn a_divided_end_survives_power_losses_data_check() {
    divided(DATA_CHECK, 0x5f07);
}

/// A group that cannot reach the limit reads nothing for it, and a larger one a few
/// blocks.
#[test]
fn the_price_of_the_count() {
    for regions in [2, 127, 136] {
        let (image, ctx) = clean(regions * BITS, PLAIN, 1);
        let mut rng = Rng(7);
        lab(&image, &ctx, PLAIN, |l| {
            l.b.learn(2);
            l.open(2);
            l.run(2, &FileOp::Write(0, bytes(&mut rng, 9_000)));
            l.name(&Op::Create(1, b"other".to_vec())).unwrap();
            l.name(&unlink("file0")).unwrap();
            l.close(2);
            l.b.w.checkpoint();
            assert!(matches!(
                l.reclaim(),
                Ok(Reclaimed::Removed { inode: 2, .. })
            ));
            println!(
                "HOMES,price,bitmap blocks={},reads={:?},images={}",
                ctx.group.bitmap_blocks(),
                l.b.w.last.walks,
                l.b.last.images
            );
        });
    }
}
