// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The stack of a commit whose inode leaf has mapping items in its records.
//!
//! The other commits of [`crate::stacks`] have inode leaves without any, or keep the items
//! in a leaf of a mapping tree. Here one leaf holds a regular file with two written extents
//! and a long symlink with one, all of this transaction, and a short symlink whose target
//! is in the record. So the commit runs the decoder of inline items.
//!
//! [`inspect`] looks at what was committed, after the measured call and on another stack.
//! It refuses the same file with an empty fork or with a tree of its own.

use crate::{
    desk::{FILE, Sheets, data, file_leaf, metadata, root_leaf},
    fixture::{Bytes, content},
    forest::MODES,
    rig::{Heap, Memory},
    stack,
    stacks::{Flat, flat},
};
use astrafs_core::{
    BLOCK_SIZE,
    format2::{
        Context,
        alloc::{Allocator, Need, Plan, PlanError, Purpose},
        anchor::Anchor,
        envelope::{Envelope, Expect, Generation, Magic, MagicRule, Owner, Position},
        inode::{FORK, InodeLeaf, InodeRecord, fork, mode},
        journal::{
            recover::recover,
            writer::{Commit, CommitOrder, GroupWriter, Invalid, WriteError},
        },
        mapping::{Binding, InlineItems, Item, ItemSpec, State},
        mkfs::Integrity,
        view::View,
    },
};

/// A long and a short symlink beside the file.
const LONG: u64 = FILE + 1;
const SHORT: u64 = FILE + 2;
const TARGET: [u8; 200] = [b'x'; 200];
const NEAR: &[u8] = b"near";

/// Where the file keeps its mapping. Only the first is measured. The others have no inline
/// item at all: the target of their long symlink is short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Inline,
    Empty,
    Tree,
}

const CASES: [(Integrity, CommitOrder); 3] = [
    (MODES[0], CommitOrder::TwoFlush),
    (MODES[1], CommitOrder::TwoFlush),
    (MODES[2], CommitOrder::DataCheck),
];

/// What the plan was made of.
struct Made {
    leaf: u64,
    /// Inode, logical block of its item, the item, and its blocks in order.
    items: Vec<(u64, Item, Vec<Bytes>)>,
}

impl Made {
    /// The new data by address, as a commit takes it.
    fn data(&self) -> Vec<(u64, &astrafs_core::Block)> {
        let blocks = |(_, item, all): &'_ (u64, Item, Vec<Bytes>)| {
            (item.physical..).take(all.len()).collect::<Vec<_>>()
        };
        let mut data: Vec<_> = self
            .items
            .iter()
            .flat_map(|i| blocks(i).into_iter().zip(i.2.iter().map(|b| &**b)))
            .collect();
        data.sort_by_key(|(block, _)| *block);
        data
    }
}

/// The digests that the format asks for, or none.
fn digests(ctx: &Context, inode: u64, generation: u64, item: &Item, all: &[Bytes]) -> Vec<u64> {
    if !ctx.features.integrity() {
        return Vec::new();
    }
    let one = |(j, bytes): (u32, &Bytes)| {
        let binding = Binding::for_item(ctx, inode, generation, item, j).unwrap();
        binding.digest(bytes)
    };
    (0..).zip(all).map(one).collect()
}

/// Three files in the root inode leaf, with real data.
fn fill(
    device: &mut Flat,
    writer: &crate::desk::Writer<'_>,
    ledger: &mut Allocator<'_>,
    ctx: &Context,
    plan: &mut Plan<'_, Heap>,
    shape: Shape,
) -> Result<Made, PlanError<()>> {
    let sequence = plan.sequence();
    let (anchor, claim, page) = root_leaf(&mut View::new(device, writer)).ok().unwrap();
    let mut items = Vec::new();
    let goal = ctx.group.data_start() + 200;
    // Two runs of two blocks with digests fill the 112 bytes of a fork.
    let wanted: &[(u64, u64, u32)] = match shape {
        Shape::Inline => &[(FILE, 0, 2), (FILE, 9, 2), (LONG, 0, 1)],
        Shape::Empty => &[],
        Shape::Tree => &[(FILE, 0, 2), (FILE, 9, 2)],
    };
    for (i, (inode, logical, blocks)) in (0..).zip(wanted) {
        let request = data(goal + 10 * i, *blocks, *blocks);
        let run = ledger.allocate(device, writer, plan, &request)?;
        let item = Item {
            logical: *logical,
            physical: run.start(),
            blocks: run.blocks(),
            state: State::Written,
            allocation_generation: sequence,
            data_generation: sequence,
        };
        let all = (0..u64::from(*blocks)).map(|j| {
            let mut bytes = content(inode * 1_000 + logical + j);
            if *inode == LONG {
                let page = std::sync::Arc::make_mut(&mut bytes);
                page.fill(0);
                page[..TARGET.len()].copy_from_slice(&TARGET);
            }
            bytes
        });
        items.push((*inode, item, all.collect::<Vec<_>>()));
    }
    let record = |number, kind, size| InodeRecord {
        number,
        generation: sequence,
        mode: kind,
        links: 1,
        size,
        ..InodeRecord::default()
    };
    let inline = |mut record: InodeRecord| {
        let own = items.iter().filter(|i| i.0 == record.number);
        let own: Vec<_> = own
            .map(|(n, item, all)| (*item, digests(ctx, *n, sequence, item, all)))
            .collect();
        let specs: Vec<_> = own
            .iter()
            .map(|(item, digests)| ItemSpec {
                item: *item,
                digests,
            })
            .collect();
        let used = InlineItems::pack(&specs, ctx.features.integrity(), &mut record.fork);
        record.data_format = fork::EXTENTS;
        record.data_bytes = used.unwrap() as u16;
        record.blocks = own.iter().map(|(item, _)| u64::from(item.blocks)).sum();
        record
    };
    let mut file = record(FILE, mode::S_IFREG | 0o600, 11 * BLOCK_SIZE as u64);
    match shape {
        Shape::Inline => file = inline(file),
        Shape::Empty => {}
        Shape::Tree => {
            let request = metadata(claim.address() + 1, Purpose::TreeGrowth);
            let leaf = ledger.allocate(device, writer, plan, &request)?.start();
            let own = items.iter().filter(|i| i.0 == FILE);
            let own: Vec<_> = own
                .map(|(n, item, all)| (*item, digests(ctx, *n, sequence, item, all)))
                .collect();
            let page = file_leaf(ctx, leaf, sequence, sequence, &own);
            ledger.put_new(writer, plan, leaf, &page)?;
            file.data_format = fork::TREE;
            file.data_bytes = 16;
            file.blocks = 5;
            file.fork[..8].copy_from_slice(&leaf.to_le_bytes());
        }
    }
    let near = |number| {
        let mut link = record(number, mode::S_IFLNK | 0o777, NEAR.len() as u64);
        link.data_format = fork::INLINE;
        link.data_bytes = NEAR.len() as u16;
        link.fork[..NEAR.len()].copy_from_slice(NEAR);
        link
    };
    let long = if shape == Shape::Inline {
        inline(record(LONG, mode::S_IFLNK | 0o777, TARGET.len() as u64))
    } else {
        near(LONG)
    };
    let short = near(SHORT);

    let expect = expect(claim.address(), Generation::AtMost(sequence));
    let root = InodeLeaf::decode(&page, &expect, ctx).unwrap();
    let root = root.record(0).unwrap();
    let envelope = Envelope {
        generation: sequence,
        ..*claim.envelope()
    };
    let mut out = [0; BLOCK_SIZE];
    InodeLeaf::encode(
        &envelope,
        &[root, file, long, short],
        &expect,
        ctx,
        &mut out,
    )
    .unwrap();
    ledger.put(writer, plan, &claim, &out)?;
    let anchor = Anchor {
        next_inode: SHORT + 1,
        inodes: 4,
        ..anchor
    };
    ledger.set_anchor(writer, plan, &anchor)?;
    let leaf = claim.address();
    Ok(Made { leaf, items })
}

fn expect(address: u64, generation: Generation) -> Expect {
    Expect {
        magic: MagicRule::Exactly(Magic::Inode, 0),
        address,
        owner: Owner::Group,
        generation,
        position: Position::Root,
    }
}

/// An inode, the format of its fork, and the logical block and length of each item.
type Wanted<'a> = (u64, u8, &'a [(u64, u32)]);

/// What a commit has to have done with the leaf of `made`: an image of this very
/// transaction, whose records have the items, and the data that they name.
fn inspect(
    device: &Flat,
    page: Option<&astrafs_core::Block>,
    ctx: &Context,
    made: &Made,
    done: &Commit,
) -> Result<(), String> {
    let page = page.ok_or("the leaf is no image of the ring")?;
    let expect = expect(made.leaf, Generation::Exactly(done.sequence));
    let leaf = InodeLeaf::decode(page, &expect, ctx).map_err(|e| format!("{e:?}"))?;
    let want: [Wanted<'_>; 4] = [
        (1, fork::EMPTY, &[]),
        (FILE, fork::EXTENTS, &[(0, 2), (9, 2)]),
        (LONG, fork::EXTENTS, &[(0, 1)]),
        (SHORT, fork::INLINE, &[]),
    ];
    if leaf.len() != want.len() {
        return Err(format!("{} records", leaf.len()));
    }
    for (i, (number, format, items)) in want.into_iter().enumerate() {
        let record = leaf.record(i).unwrap();
        if (record.number, record.data_format) != (number, format) {
            let (n, f) = (record.number, record.data_format);
            return Err(format!("inode {n} has a fork of format {f}"));
        }
        let Some(stored) = leaf.inline_items(i, ctx) else {
            if format == fork::EXTENTS {
                return Err(format!("inode {number} has no items"));
            }
            continue;
        };
        let own: Vec<_> = made.items.iter().filter(|m| m.0 == number).collect();
        if (stored.len(), own.len()) != (items.len(), items.len()) {
            return Err(format!("inode {number} has {} items", stored.len()));
        }
        // The fields as they are in the bytes, not through the decoder under test.
        let integrity = ctx.features.integrity();
        let mut at = 0;
        for ((_, item, all), (logical, blocks)) in own.into_iter().zip(items) {
            let field = |i| u64::from_le_bytes(*record.fork[at + i..].first_chunk().unwrap());
            let sums = digests(ctx, number, record.generation, item, all);
            let good = field(0) == *logical
                && field(8) == item.physical
                && field(16) == u64::from(*blocks) | u64::from(State::Written.byte()) << 32
                && field(24) == done.sequence
                && field(32) == done.sequence
                && sums
                    .iter()
                    .enumerate()
                    .all(|(j, d)| field(40 + 8 * j) == *d);
            if !good {
                return Err(format!("inode {number}, item at {logical} differs"));
            }
            assert_eq!(sums.len(), if integrity { all.len() } else { 0 });
            at += 40 + 8 * sums.len();
            for (block, bytes) in (item.physical..).zip(all) {
                if device.block(block) != &**bytes {
                    return Err(format!("block {block} has other data"));
                }
            }
        }
        if at != usize::from(record.data_bytes) || at > FORK {
            return Err(format!("inode {number} uses {} bytes", record.data_bytes));
        }
    }
    Ok(())
}

/// Commit one plan of `shape`, then look at the pin, the traffic, the device and what a
/// recovery finds in the bytes. If `measured`, the commit alone is on the thread of
/// [`stack::on_thread`].
fn run(
    (integrity, order): (Integrity, CommitOrder),
    shape: Shape,
    measured: bool,
) -> Result<(), String> {
    flat(integrity, |device, writer, ledger, ctx| {
        let mut sheets = Sheets::new(8, 1);
        let need = Need::images(8)
            .with(Purpose::Ordinary, 5)
            .with(Purpose::TreeGrowth, 1);
        let mut plan = ledger
            .begin(device, writer, sheets.storage(), &need)
            .unwrap();
        let made = fill(device, writer, ledger, ctx, &mut plan, shape).unwrap();
        // The leaf, the anchor, the bitmap block of what is allocated, and the tree.
        let images = match shape {
            Shape::Inline => 3,
            Shape::Empty => 2,
            Shape::Tree => 4,
        };
        assert_eq!(plan.images(), images);
        assert!(writer.pinned(made.leaf).is_none());
        let data = made.data();
        let mut done = None;
        if measured {
            stack::on_thread(|| {
                let commit = ledger.commit(device, writer, &mut plan, &data, order);
                done = Some(commit.unwrap());
            });
        } else {
            let commit = ledger.commit(device, writer, &mut plan, &data, order);
            done = Some(commit.unwrap());
        }
        // An idle child, which measures the thread alone.
        let Some(done) = done else { return Ok(()) };
        // Data takes a flush of its own, unless the descriptor checks it.
        let two = order == CommitOrder::TwoFlush && !data.is_empty();
        let flushes = 1 + u64::from(two);
        let writes = (data.len() + 1 + images) as u64;
        assert_eq!(
            (done.traffic.writes, done.traffic.flushes),
            (writes, flushes)
        );
        inspect(device, writer.pinned(made.leaf), ctx, &made, &done)?;
        // From the bytes alone, by a new writer.
        let mut memory = Memory::new(ctx);
        let recovery = recover(device, ctx, &mut memory.storage()).unwrap();
        assert_eq!(recovery.classification.newest, done.sequence);
        let (storage, held) = memory.split();
        let again = GroupWriter::new(recovery.admission, storage, held);
        let home = again.pinned(made.leaf).copied();
        let home = home.unwrap_or_else(|| *device.block(made.leaf));
        inspect(device, Some(&home), ctx, &made, &done)
    })
}

/// The ceiling of this path alone, in a release build. It measured 1,971 bytes with Rust 1.97
/// and 1,827 with 1.101, in each of [`CASES`], and 9,792 and 9,693 before AFS-KCORE1b. With
/// 1.97 that is more than the 1,880 bytes of the other commits, which stay as they are: the
/// check of the inline items is a longer chain. AFS-KCORE1b asks for less than 2,048.
const INLINE: usize = 2_040;
const _: () = assert!(INLINE < 2_048);

#[test]
fn stack_use_of_a_commit_with_inline_extents() {
    stack::assert_within(stack::measure("inline::inline_commit_child"), INLINE);
}

#[test]
fn inline_commit_child() {
    if !stack::is_child() {
        return;
    }
    for case in CASES {
        run(case, Shape::Inline, true).unwrap();
    }
}

/// The same check of the result fails for a file without items, or with a tree of its own.
/// Both commits succeed, so a measurement of them would show nothing.
#[test]
fn another_fixture_is_no_measurement() {
    for case in CASES {
        let of = |shape| run(case, shape, false);
        assert_eq!(of(Shape::Inline), Ok(()));
        let other = |format| Err(format!("inode {FILE} has a fork of format {format}"));
        assert_eq!(of(Shape::Empty), other(fork::EMPTY));
        assert_eq!(of(Shape::Tree), other(fork::TREE));
    }
}

/// The items are checked against the new data: one changed bit in any of the five blocks
/// is a refusal, if the format has digests, and so is a block that no item names.
#[test]
fn the_items_are_checked_against_the_data() {
    for (integrity, order) in CASES {
        for bad in 0..5 {
            flat(integrity, |device, writer, ledger, ctx| {
                let mut sheets = Sheets::new(8, 1);
                let need = Need::images(8).with(Purpose::Ordinary, 5);
                let mut plan = ledger
                    .begin(device, writer, sheets.storage(), &need)
                    .unwrap();
                let made = fill(device, writer, ledger, ctx, &mut plan, Shape::Inline).unwrap();
                let mut data = made.data();
                let mut page = *data[bad].1;
                page[4_000] ^= 1;
                let good = std::mem::replace(&mut data[bad].1, &page);
                let done = ledger.commit(device, writer, &mut plan, &data, order);
                if ctx.features.integrity() {
                    let refused = matches!(
                        done,
                        Err(PlanError::Write(WriteError::Invalid(Invalid::Codec(_))))
                    );
                    assert!(refused, "{done:?}");
                    assert!(writer.pinned(made.leaf).is_none());
                    // The same plan with the right data.
                    data[bad].1 = good;
                    ledger
                        .commit(device, writer, &mut plan, &data, order)
                        .unwrap();
                } else {
                    // Nothing in this format could tell.
                    done.unwrap();
                }
            });
        }
    }
}
