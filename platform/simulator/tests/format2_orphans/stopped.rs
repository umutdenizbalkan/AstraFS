// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a caller can still learn about the free space after a group has stopped (D1 of
//! AFS-META2c-FIX3). A metadata error ends the writes and leaves the other blocks
//! readable. A device failure ends every read through the writer, and with it the
//! anchor, without which there is no answer. The other side is the raw bitmap.

use crate::{
    bench::{MODES, Mode},
    counts::damaged,
    lab::{Lab, lab, lab_on, unlink},
    model::FileOp,
    rig::mutations,
    world::Op,
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::PlanError,
        error::Field,
        journal::writer::CommitOrder,
        mkfs::{Integrity, MkfsConfig, format},
        view::ViewError,
    },
};
use astrafs_simulator::{Image, SimError, Simulator};
use std::cell::{Cell, RefCell};

const BITS: u64 = 32_224;
/// Bitmap blocks of each group.
const HOMES: u64 = 4;

/// The device below both groups, and what it refuses.
struct Media {
    sim: RefCell<Simulator>,
    refuses: Cell<Refuses>,
    /// All of the device has failed, for each group that shares it.
    failed: Cell<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refuses {
    Nothing,
    Write,
    Flush,
    Read(u64),
}

struct Port<'a>(&'a Media);

impl Port<'_> {
    fn check(&self, what: Refuses) -> Result<(), SimError> {
        if self.0.failed.get() || self.0.refuses.get() == what {
            return Err(SimError::InjectedIo);
        }
        Ok(())
    }
}

impl ReadBlocks for Port<'_> {
    type Error = SimError;

    fn requires_reopen(&self) -> bool {
        self.0.failed.get()
    }
    fn capacity(&mut self) -> Result<u64, SimError> {
        self.0.sim.borrow_mut().capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), SimError> {
        self.check(Refuses::Read(block))?;
        self.0.sim.borrow_mut().read(block, out)
    }
}

impl BlockDevice for Port<'_> {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), SimError> {
        self.check(Refuses::Write)?;
        self.0.sim.borrow_mut().write(block, data)
    }
    fn flush(&mut self) -> Result<(), SimError> {
        self.check(Refuses::Flush)?;
        self.0.sim.borrow_mut().flush()
    }
}

type L<'x, 'b, 'w, 'a, 'l, 'o, 'm> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Port<'m>>;
type Failed = PlanError<SimError>;

/// Two groups. In the first one, file 2 has a wrong count, which only a use of the file
/// meets. No bit of the bitmap depends on it.
fn base(mode: Mode) -> (Image, [Context; 2]) {
    let integrity = match mode.order {
        CommitOrder::DataCheck => Integrity::Experimental { data_check: true },
        CommitOrder::TwoFlush => mode.integrity,
    };
    let config = MkfsConfig {
        blocks: 2 + 2 * ((HOMES - 1) * BITS + 9_000),
        groups: 2,
        journal: 512,
        volume_id: [7; 16],
        hash_key: [9; 16],
        label: [0; 64],
        integrity,
        uid: 0,
        gid: 0,
        time: Default::default(),
    };
    let mut sim = Simulator::new(config.blocks).unwrap();
    let decoded = format(&mut sim, &config).unwrap();
    let contexts = [1, 2].map(|g| Context::new(&decoded, g).unwrap());
    let ((), image) = lab(&sim.into_durable(), &contexts[0], mode, |l| {
        l.make("file");
        l.open(2);
        l.run(2, &FileOp::Write(0, vec![1; 30_000]));
        l.b.w.checkpoint();
    });
    assert_eq!(contexts[0].group.bitmap_blocks(), HOMES);
    (damaged(&image, &contexts[0], 2, 1), contexts)
}

/// A committed block as a recovery would see it, past everything that the device
/// refuses.
fn raw(l: &L<'_, '_, '_, '_, '_, '_, '_>, home: u64) -> Block {
    l.b.w.writer.pinned(home).copied().unwrap_or_else(|| {
        let mut page = [0; 4096];
        let sim = &l.b.w.device.0.sim;
        sim.borrow_mut().read(home, &mut page).unwrap();
        page
    })
}

/// Clear bits of the committed bitmap, and what the reserve leaves of them.
fn right(l: &L<'_, '_, '_, '_, '_, '_, '_>) -> (u64, u64) {
    let g = l.b.w.ctx.group;
    let homes = g.bitmap_start()..g.bitmap_start() + g.bitmap_blocks();
    let free = homes
        .flat_map(|home| raw(l, home)[64..64 + 4028].to_vec())
        .map(|b| u64::from(b.count_zeros()))
        .sum();
    let anchor = raw(l, g.start());
    let reserve = u64::from_le_bytes(anchor[128..136].try_into().unwrap());
    assert!(reserve > 0);
    (free, free - reserve)
}

fn known(l: &L<'_, '_, '_, '_, '_, '_, '_>) -> Option<u64> {
    l.b.w.ledger.known_free(l.b.w.writer)
}

fn ask(l: &mut L<'_, '_, '_, '_, '_, '_, '_>) -> Result<u64, Failed> {
    l.b.w.ledger.free_blocks(l.b.w.device, l.b.w.writer)
}

/// What a frontend does for `statfs`: the known count or a new one in portions, then the
/// reserve of the anchor. Also returns the portions.
fn statfs(l: &mut L<'_, '_, '_, '_, '_, '_, '_>) -> (Result<(u64, u64), Failed>, usize) {
    let mut portions = 0;
    let free = loop {
        if let Some(free) = known(l) {
            break free;
        }
        portions += 1;
        assert!(portions <= HOMES as usize, "no end");
        match ask(l) {
            Ok(free) => break free,
            Err(PlanError::Budget { .. }) => assert_eq!(known(l), None, "a part"),
            Err(error) => return (Err(error), portions),
        }
    };
    let mut page = [0; 4096];
    let anchor = l.b.w.view().anchor(&mut page);
    let answer = anchor.map(|a| (free, free.saturating_sub(a.reserve_blocks)));
    (answer.map_err(PlanError::View), portions)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Counted {
    Nothing,
    Part,
    Whole,
}
const COUNTS: [Counted; 3] = [Counted::Nothing, Counted::Part, Counted::Whole];

/// Count one bitmap block for each call, so that a part is a part in every run.
fn prepare(l: &mut L<'_, '_, '_, '_, '_, '_, '_>, counted: Counted, pinned: bool) {
    l.try_open(2).unwrap();
    if pinned {
        l.name(&Op::Create(1, b"pins".to_vec())).unwrap();
        assert!(l.b.w.writer.pinned(l.b.w.ctx.group.start()).is_some());
    }
    l.b.w.ledger.set_budget(1);
    match counted {
        Counted::Nothing => {}
        Counted::Part => assert!(matches!(ask(l), Err(PlanError::Budget { .. }))),
        Counted::Whole => assert!(statfs(l).0.is_ok()),
    }
    assert_eq!(known(l).is_some(), counted == Counted::Whole);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Nothing,
    /// A read of file 2 meets its wrong count.
    Metadata,
    /// A write or a flush of a commit fails.
    Write,
    Flush,
    /// The device is shared, and it has failed for another group.
    Device,
}

fn stop(l: &mut L<'_, '_, '_, '_, '_, '_, '_>, how: Stop) {
    let media = l.b.w.device.0;
    match how {
        Stop::Nothing => {}
        Stop::Metadata => assert!(l.read(2, 0, 0, 9).is_err()),
        Stop::Write | Stop::Flush => {
            let what = if how == Stop::Write {
                Refuses::Write
            } else {
                Refuses::Flush
            };
            media.refuses.set(what);
            assert!(l.name(&Op::Create(1, b"lost".to_vec())).is_err());
            // The device is well again. That brings nothing back.
            media.refuses.set(Refuses::Nothing);
        }
        Stop::Device => media.failed.set(true),
    }
    let stops = !matches!(how, Stop::Nothing | Stop::Device);
    assert_eq!(l.b.w.writer.is_stopped(), stops);
}

fn changes(l: &L<'_, '_, '_, '_, '_, '_, '_>) -> usize {
    let sim = l.b.w.device.0.sim.borrow();
    mutations(sim.trace())
}

/// Use both groups of the volume on one device. `f` gets the first one. Then the second
/// one takes a change and has the right number, unless the whole device has failed.
fn both(
    image: &Image,
    [first, second]: &[Context; 2],
    mode: Mode,
    f: impl FnOnce(&mut L<'_, '_, '_, '_, '_, '_, '_>),
) {
    let media = Media {
        sim: RefCell::new(Simulator::reopen(image.clone())),
        refuses: Cell::new(Refuses::Nothing),
        failed: Cell::new(false),
    };
    lab_on(&mut Port(&media), second, mode, |other| {
        lab_on(&mut Port(&media), first, mode, f);
        let was = right(other);
        assert!(!other.b.w.writer.is_stopped());
        let mut view = other.b.w.view();
        let anchor = view.anchor(&mut [0; 4096]);
        if media.failed.get() {
            assert_eq!(anchor.err(), Some(ViewError::Stopped));
            assert_eq!(statfs(other).0.err(), Some(ViewError::Stopped.into()));
            return;
        }
        assert_eq!(statfs(other).0, Ok(was));
        group_two(other, "new");
        let now = right(other);
        assert!(now.0 < was.0);
        assert_eq!(statfs(other), (Ok(now), 0));
        other.b.w.checkpoint();
    });
}

/// A new file in the second group. The usual helper names the first one.
fn group_two(l: &mut L<'_, '_, '_, '_, '_, '_, '_>, name: &str) {
    let op = Op::Create(1, name.into());
    let made = l.b.plan(|files, plan, _| {
        let mut names = crate::lab::names(files, &|_| false);
        Ok(crate::world::apply_in(2, &mut names, plan, &op, 5)?)
    });
    made.unwrap();
}

/// The whole table of a group that has stopped: how it did, how far the count was, and
/// where the anchor is.
#[test]
fn only_a_readable_group_has_an_answer() {
    for mode in MODES {
        let (image, contexts) = base(mode);
        for how in [
            Stop::Nothing,
            Stop::Metadata,
            Stop::Write,
            Stop::Flush,
            Stop::Device,
        ] {
            for counted in COUNTS {
                for pinned in [false, true] {
                    let what = format!("{mode:?},{how:?},{counted:?},pinned={pinned}");
                    both(&image, &contexts, mode, |l| {
                        prepare(l, counted, pinned);
                        let expected = right(l);
                        stop(l, how);
                        let before = changes(l);
                        assert_eq!(right(l), expected, "{what}: committed");
                        let had = known(l);
                        let whole = (counted == Counted::Whole).then_some(expected.0);
                        assert_eq!(had, whole, "{what}");
                        let (answer, portions) = statfs(l);
                        println!("STOPPED,{what},{answer:?},portions={portions}");
                        let readable = matches!(how, Stop::Nothing | Stop::Metadata);
                        if readable {
                            assert_eq!(answer, Ok(expected), "{what}");
                            let left = [4, 3, 0][counted as usize];
                            assert_eq!(portions, left, "{what}");
                        } else {
                            // A whole count is still known, but the anchor is not.
                            let ended = ViewError::Stopped.into();
                            assert_eq!(answer, Err(ended), "{what}");
                            assert_eq!(known(l), whole, "{what}");
                        }
                        assert_eq!(statfs(l).0, answer, "{what}: again");
                        // The answer starts no write, and none is possible after it.
                        assert_eq!(changes(l), before, "{what}");
                        let later = l.name(&unlink("file"));
                        assert_eq!(later.is_ok(), how == Stop::Nothing, "{what}");
                        if how != Stop::Nothing {
                            assert_eq!(changes(l), before, "{what}");
                        }
                    });
                }
            }
        }
    }
}

/// Damage that the question itself meets. It gets no number, and the group stops there.
/// What the count or the pins already have needs no block.
#[test]
fn damage_below_the_question() {
    for mode in MODES {
        let (image, contexts) = base(mode);
        let group = contexts[0].group;
        for (place, home, field) in [
            ("bitmap", group.bitmap_start() + 2, Field::Checksum),
            ("anchor", group.start(), Field::Checksum),
        ] {
            for how in [Stop::Nothing, Stop::Metadata] {
                for counted in COUNTS {
                    for pinned in [false, true] {
                        let what = format!("{mode:?},{place},{how:?},{counted:?},{pinned}");
                        both(&image, &contexts, mode, |l| {
                            prepare(l, counted, pinned);
                            let expected = right(l);
                            stop(l, how);
                            let sim = &l.b.w.device.0.sim;
                            let mut page = [0; 4096];
                            sim.borrow_mut().read(home, &mut page).unwrap();
                            page[100] ^= 1;
                            sim.borrow_mut().write(home, &page).unwrap();
                            let before = changes(l);
                            let (answer, _) = statfs(l);
                            println!("STOPPED,{what},{answer:?}");
                            let fine = if place == "bitmap" {
                                counted == Counted::Whole
                            } else {
                                pinned
                            };
                            if fine {
                                assert_eq!(answer, Ok(expected), "{what}");
                            } else {
                                let Err(PlanError::View(ViewError::Structure(error))) = answer
                                else {
                                    panic!("{what}: {answer:?}")
                                };
                                assert_eq!(error.field, field, "{what}");
                                assert!(l.b.w.writer.is_stopped(), "{what}");
                                assert_eq!(statfs(l).0, answer, "{what}: again");
                            }
                            let stopped = !fine || how == Stop::Metadata;
                            assert_eq!(l.b.w.writer.is_stopped(), stopped, "{what}");
                            assert_eq!(changes(l), before, "{what}");
                        });
                    }
                }
            }
        }
    }
}

/// One failed read of the bitmap or the anchor. It decides nothing here, and the next
/// question has the number, also in a group that takes no write.
#[test]
fn a_failed_read_can_be_repeated() {
    for mode in MODES {
        let (image, contexts) = base(mode);
        let group = contexts[0].group;
        for (place, home) in [
            ("bitmap", group.bitmap_start() + 2),
            ("anchor", group.start()),
        ] {
            for how in [Stop::Nothing, Stop::Metadata] {
                for counted in COUNTS {
                    let what = format!("{mode:?},{place},{how:?},{counted:?}");
                    both(&image, &contexts, mode, |l| {
                        prepare(l, counted, false);
                        let expected = right(l);
                        stop(l, how);
                        let before = changes(l);
                        l.b.w.device.0.refuses.set(Refuses::Read(home));
                        let (answer, _) = statfs(l);
                        println!("STOPPED,{what},failed read,{answer:?}");
                        if place == "bitmap" && counted == Counted::Whole {
                            assert_eq!(answer, Ok(expected), "{what}");
                        } else {
                            let failed = ViewError::Read {
                                block: home,
                                error: SimError::InjectedIo,
                            };
                            assert_eq!(answer, Err(failed.into()), "{what}");
                        }
                        let stopped = how == Stop::Metadata;
                        assert_eq!(l.b.w.writer.is_stopped(), stopped, "{what}");
                        l.b.w.device.0.refuses.set(Refuses::Nothing);
                        assert_eq!(statfs(l).0, Ok(expected), "{what}: again");
                        assert_eq!(changes(l), before, "{what}");
                    });
                }
            }
        }
    }
}
