// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What can happen between a request and its completion: other lookups, replies in
//! another order, late and wrong ones, failures, commits, checkpoints and new writers.

use crate::{
    desk::{Sheets, Writer, session},
    forest::{
        Failure, MODES, Outcome, Place, Stand, damage, dated, delayed, direct, model, nothing,
        on_stand, plant, plant_at, put, soil,
    },
    grove::{Kind, ShelfError},
    rig::Rng,
};
use astrafs_core::{
    Block, ReadBlocks,
    format2::{
        Context,
        alloc::Need,
        journal::{recover::recover, writer::Clean},
        tree::{
            Directory, Extents, Inodes, Orphans, TreeError,
            resume::{Completion, Now, PendingError, PendingLookup, Progress, Request},
        },
        view::{View, ViewError},
    },
};
use astrafs_simulator::{Fault, Operation, SimError, Simulator, delayed::DelayedReads};
use std::{
    borrow::{Borrow, BorrowMut},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

/// A page that tells how many of its pool are out.
pub struct Page(#[expect(dead_code)] Rc<()>, Box<Block>);
impl Borrow<Block> for Page {
    fn borrow(&self) -> &Block {
        &self.1
    }
}
impl BorrowMut<Block> for Page {
    fn borrow_mut(&mut self) -> &mut Block {
        &mut self.1
    }
}

#[derive(Default)]
pub struct Pool(Rc<()>);
impl Pool {
    pub fn page(&self) -> Page {
        Page(self.0.clone(), Box::new([0x5a; 4096]))
    }
    pub fn out(&self) -> usize {
        Rc::strong_count(&self.0) - 1
    }
}

pub type Error = PendingError<SimError>;
pub const STALE: Error = PendingError::Tree(TreeError::Stale);
pub const STOPPED: Error = PendingError::Tree(TreeError::View(ViewError::Stopped));

fn new<K: Kind>(
    sim: &mut Simulator,
    writer: &Writer<'_>,
    s: &Stand<K>,
    key: u64,
) -> PendingLookup<K> {
    PendingLookup::new(&View::new(sim, writer), &s.root, key).unwrap()
}

/// The first run of a lookup that has to wait.
fn first<K: Kind>(
    op: &mut PendingLookup<K>,
    sim: &Simulator,
    writer: &Writer<'_>,
    page: Page,
) -> Request<Page> {
    let ran = op.start::<_, SimError>(Now::new(sim, writer), page);
    let Ok(Ok(Progress::Read(request))) = ran else {
        panic!("no read")
    };
    request
}

fn bytes_of(request: &mut Request<Page>) -> &mut Block {
    request.page_mut().borrow_mut()
}

/// The error of a run and the page.
fn end<K: Kind>(
    op: &mut PendingLookup<K>,
    now: Now<'_>,
    completion: Completion<Page, SimError>,
) -> (Error, Page) {
    let Ok(Err(failed)) = op.resume(now, completion) else {
        panic!("no error")
    };
    (failed.error, failed.page)
}

/// Every order of the completions of two lookups with `left` and `right` reads, as the
/// bits of a number.
fn orders(left: u32, right: u32) -> impl Iterator<Item = u32> {
    let all = 0..1u32 << (left + right);
    all.filter(move |bits| bits.count_ones() == right)
}

fn interleaved<A: Kind, B: Kind>() {
    let soil = soil(MODES[1]);
    let ctx = &soil.1;
    let mut sim = Simulator::reopen(soil.0.clone());
    session(&mut sim, ctx, |sim, writer, _| {
        let a = plant::<A>(writer, sim, ctx, 2, Place::Homes, 3);
        // The second tree has pins as well.
        let b = plant_at::<B>(writer, sim, ctx, 3, Place::Mixed, 5, 1_000);
        assert!(a.blocks.keys().all(|k| !b.blocks.contains_key(k)), "apart");
        let (ka, kb) = (a.keys[a.keys.len() / 2], *b.keys.last().unwrap());
        let want_a = direct(writer, sim, ctx, &a.root, ka);
        let want_b = direct(writer, sim, ctx, &b.root, kb);
        let (la, lb) = (want_a.reads.len() as u32, want_b.reads.len() as u32);
        assert!(la == 3 && lb >= 1, "{la} {lb}");
        let mut seen = 0;
        for order in orders(la, lb) {
            for serve_newest_first in [false, true] {
                let pool = Pool::default();
                let (mut x, mut y) = (new(sim, writer, &a, ka), new(sim, writer, &b, kb));
                // Two queues, so that the test knows which completion belongs to whom.
                let mut reads = [DelayedReads::default(), DelayedReads::default()];
                reads[0].submit(first(&mut x, sim, writer, pool.page()));
                reads[1].submit(first(&mut y, sim, writer, pool.page()));
                assert!(x.is_waiting() && y.is_waiting(), "both wait at once");
                assert_eq!(pool.out(), 2);
                for step in 0..la + lb {
                    if serve_newest_first && reads.iter().all(|r| !r.is_empty()) {
                        reads[1].serve(sim, 0);
                        reads[0].serve(sim, 0);
                    }
                    if order >> step & 1 == 0 {
                        let done = reads[0].complete(sim, 0);
                        match x
                            .resume(Now::new(sim, writer), done)
                            .ok()
                            .unwrap()
                            .ok()
                            .unwrap()
                        {
                            Progress::Read(request) => reads[0].submit(request),
                            Progress::Done(found) => {
                                assert_eq!(found.item().map(|i| A::key(&i, ctx)), Some(ka));
                                assert_eq!(found.path().collect::<Vec<_>>(), want_a.path);
                            }
                        }
                    } else {
                        let done = reads[1].complete(sim, 0);
                        match y
                            .resume(Now::new(sim, writer), done)
                            .ok()
                            .unwrap()
                            .ok()
                            .unwrap()
                        {
                            Progress::Read(request) => reads[1].submit(request),
                            Progress::Done(found) => {
                                assert_eq!(found.item().map(|i| B::key(&i, ctx)), Some(kb));
                                assert_eq!(found.path().collect::<Vec<_>>(), want_b.path);
                            }
                        }
                    }
                }
                assert_eq!((x.counts, y.counts), (want_a.counts, want_b.counts));
                assert!(reads.iter().all(DelayedReads::is_empty) && pool.out() == 0);
                seen += 1;
            }
        }
        assert!(seen >= 8, "{seen}");
    })
    .unwrap();
}

#[test]
fn two_lookups_wait_at_once_in_every_order() {
    interleaved::<Inodes, Extents>();
    interleaved::<Directory, Orphans>();
    interleaved::<Extents, Directory>();
}

/// Two lookups ask for the same root. Each takes only its own reply, although both have
/// the same bytes of the same block.
#[test]
fn a_completion_of_another_lookup_is_refused() {
    on_stand::<Inodes, _>(&soil(MODES[0]), 1, Place::Homes, |sim, writer, s| {
        let pool = Pool::default();
        let (mut a, mut b) = (
            new(sim, writer, s, s.keys[0]),
            new(sim, writer, s, s.keys[0]),
        );
        let mut reads = DelayedReads::default();
        reads.submit(first(&mut a, sim, writer, pool.page()));
        reads.submit(first(&mut b, sim, writer, pool.page()));
        let blocks: Vec<_> = reads.blocks().collect();
        assert_eq!(blocks, [s.root.address(); 2]);
        let of_b = reads.complete(sim, 1);
        let before = a.counts;
        let of_b = a
            .resume(Now::new(sim, writer), of_b)
            .err()
            .expect("not its own");
        assert!(a.is_waiting() && a.counts == before);
        // Refused and unchanged, so that its owner can still use it.
        let next = b.resume(Now::new(sim, writer), of_b).ok().unwrap();
        let Ok(Progress::Read(second)) = next else {
            panic!("a leaf follows")
        };
        // `b` waits for its second request now. Nothing of the first one is left to send
        // again, because `resume` has taken it. The reply to `a` is not the one either.
        let of_a = reads.complete(sim, 0);
        let of_a = b.resume(Now::new(sim, writer), of_a).err().unwrap();
        assert!(matches!(
            a.resume(Now::new(sim, writer), of_a),
            Ok(Ok(Progress::Read(_)))
        ));
        drop(second);
        assert_eq!(pool.out(), 0);
    });
}

/// A backend that reads another block or not all of it. The block is a valid one of the
/// same tree, so only the report shows it.
#[test]
fn a_wrong_or_short_reply_gives_no_metadata() {
    on_stand::<Directory, _>(&soil(MODES[1]), 2, Place::Homes, |sim, writer, s| {
        let pool = Pool::default();
        let key = s.keys[2];
        let path: Vec<_> = model(s, key).path.iter().map(|p| p.0).collect();
        for at in 0..path.len() {
            for (block, bytes) in [
                (path[at] + 1, 4096),
                (path[(at + 1) % 3], 4096),
                (path[at], 4095),
                (path[at], 512),
                (path[at], 0),
                (path[at], 8192),
            ] {
                let mut op = new(sim, writer, s, key);
                let mut request = first(&mut op, sim, writer, pool.page());
                for _ in 0..at {
                    sim.read(request.block(), bytes_of(&mut request)).unwrap();
                    let home = request.block();
                    let ran =
                        op.resume::<_, SimError>(Now::new(sim, writer), request.filled(home, 4096));
                    let Ok(Ok(Progress::Read(next))) = ran else {
                        panic!()
                    };
                    request = next;
                }
                assert_eq!(request.block(), path[at]);
                sim.read(block, bytes_of(&mut request)).unwrap();
                let (error, page) =
                    end(&mut op, Now::new(sim, writer), request.filled(block, bytes));
                let expected = path[at];
                assert_eq!(
                    error,
                    PendingError::Completion {
                        expected,
                        block,
                        bytes
                    }
                );
                // It says nothing about the group, and a new lookup works.
                assert!(!writer.is_stopped() && !op.is_waiting());
                assert_eq!(op.counts.visits, at as u64);
                assert_eq!(pool.out(), 1);
                drop(page);
            }
        }
        assert_eq!(
            delayed(writer, sim, &soil(MODES[1]).1, &s.root, key).item,
            Some(key)
        );
    });
}

/// Each read fails once, in both drivers. That is no damage: the group goes on, and a new
/// lookup finds the item.
#[test]
fn each_read_fails_once() {
    fn kind<K: Kind>() {
        let soil = soil(MODES[2]);
        for (level, place) in [
            (0, Place::Homes),
            (3, Place::Homes),
            (5, Place::Mixed),
            (7, Place::Homes),
        ] {
            on_stand::<K, _>(&soil, level, place, |sim, writer, s| {
                let key = s.keys[s.keys.len() / 2];
                let whole = direct(writer, sim, &soil.1, &s.root, key);
                for (at, block) in whole.reads.iter().enumerate() {
                    let fail = |sim: &mut Simulator| {
                        let index = sim.trace().len() + at;
                        sim.inject_at(index, Fault::Io(astrafs_simulator::Edge::Before))
                            .unwrap();
                    };
                    fail(sim);
                    let one = direct(writer, sim, &soil.1, &s.root, key);
                    fail(sim);
                    let other = delayed(writer, sim, &soil.1, &s.root, key);
                    assert_eq!(one, other);
                    let (block, error) = (*block, SimError::InjectedIo);
                    let want: Failure = ViewError::Read { block, error }.into();
                    assert_eq!(one.error, Some(want));
                    assert_eq!(one.reads, whole.reads[..=at]);
                    assert!(!one.stopped);
                    assert_eq!(delayed(writer, sim, &soil.1, &s.root, key), whole);
                }
            });
        }
    }
    kind::<Inodes>();
    kind::<Orphans>();
    kind::<Directory>();
    kind::<Extents>();
}

/// The health of a device that the simulator does not have: closed after a failure.
struct Closed;
impl ReadBlocks for Closed {
    type Error = ShelfError;
    fn requires_reopen(&self) -> bool {
        true
    }
    fn capacity(&mut self) -> Result<u64, ShelfError> {
        panic!("not to be used")
    }
    fn read(&mut self, _: u64, _: &mut Block) -> Result<(), ShelfError> {
        panic!("not to be used")
    }
}

/// A stopped writer and a closed device refuse a lookup, also when it needs no read, and
/// also when it waits already. Metadata damage elsewhere does not: readers go on.
#[test]
fn a_stop_is_seen_at_every_step() {
    let soil = soil(MODES[1]);
    for place in [Place::Pins, Place::Homes] {
        on_stand::<Orphans, _>(&soil, 2, place, |sim, writer, s| {
            let pool = Pool::default();
            let key = s.keys[0];
            let mut op = new(sim, writer, s, key);
            let ran = op.start::<_, SimError>(Now::new(&Closed, writer), pool.page());
            assert_eq!(ran.ok().unwrap().err().unwrap().error, STOPPED);
            assert_eq!(op.counts, Default::default());

            // Waiting at each depth when the device closes or the writer stops.
            let depth = if place == Place::Homes { 3 } else { 0 };
            let mut waiting = Vec::new();
            for at in 0..depth {
                for _ in 0..2 {
                    let mut op = new(sim, writer, s, key);
                    let mut reads = DelayedReads::default();
                    reads.submit(first(&mut op, sim, writer, pool.page()));
                    for _ in 0..at {
                        let done = reads.complete(sim, 0);
                        let ran = op.resume(Now::new(sim, writer), done).ok().unwrap();
                        let Ok(Progress::Read(next)) = ran else {
                            panic!()
                        };
                        reads.submit(next);
                    }
                    waiting.push((op, reads));
                }
            }
            for (op, reads) in waiting.iter_mut().skip(1).step_by(2) {
                let done = reads.complete(sim, 0);
                assert_eq!(end(op, Now::new(&Closed, writer), done).0, STOPPED);
            }
            // The next commit fails. It may have taken effect or not.
            let index = sim.trace().len() + 1;
            sim.inject_at(index, Fault::Io(astrafs_simulator::Edge::After))
                .unwrap();
            let mut page = [0; 4096];
            let anchor = View::new(sim, writer).anchor(&mut page).unwrap();
            let sequence = writer.next_sequence().unwrap();
            anchor.encode(sequence, &soil.1, &mut page).unwrap();
            let transaction = astrafs_core::format2::journal::writer::Transaction {
                images: &[(soil.1.group.start(), &page)],
                data: &[],
                freed: &[],
                order: astrafs_core::format2::journal::writer::CommitOrder::TwoFlush,
            };
            writer.commit(sim, &transaction).unwrap_err();
            for (op, reads) in waiting.iter_mut().step_by(2) {
                let done = reads.complete(sim, 0);
                assert_eq!(end(op, Now::new(sim, writer), done).0, STOPPED);
            }
            let one = direct(writer, sim, &soil.1, &s.root, key);
            assert_eq!(one.error, Some(ViewError::Stopped.into()));
            assert_eq!(delayed(writer, sim, &soil.1, &s.root, key), one);
            assert!(one.reads.is_empty());
            drop(waiting);
            assert_eq!(pool.out(), 0);
        });
    }
}

/// A damaged block stops the writer of its own group, once it is judged. Readers go on
/// with other blocks, in both drivers.
#[test]
fn damage_stops_writers_and_not_readers() {
    let soil = soil(MODES[0]);
    on_stand::<Extents, _>(&soil, 1, Place::Homes, |sim, writer, s| {
        let (good, bad) = (s.keys[0], *s.keys.last().unwrap());
        let home = model(s, bad).path[1].0;
        let mut op = new(sim, writer, s, bad);
        let mut other = new(sim, writer, s, good);
        let pool = Pool::default();
        let mut reads = DelayedReads::default();
        reads.submit(first(&mut op, sim, writer, pool.page()));
        let root = reads.complete(sim, 0);
        let Ok(Ok(Progress::Read(mut request))) = op.resume(Now::new(sim, writer), root) else {
            panic!()
        };
        assert_eq!(request.block(), home);
        *bytes_of(&mut request) = damage::<Extents>(&s.blocks[&home], 9, writer.newest());
        reads.submit(first(&mut other, sim, writer, pool.page()));
        assert!(!writer.is_stopped());
        let (error, _) = end(&mut op, Now::new(sim, writer), request.filled(home, 4096));
        assert!(matches!(
            error,
            PendingError::Tree(TreeError::View(ViewError::Structure(_)))
        ));
        assert!(writer.is_stopped());
        let root = reads.complete(sim, 0);
        let Ok(Ok(Progress::Read(next))) = other.resume(Now::new(sim, writer), root) else {
            panic!("reads go on")
        };
        reads.submit(next);
        let leaf = reads.complete(sim, 0);
        let Ok(Ok(Progress::Done(found))) = other.resume(Now::new(sim, writer), leaf) else {
            panic!("reads go on")
        };
        assert!(found.item().is_some());
    });
}

/// What a waiting lookup meets when it comes back, with a reply that would stop the group
/// if anyone judged it.
#[test]
fn a_lookup_belongs_to_one_state_of_one_writer() {
    let soil = soil(MODES[1]);
    let ctx = &soil.1;
    let pool = Pool::default();
    let garbage = |op: &mut PendingLookup<Inodes>, now: Now<'_>, mut request: Request<Page>| {
        let home = request.block();
        bytes_of(&mut request).fill(0xee);
        end(op, now, request.filled(home, 4096)).0
    };
    let mut left = Vec::new();
    let ((), image) = on_stand::<Inodes, _>(&soil, 2, Place::Homes, |sim, writer, s| {
        // A commit that does not touch the tree. The lookup cannot know that.
        let mut op = new(sim, writer, s, s.keys[0]);
        let request = first(&mut op, sim, writer, pool.page());
        let mut unborn = new(sim, writer, s, s.keys[0]);
        nothing(writer, sim);
        assert_eq!(garbage(&mut op, Now::new(sim, writer), request), STALE);
        let ran = unborn.start::<_, SimError>(Now::new(sim, writer), pool.page());
        assert_eq!(ran.ok().unwrap().err().unwrap().error, STALE);
        assert!(!writer.is_stopped());
        writer.checkpoint(sim, Clean::Never).unwrap();
        // For the next writer.
        for _ in 0..3 {
            let mut op = new(sim, writer, s, s.keys[0]);
            let request = first(&mut op, sim, writer, pool.page());
            left.push((op, request));
        }
    });

    // The same group after another recovery, and the same recovery twice: two writers of
    // two devices with the same bytes, the same epoch and the same newest sequence.
    let (mut one, mut two) = (Simulator::reopen(image.clone()), Simulator::reopen(image));
    session(&mut one, ctx, |one, a, _| {
        session(&mut two, ctx, |two, b, _| {
            let (op, request) = &mut left.pop().unwrap();
            let request = std::mem::replace(request, left.pop().unwrap().1);
            assert_eq!(garbage(op, Now::new(one, a), request), STALE);
            let s = View::new(one, a).stamp();
            assert_eq!(
                s,
                View::new(two, b).stamp(),
                "nothing else tells them apart"
            );
            let anchor = View::new(one, a).anchor(&mut [0; 4096]).unwrap();
            let root = astrafs_core::format2::tree::inode_root(&anchor);
            let mut op = PendingLookup::new(&View::new(one, a), &root, 1).unwrap();
            let request = first(&mut op, one, a, pool.page());
            assert_eq!(garbage(&mut op, Now::new(two, b), request), STALE);
            // And it says so as well when the reply is a good one.
            let mut op = PendingLookup::new(&View::new(one, a), &root, 1).unwrap();
            let mut reads = DelayedReads::default();
            reads.submit(first(&mut op, one, a, pool.page()));
            let done = reads.complete(two, 0);
            assert_eq!(end(&mut op, Now::new(two, b), done).0, STALE);
            assert!(!a.is_stopped() && !b.is_stopped());
        })
        .unwrap();
    })
    .unwrap();
    drop(left);
    assert_eq!(pool.out(), 0);
}

/// A checkpoint while a lookup waits, at each depth, before and after the device has served
/// the read. The rest of the path is at home then, and all of it is still current.
#[test]
fn a_checkpoint_does_not_disturb_a_lookup() {
    fn kind<K: Kind>() {
        let soil = soil(MODES[1]);
        let mut waited = 0;
        for served in [false, true] {
            for at in 0..6 {
                on_stand::<K, _>(&soil, 6, Place::Mixed, |sim, writer, s| {
                    let key = *s.keys.last().unwrap();
                    let whole = direct(writer, sim, &soil.1, &s.root, key);
                    if at >= whole.reads.len() {
                        return;
                    }
                    let pool = Pool::default();
                    let mut op = new(sim, writer, s, key);
                    let mut reads = DelayedReads::default();
                    reads.submit(first(&mut op, sim, writer, pool.page()));
                    let mut all = whole.reads[..=at].to_vec();
                    for step in 0.. {
                        assert!(step < 8);
                        if step == at {
                            if served {
                                reads.serve(sim, 0);
                            }
                            let stamp = View::new(sim, writer).stamp();
                            let from = sim.trace().len();
                            writer.checkpoint(sim, Clean::Never).unwrap();
                            assert_eq!(View::new(sim, writer).stamp(), stamp);
                            // Nothing that a lookup can wait for.
                            let block = reads.blocks().next().unwrap();
                            let write = astrafs_simulator::Operation::Write(block);
                            assert!(!sim.trace()[from..].contains(&write));
                            assert!(s.pinned.iter().all(|p| writer.pinned(*p).is_none()));
                            waited += 1;
                        }
                        let done = reads.complete(sim, 0);
                        match op
                            .resume(Now::new(sim, writer), done)
                            .ok()
                            .unwrap()
                            .ok()
                            .unwrap()
                        {
                            Progress::Read(request) => {
                                if step >= at {
                                    all.push(request.block());
                                }
                                reads.submit(request);
                            }
                            Progress::Done(found) => {
                                assert_eq!(found.item().map(|i| K::key(&i, &soil.1)), Some(key));
                                assert_eq!(found.path().collect::<Vec<_>>(), whole.path);
                                break;
                            }
                        }
                    }
                    let below = whole.path.iter().map(|c| c.address());
                    let below = below.skip_while(|b| *b != whole.reads[at]);
                    let mut want = whole.reads[..at].to_vec();
                    want.extend(below);
                    assert_eq!(all, want, "homes only, once the pins are gone");
                });
            }
        }
        assert!(waited >= 4, "{waited}");
    }
    kind::<Inodes>();
    kind::<Orphans>();
    kind::<Directory>();
    kind::<Extents>();
}

/// The caller gives up, in both ways, or never starts. The backend keeps the page until it
/// is done, and nobody gets a result.
#[test]
fn a_page_stays_with_the_backend_after_a_cancellation() {
    on_stand::<Extents, _>(&soil(MODES[0]), 2, Place::Homes, |sim, writer, s| {
        let pool = Pool::default();
        let mut reads = DelayedReads::default();
        let mut op = new(sim, writer, s, s.keys[0]);
        reads.submit(first(&mut op, sim, writer, pool.page()));
        assert!(op.cancel() && !op.cancel() && !op.is_waiting());
        // Its page cannot be had for the next lookup. That one takes another.
        assert_eq!((pool.out(), reads.len()), (1, 1));
        let mut next = new(sim, writer, s, s.keys[0]);
        reads.submit(first(&mut next, sim, writer, pool.page()));
        let dropped = {
            let mut op = new(sim, writer, s, s.keys[1]);
            reads.submit(first(&mut op, sim, writer, pool.page()));
            op.counts
        };
        assert_eq!((pool.out(), reads.len(), dropped.reads), (3, 3, 1));

        let late = reads.complete(sim, 0);
        let late = op
            .resume(Now::new(sim, writer), late)
            .err()
            .expect("cancelled");
        let page = next
            .resume(Now::new(sim, writer), late)
            .err()
            .unwrap()
            .into_page();
        assert_eq!(op.counts.visits, 0);
        // The page of the first one is free now. A lookup starts once.
        let mut third = new(sim, writer, s, s.keys[2]);
        reads.submit(first(&mut third, sim, writer, page));
        let again = third.start::<_, SimError>(Now::new(sim, writer), pool.page());
        assert!(again.is_err());
        drop(again);
        assert!(third.is_waiting());
        let again = op.start::<_, SimError>(Now::new(sim, writer), pool.page());
        assert!(again.is_err());
        drop(again);
        // Shutdown: wait for all that is left.
        assert_eq!((pool.out(), reads.len()), (3, 3));
        let pages = reads.drain(sim);
        assert_eq!((pages.len(), reads.len()), (3, 0));
        drop(pages);
        assert_eq!(pool.out(), 0);
        assert!(!writer.is_stopped());
    });
}

/// These need the synchronous lookup.
#[test]
fn plans_and_admissions_have_no_waiting_lookups() {
    let (image, ctx) = soil(MODES[0]);
    let mut sim = Simulator::reopen(image);
    session(&mut sim, &ctx, |sim, writer, ledger| {
        let mut page = [0; 4096];
        let anchor = View::new(sim, writer).anchor(&mut page).unwrap();
        let root = astrafs_core::format2::tree::inode_root(&anchor);
        let mut sheets = Sheets::new(4, 1);
        let need = Need::images(2);
        let plan = ledger.begin(sim, writer, sheets.storage(), &need).unwrap();
        let view = plan.view(sim, writer).unwrap();
        assert!(PendingLookup::new(&view, &root, 1).is_none());
        ledger.abort(plan);
    })
    .unwrap();
    let mut memory = crate::rig::Memory::new(&ctx);
    let recovery = recover(&mut sim, &ctx, &mut memory.storage()).unwrap();
    let mut view = View::new(&mut sim, &recovery.admission);
    let anchor = view.anchor(&mut [0; 4096]).unwrap();
    let root = astrafs_core::format2::tree::inode_root(&anchor);
    assert!(PendingLookup::new(&view, &root, 1).is_none());
}

/// What a lookup that waits has to do next. It comes from the raw blocks of the fixture and
/// from the test's own list of pins, and never from the code under test.
struct Course {
    /// Address and generation of each block of the path.
    path: Vec<(u64, u64)>,
    /// How many of them are visited or requested.
    at: usize,
    reads: u64,
    pins: u64,
}

impl Course {
    fn new<K: Kind>(s: &Stand<K>, key: u64) -> Self {
        let path = model(s, key).path;
        Self {
            path: path.iter().map(|p| (p.0, p.2)).collect(),
            at: 0,
            reads: 0,
            pins: 0,
        }
    }

    /// The next home to request, with the pins of this moment. `None`: the end.
    fn next(&mut self, pins: &BTreeSet<u64>) -> Option<u64> {
        while let Some((block, _)) = self.path.get(self.at) {
            self.at += 1;
            if !pins.contains(block) {
                self.reads += 1;
                return Some(*block);
            }
            self.pins += 1;
        }
        None
    }

    fn counts(&self) -> (u64, u64, u64) {
        (self.path.len() as u64, self.reads, self.pins)
    }
}

/// How a lookup that has started ends. Each one has exactly one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fate {
    /// Without a read.
    Immediate,
    Done,
    Stale,
    Cancelled,
}

struct Live<K> {
    id: usize,
    op: PendingLookup<K>,
    want: Outcome,
    course: Course,
    /// The newest transaction when it began.
    newest: u64,
    /// The block that it waits for.
    block: u64,
    /// It waited during a checkpoint, before or after its read was served.
    crossed: [bool; 2],
}

#[derive(Debug, Default)]
struct Tally {
    schedules: u32,
    started: u32,
    fates: BTreeMap<Fate, u32>,
    commits: u32,
    /// Those that commit new versions of tree blocks.
    renewals: u32,
    /// Those that install tree blocks. No other runs here.
    checkpoints: u32,
    installed: usize,
    /// With a current lookup that waits, whose read was not served, or was.
    waiting: [u32; 2],
    /// Lookups that waited so and then found their answer.
    crossed: [u32; 2],
    /// Steps after which two or more current or stale lookups wait.
    overlaps: u32,
    overlapping: u32,
    /// Lookups that the shutdown found, and pages that nobody waited for in the end.
    at_shutdown: u32,
    drained: u32,
}

/// One schedule and all that the test knows about it.
struct Scene<'t, 'w, 's, K> {
    sim: &'t mut Simulator,
    writer: &'t mut Writer<'w>,
    ctx: &'s Context,
    s: Stand<K>,
    /// The tree blocks that have a pin.
    pins: BTreeSet<u64>,
    pool: Pool,
    reads: DelayedReads<Page>,
    /// The lookup of each request in `reads`.
    owners: Vec<usize>,
    live: Vec<Live<K>>,
    fates: Vec<Option<Fate>>,
    tally: &'t mut Tally,
}

impl<K: Kind> Scene<'_, '_, '_, K> {
    fn ends(&mut self, id: usize, fate: Fate) {
        assert_eq!(self.fates[id].replace(fate), None, "one end for each");
        *self.tally.fates.entry(fate).or_default() += 1;
    }

    fn submit(&mut self, id: usize, request: Request<Page>) {
        self.reads.submit(request);
        self.owners.push(id);
    }

    fn start(&mut self, key: u64) {
        let want = direct(self.writer, self.sim, self.ctx, &self.s.root, key);
        want.check_with(&self.s, key, |b| self.pins.contains(&b));
        let id = self.fates.len();
        self.fates.push(None);
        self.tally.started += 1;
        let mut course = Course::new(&self.s, key);
        let next = course.next(&self.pins);
        let mut op = new(self.sim, self.writer, &self.s, key);
        let now = Now::new(&*self.sim, &*self.writer);
        match op.start::<_, SimError>(now, self.pool.page()).ok().unwrap() {
            Ok(Progress::Read(request)) => {
                assert_eq!(Some(request.block()), next);
                let block = request.block();
                self.submit(id, request);
                self.live.push(Live {
                    id,
                    op,
                    want,
                    course,
                    newest: self.writer.newest(),
                    block,
                    crossed: [false; 2],
                });
            }
            Ok(Progress::Done(found)) => {
                assert_eq!(next, None);
                assert_eq!(found.item().map(|i| K::key(&i, self.ctx)), want.item);
                assert_eq!(found.path().collect::<Vec<_>>(), want.path);
                drop(found);
                assert_eq!(op.counts, want.counts);
                self.ends(id, Fate::Immediate);
            }
            Err(_) => panic!("nothing has failed"),
        }
    }

    /// Every second time also new versions of about half of the tree blocks.
    fn commit(&mut self, rng: &mut Rng) {
        self.tally.commits += 1;
        if rng.below(2) == 0 {
            return nothing(self.writer, self.sim);
        }
        let generation = self.writer.next_sequence().unwrap();
        let mut images = Vec::new();
        for (home, block) in &mut self.s.blocks {
            if images.is_empty() || rng.below(2) == 0 {
                *block = dated(block, generation);
                images.push((*home, *block));
            }
        }
        put(self.writer, self.sim, &images);
        self.pins.extend(images.iter().map(|i| i.0));
        self.tally.renewals += 1;
    }

    /// The device serves about half of the reads just before, and the others later.
    fn checkpoint(&mut self, rng: &mut Rng) {
        for read in 0..self.reads.len() {
            if rng.below(2) == 0 {
                self.reads.serve(self.sim, read);
            }
        }
        let from = self.sim.trace().len();
        let done = self.writer.checkpoint(self.sim, Clean::Never).unwrap();
        assert!(done.transactions > 0);
        let writes: BTreeSet<_> = self.sim.trace()[from..]
            .iter()
            .filter_map(|op| match op {
                Operation::Write(block) => Some(*block),
                _ => None,
            })
            .collect();
        assert!(!self.pins.is_empty() && self.pins.is_subset(&writes));
        self.tally.checkpoints += 1;
        self.tally.installed += self.pins.len();
        self.pins.clear();
        let mut waiting = [false; 2];
        for live in &mut self.live {
            if live.newest != self.writer.newest() {
                continue;
            }
            assert!(!writes.contains(&live.block), "nobody waits for a pin");
            let read = self.owners.iter().position(|o| *o == live.id).unwrap();
            let served = usize::from(self.reads.is_served(read));
            live.crossed[served] = true;
            waiting[served] = true;
        }
        for (count, waited) in self.tally.waiting.iter_mut().zip(waiting) {
            *count += u32::from(waited);
        }
    }

    fn cancel(&mut self, at: usize) {
        let mut live = self.live.remove(at);
        // Half of them say so, the others are just dropped.
        assert!(live.op.is_waiting());
        if live.id.is_multiple_of(2) {
            assert!(live.op.cancel());
        }
        self.ends(live.id, Fate::Cancelled);
    }

    /// Complete one read and offer it to every lookup. Only its owner takes it.
    fn complete(&mut self, at: usize) {
        let mut done = self.reads.complete(self.sim, at);
        let owner = self.owners.remove(at);
        for i in 0..self.live.len() {
            let live = &mut self.live[i];
            let now = Now::new(&*self.sim, &*self.writer);
            let ran = match live.op.resume(now, done) {
                Err(back) => {
                    assert_ne!(live.id, owner);
                    done = back;
                    continue;
                }
                Ok(ran) => ran,
            };
            assert_eq!(live.id, owner);
            let current = live.newest == self.writer.newest();
            match ran {
                Ok(Progress::Read(request)) => {
                    assert!(current);
                    // The pins of now count, not those of its start.
                    assert_eq!(Some(request.block()), live.course.next(&self.pins));
                    live.block = request.block();
                    self.submit(owner, request);
                }
                Ok(Progress::Done(found)) => {
                    assert!(current);
                    assert_eq!(live.course.next(&self.pins), None);
                    let item = found.item().map(|i| K::key(&i, self.ctx));
                    assert_eq!(item, live.want.item);
                    let path: Vec<_> = found.path().collect();
                    assert_eq!(path, live.want.path);
                    let raw = path.iter().map(|c| (c.address(), c.envelope().generation));
                    assert!(raw.eq(live.course.path.iter().copied()));
                    drop(found);
                    let c = live.op.counts;
                    assert_eq!((c.visits, c.reads, c.pin_hits), live.course.counts());
                    for (count, crossed) in self.tally.crossed.iter_mut().zip(live.crossed) {
                        *count += u32::from(crossed);
                    }
                    self.live.remove(i);
                    self.ends(owner, Fate::Done);
                }
                Err(failed) => {
                    assert_eq!(failed.error, STALE);
                    assert!(!current);
                    drop(failed);
                    self.live.remove(i);
                    self.ends(owner, Fate::Stale);
                }
            }
            return;
        }
        let fate = self.fates[owner];
        assert!(
            matches!(fate, Some(Fate::Cancelled)),
            "{fate:?}: nobody took it"
        );
    }

    /// Every page has one owner, and every lookup that waits has one request.
    fn check(&self) {
        assert_eq!(self.pool.out(), self.reads.len());
        assert_eq!(self.owners.len(), self.reads.len());
        for live in &self.live {
            let mine = self.owners.iter().zip(self.reads.blocks());
            let mine: Vec<_> = mine.filter(|r| *r.0 == live.id).map(|r| r.1).collect();
            assert_eq!(mine, [live.block]);
        }
    }

    /// Finish or cancel what is left, in a number of steps that is known before, and then
    /// wait for the reads that nobody wants.
    fn shut_down(&mut self, rng: &mut Rng) {
        self.tally.at_shutdown += self.live.len() as u32;
        let bound = self.reads.len() + 8 * self.live.len();
        for _ in 0..bound {
            if self.live.is_empty() {
                break;
            }
            if rng.below(8) == 0 {
                self.cancel(rng.below(self.live.len() as u64) as usize);
            } else {
                self.complete(rng.below(self.reads.len() as u64) as usize);
            }
            self.check();
        }
        assert!(self.live.is_empty(), "more than {bound} steps");
        assert!(self.fates.iter().all(Option::is_some));
        let left = self.reads.len();
        let pages = self.reads.drain(self.sim);
        assert_eq!((pages.len(), self.pool.out()), (left, left));
        drop(pages);
        assert_eq!((self.reads.len(), self.pool.out()), (0, 0));
        self.tally.drained += left as u32;
    }
}

fn schedule<K: Kind + Clone>(seed: u64, tally: &mut Tally) {
    let soil = soil(MODES[seed as usize % 3]);
    let level = (seed % 8) as u8;
    on_stand::<K, _>(&soil, level, Place::Mixed, |sim, writer, s| {
        let mut rng = Rng(0x7363_6865_6475 + seed);
        // For everything that is not a choice of the next step.
        let mut other = Rng(0x6368_6563_6b70 + seed);
        let mut scene = Scene {
            sim,
            writer,
            ctx: &soil.1,
            s: s.clone(),
            pins: s.pinned.iter().copied().collect(),
            pool: Pool::default(),
            reads: DelayedReads::default(),
            owners: Vec::new(),
            live: Vec::new(),
            fates: Vec::new(),
            tally,
        };
        let mut overlapped = false;
        for step in 0..160 {
            let reads = scene.reads.len() as u64;
            match rng.below(12) {
                0..=3 if scene.live.len() < 6 => {
                    let key = s.keys[rng.below(s.keys.len() as u64) as usize] + rng.below(2);
                    scene.start(key);
                }
                4 if step % 5 == 0 => scene.commit(&mut other),
                5 if step % 3 == 0 && !scene.pins.is_empty() => scene.checkpoint(&mut other),
                6 if !scene.live.is_empty() && step % 2 == 0 => {
                    let i = rng.below(scene.live.len() as u64);
                    scene.cancel(i as usize);
                }
                7 if reads > 0 => {
                    let i = rng.below(reads) as usize;
                    scene.reads.serve(scene.sim, i);
                }
                _ if reads > 0 => scene.complete(rng.below(reads) as usize),
                _ => {}
            }
            scene.check();
            let two = scene.live.len() >= 2;
            scene.tally.overlaps += u32::from(two);
            overlapped |= two;
        }
        scene.shut_down(&mut rng);
        assert!(!scene.writer.is_stopped());
        scene.tally.schedules += 1;
        scene.tally.overlapping += u32::from(overlapped);
    });
}

/// 256 random schedules of up to six lookups with commits, checkpoints, cancellations and
/// replies that go to the wrong lookup. Each has 160 steps and a shutdown.
#[test]
fn random_schedules() {
    let mut tally = Tally::default();
    for seed in 0..64 {
        schedule::<Inodes>(seed, &mut tally);
        schedule::<Orphans>(seed, &mut tally);
        schedule::<Directory>(seed, &mut tally);
        schedule::<Extents>(seed, &mut tally);
    }
    println!("SCHEDULES,{tally:?}");
    let t = &tally;
    assert_eq!(t.schedules, 256);
    assert_eq!(t.fates.values().sum::<u32>(), t.started);
    let fates = [Fate::Immediate, Fate::Done, Fate::Stale, Fate::Cancelled];
    assert!(fates.iter().all(|f| t.fates[f] > 100));
    // Enough of everything that the schedules are for.
    assert!(t.commits > 256 && t.renewals > 100);
    assert!(t.checkpoints > 256 && t.installed > 1_000);
    assert!(t.waiting.iter().chain(&t.crossed).all(|n| *n > 50));
    assert!(t.overlapping > 200 && t.overlaps > 10_000);
    assert!(t.at_shutdown > 100 && t.drained > 10);
}
