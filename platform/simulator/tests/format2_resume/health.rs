// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A device that fails for good while a lookup waits, or between two of its blocks, seen
//! through a [`Now`] that the host has kept. Two handles share the device, as the groups
//! of a volume do.

use crate::{
    desk::Writer,
    forest::{MODES, Place, Stand, damage, on_stand, soil},
    grove::Kind,
    schedule::{Error, Page, Pool, STALE, STOPPED},
};
use astrafs_core::{
    Block, ReadBlocks,
    format2::{
        tree::{
            Directory, Extents, Inodes, Orphans, TreeError,
            resume::{Completion, Now, PendingError, PendingLookup, Progress, Request},
        },
        view::{View, ViewError},
    },
};
use astrafs_simulator::{SimError, Simulator};
use std::{
    borrow::BorrowMut,
    cell::{Cell, RefCell},
};

/// What the handles of a device share.
struct Domain<'s> {
    sim: RefCell<&'s mut Simulator>,
    /// It fails after so many more questions. 0: it has failed.
    healthy: Cell<usize>,
    asked: Cell<usize>,
}

impl<'s> Domain<'s> {
    fn new(sim: &'s mut Simulator) -> Self {
        Self {
            sim: RefCell::new(sim),
            healthy: Cell::new(usize::MAX),
            asked: Cell::new(0),
        }
    }
    fn trace(&self) -> usize {
        self.sim.borrow().trace().len()
    }
    /// Only for the next case. No real device gets well.
    fn heal(&self) {
        self.healthy.set(usize::MAX);
    }
}

/// One handle.
struct Handle<'d, 's>(&'d Domain<'s>);

impl Handle<'_, '_> {
    /// An operation of this handle ends in a sticky failure.
    fn fail(&self) {
        self.0.healthy.set(0);
    }
}

impl ReadBlocks for Handle<'_, '_> {
    type Error = SimError;
    fn requires_reopen(&self) -> bool {
        let left = self.0.healthy.get();
        self.0.asked.set(self.0.asked.get() + 1);
        self.0.healthy.set(left.saturating_sub(1));
        left == 0
    }
    fn capacity(&mut self) -> Result<u64, SimError> {
        self.0.sim.borrow_mut().capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), SimError> {
        self.0.sim.borrow_mut().read(block, out)
    }
}

/// How a run ends for the host, without its page.
#[derive(Debug, PartialEq, Eq)]
enum End {
    Done(Option<u64>),
    Error(Error),
}

/// The next request, or the end. The page of an end is dropped here.
fn step<K: Kind>(
    op: &mut PendingLookup<K>,
    now: Now<'_>,
    turn: Result<Page, Completion<Page, SimError>>,
    ctx: &astrafs_core::format2::Context,
) -> Result<Request<Page>, End> {
    let ran = match turn {
        Ok(page) => op.start(now, page).ok().unwrap(),
        Err(done) => op.resume(now, done).ok().unwrap(),
    };
    match ran {
        Ok(Progress::Read(request)) => Ok(request),
        Ok(Progress::Done(found)) => Err(End::Done(found.item().map(|i| K::key(&i, ctx)))),
        Err(failed) => Err(End::Error(failed.error)),
    }
}

fn fill(device: &mut Handle<'_, '_>, mut request: Request<Page>) -> Completion<Page, SimError> {
    let block = request.block();
    device.read(block, request.page_mut().borrow_mut()).unwrap();
    request.filled(block, 4096)
}

/// Both kinds of host: one keeps its `Now` for the whole lookup, one makes a new one.
const SAVED: [bool; 2] = [true, false];

/// The device fills a page and then fails, before the page is delivered. Good bytes and
/// damaged ones are not looked at.
fn after_the_read<K: Kind>() {
    let mut stops = 0;
    for mode in MODES {
        let soil = soil(mode);
        for place in [Place::Homes, Place::Mixed] {
            on_stand::<K, _>(&soil, 4, place, |sim, writer, s: &Stand<K>| {
                let key = *s.keys.last().unwrap();
                let domain = Domain::new(sim);
                let (mut device, sibling) = (Handle(&domain), Handle(&domain));
                let pool = Pool::default();
                for fails in [true, false] {
                    for saved in SAVED {
                        // Damage in a healthy device comes last. It stops the group.
                        for damaged in [fails, false] {
                            for at in 0..5 {
                                domain.heal();
                                let view = View::new(&mut device, writer);
                                let mut op = PendingLookup::new(&view, &s.root, key).unwrap();
                                let kept = Now::new(&sibling, writer);
                                let now = || match saved {
                                    true => kept,
                                    false => Now::new(&sibling, writer),
                                };
                                let mut ran = step(&mut op, now(), Ok(pool.page()), &soil.1);
                                for _ in 0..at {
                                    let Ok(request) = ran else { break };
                                    let done = fill(&mut device, request);
                                    ran = step(&mut op, now(), Err(done), &soil.1);
                                }
                                let Ok(mut request) = ran else {
                                    assert_eq!(ran.err(), Some(End::Done(Some(key))));
                                    continue;
                                };
                                let block = request.block();
                                device.read(block, request.page_mut().borrow_mut()).unwrap();
                                if damaged {
                                    let bytes: &mut Block = request.page_mut().borrow_mut();
                                    *bytes = damage::<K>(bytes, 9, writer.newest());
                                }
                                let before = (domain.trace(), op.counts);
                                if fails {
                                    sibling.fail();
                                }
                                let done = request.filled(block, 4096);
                                let Ok(ran) = op.resume(now(), done) else {
                                    panic!("its own")
                                };
                                if fails {
                                    let Err(failed) = ran else {
                                        panic!("{mode:?} saved={saved} at={at}: a failed device")
                                    };
                                    assert_eq!(failed.error, STOPPED, "saved={saved}");
                                    assert_eq!(pool.out(), 1, "the page is back");
                                    drop(failed);
                                    assert_eq!((domain.trace(), op.counts), before);
                                    assert!(!op.is_waiting());
                                    stops += 1;
                                } else {
                                    assert!(ran.is_ok());
                                    drop(ran);
                                }
                                assert_eq!(pool.out(), 0);
                                assert!(!writer.is_stopped(), "nobody blames the group");
                            }
                        }
                    }
                }
            });
        }
    }
    assert!(stops > 40, "{stops}");
}

#[test]
fn a_failure_after_the_read_is_seen_at_the_delivery() {
    after_the_read::<Inodes>();
    after_the_read::<Orphans>();
    after_the_read::<Directory>();
    after_the_read::<Extents>();
}

/// The device fails between the observation and the start. The first block is not copied
/// from its pin and not requested.
#[test]
fn a_failure_before_the_start_is_seen() {
    for mode in MODES {
        let soil = soil(mode);
        for place in [Place::Pins, Place::Homes, Place::Mixed] {
            on_stand::<Directory, _>(&soil, 3, place, |sim, writer, s| {
                let key = s.keys[1];
                let domain = Domain::new(sim);
                let (mut device, sibling) = (Handle(&domain), Handle(&domain));
                let pool = Pool::default();
                for fails in [false, true] {
                    for saved in SAVED {
                        domain.heal();
                        let view = View::new(&mut device, writer);
                        let mut op = PendingLookup::new(&view, &s.root, key).unwrap();
                        let kept = Now::new(&sibling, writer);
                        if fails {
                            sibling.fail();
                        }
                        let now = match saved {
                            true => kept,
                            false => Now::new(&sibling, writer),
                        };
                        let from = domain.trace();
                        let ran = step(&mut op, now, Ok(pool.page()), &soil.1);
                        assert_eq!(domain.trace(), from);
                        if fails {
                            let what = format!("{place:?} saved={saved}");
                            assert_eq!(ran.err(), Some(End::Error(STOPPED)), "{what}");
                            assert_eq!(op.counts, Default::default());
                        } else {
                            assert_eq!(ran.is_err(), place == Place::Pins);
                            drop(ran);
                            assert!(op.counts.visits + op.counts.reads > 0);
                        }
                        assert_eq!(pool.out(), 0);
                        assert!(!writer.is_stopped());
                    }
                }
            });
        }
    }
}

/// The device fails after any number of questions. The lookup asks before each block, so
/// it stops there, also in the middle of a run through pins.
#[test]
fn a_failure_in_the_middle_of_a_run_is_seen() {
    let soil = soil(MODES[1]);
    for place in [Place::Pins, Place::Mixed, Place::Homes] {
        on_stand::<Extents, _>(&soil, 5, place, |sim, writer, s| {
            let key = *s.keys.last().unwrap();
            let domain = Domain::new(sim);
            let (mut device, sibling) = (Handle(&domain), Handle(&domain));
            let pool = Pool::default();
            let mut seen = Vec::new();
            for healthy in 0.. {
                assert!(healthy < 20);
                let view = View::new(&mut device, writer);
                let mut op = PendingLookup::new(&view, &s.root, key).unwrap();
                domain.asked.set(0);
                domain.healthy.set(healthy);
                let now = Now::new(&sibling, writer);
                let mut ran = step(&mut op, now, Ok(pool.page()), &soil.1);
                while let Ok(request) = ran {
                    let done = fill(&mut device, request);
                    ran = step(&mut op, now, Err(done), &soil.1);
                }
                assert_eq!(pool.out(), 0);
                assert!(!writer.is_stopped());
                if ran.as_ref().err() == Some(&End::Done(Some(key))) {
                    // Once before each block from a pin or to request, and once for
                    // each delivery.
                    let asked = op.counts.visits + op.counts.reads;
                    assert_eq!(domain.asked.get() as u64, asked);
                    assert_eq!(healthy as u64, asked);
                    break;
                }
                assert_eq!(ran.err(), Some(End::Error(STOPPED)));
                seen.push(op.counts.visits);
            }
            assert!(seen.is_sorted());
            seen.dedup();
            assert_eq!(seen, (0..6).collect::<Vec<_>>(), "after each block");
        });
    }
}

/// What comes before a failed device, and what does not, with a kept [`Now`].
#[test]
fn a_failed_device_keeps_the_order_of_the_checks() {
    let soil = soil(MODES[0]);
    let run = |writer: &mut Writer<'_>, sim: &mut Simulator, s: &Stand<Orphans>| {
        let key = s.keys[0];
        let pool = Pool::default();
        let domain = Domain::new(sim);
        let (mut device, sibling) = (Handle(&domain), Handle(&domain));
        let mut ops: Vec<_> = (0..3)
            .map(|_| PendingLookup::new(&View::new(&mut device, writer), &s.root, key).unwrap())
            .collect();
        let now = Now::new(&sibling, writer);
        let mut requests: Vec<_> = ops
            .iter_mut()
            .map(|op| step(op, now, Ok(pool.page()), &soil.1).ok().unwrap())
            .collect();
        sibling.fail();
        // The ticket. The reply comes back whole, and its owner still waits.
        let done = fill(&mut device, requests.pop().unwrap());
        let done = ops[0].resume(now, done).err().expect("of another lookup");
        assert!(ops[0].is_waiting() && pool.out() == 3);
        assert_eq!(
            step(&mut ops[2], now, Err(done), &soil.1).err(),
            Some(End::Error(STOPPED))
        );
        // The read error.
        let request = requests.pop().unwrap();
        let block = request.block();
        let done = request.failed(SimError::InjectedIo);
        let error = SimError::InjectedIo;
        let want = PendingError::Tree(TreeError::View(ViewError::Read { block, error }));
        assert_eq!(
            step(&mut ops[1], now, Err(done), &soil.1).err(),
            Some(End::Error(want))
        );
        // A wrong block comes after it.
        let done = requests.pop().unwrap().filled(block + 1, 512);
        assert_eq!(
            step(&mut ops[0], now, Err(done), &soil.1).err(),
            Some(End::Error(STOPPED))
        );
        assert_eq!(pool.out(), 0);
        assert!(!writer.is_stopped());
    };
    on_stand::<Orphans, _>(&soil, 1, Place::Homes, |sim, writer, s| {
        run(writer, sim, s);
        // A lookup of an older state that has not started is stale, on any device.
        let mut old =
            PendingLookup::new(&View::new(&mut *sim, writer), &s.root, s.keys[0]).unwrap();
        crate::forest::nothing(writer, sim);
        let domain = Domain::new(sim);
        let now_device = Handle(&domain);
        now_device.fail();
        let pool = Pool::default();
        let ran = step(
            &mut old,
            Now::new(&now_device, writer),
            Ok(pool.page()),
            &soil.1,
        );
        assert_eq!(ran.err(), Some(End::Error(STALE)));
    });
}
