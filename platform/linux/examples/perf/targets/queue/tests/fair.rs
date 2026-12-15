// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! FIFO capacity handoff, burst decisions and the sealed/unsealed boundary.
use super::*;
use astrafs_core::ReadBlocks;
use astrafs_simulator::SimError;
use std::{sync::mpsc, thread};

const LIMIT: Duration = Duration::from_secs(10);
fn fill(q: &Queue) -> Vec<Ticket<'_>> {
    (0..CAPACITY).map(|i| offer(q, i % 4)).collect()
}

fn begin(q: &Queue, i: usize) -> admission::Admission<'_> {
    q.begin(write(i), Instant::now() + LIMIT).unwrap()
}

#[test]
fn only_live_compatible_peers_allow_a_bounded_wait() {
    use Decision::*;
    for (ids, n) in [
        (&[0][..], 1),
        (&[4], 1),
        (&[0, 4, 1], 1),
        (&[0, 1, 0, 2], 2),
        (&[0, 1, 4], 2),
        (&[0, 1, 2, 3], 4),
    ] {
        let q = Queue::new(Policy::Fair);
        for &i in ids {
            drop(offer(&q, i));
        }
        let state = q.state.lock().unwrap();
        let now = state.pending[0].admitted;
        assert_eq!(q.policy.decide(&state, now), Seal(n));
    }
    let q = Queue::new(Policy::Fair);
    let a = offer(&q, 0);
    let b = offer(&q, 1);
    let c = offer(&q, 2);
    let now = q.state.lock().unwrap().pending[0].admitted;
    let until = now + BURST_WINDOW;
    let decide = |t| q.policy.decide(&q.state.lock().unwrap(), t);
    assert_eq!(decide(now), WaitUntil(until));
    assert_eq!(decide(now + BURST_WINDOW / 2), WaitUntil(until));
    assert_eq!(decide(until), Seal(3));
    q.state.lock().unwrap().pending[2].deadline = until;
    assert_eq!(decide(now), Seal(3));
    assert!(c.cancel());
    assert_eq!(decide(now), WaitUntil(until));
    assert!(b.cancel());
    assert_eq!(decide(now), Seal(1));
    let _extra = offer(&q, 3);
    q.close();
    assert_eq!(decide(now), Seal(2));
    assert!(a.cancel());
}

#[test]
fn no_barging_on_vacant_slots_and_abandoned_waiters_release_their_place() {
    let q = Queue::new(Policy::Fair);
    let _initial = fill(&q);
    let head = begin(&q, 4);
    let a = begin(&q, 0);
    let removed = begin(&q, 4);
    let abandoned = begin(&q, 4);
    let b = begin(&q, 1);
    let cancel = head.cancellation();
    assert!(removed.cancellation()());
    assert!(matches!(removed.wait(), Err(Failure::Cancelled)));
    drop(abandoned);
    // Even with four free slots a late caller cannot skip older producers.
    assert_eq!(q.take().unwrap().1.len(), 4);
    let last = begin(&q, 2);
    assert!(matches!(last, admission::Admission::Blocked(..)));
    thread::scope(|s| {
        let last = s.spawn(|| last.wait().unwrap());
        let b = s.spawn(|| b.wait().unwrap());
        let a = s.spawn(|| a.wait().unwrap());
        assert!(cancel());
        assert!(!cancel());
        assert!(matches!(head.wait(), Err(Failure::Cancelled)));
        for (rank, t) in [a, b, last].into_iter().enumerate() {
            let ticket = t.join().unwrap();
            assert_eq!(ticket.id, CAPACITY as u64 + rank as u64);
            assert_eq!(ticket.other_admissions, rank as u64);
        }
    });
    let state = q.state.lock().unwrap();
    assert!(state.waiters.is_empty());
    assert_eq!(state.pending.len(), CAPACITY - 1);
}

#[test]
fn expired_head_cannot_pin_a_slot_or_issue_a_sync() {
    let q = Queue::new(Policy::Fair);
    let _initial = fill(&q);
    let old = q
        .begin(write(4), Instant::now() + Duration::from_millis(50))
        .unwrap();
    let follower = begin(&q, 0);
    // Keep the first producer descheduled. The follower must retire it.
    let mut sim = Simulator::reopen(seed());
    thread::scope(|s| {
        let service = s.spawn(|| serve(&q, &mut sim));
        let after = follower.wait().unwrap();
        assert_eq!(after.other_admissions, 0);
        assert!(matches!(old.wait(), Err(Failure::Expired)));
        q.close();
        service.join().unwrap().unwrap();
        assert_eq!(once(after.ack).unwrap().width, 1);
        once(after.drained).unwrap();
    });
    assert_eq!(
        sim.trace().iter().filter(|&&op| op == Flush).count(),
        1 + 3 * 4
    );
    verify(sim.into_durable(), 4);
}

#[test]
fn cancellation_key_survives_promotion_until_seal() {
    let q = Queue::new(Policy::Fair);
    let old = fill(&q);
    let blocked = begin(&q, 4);
    let cancel = blocked.cancellation();
    assert!(old[0].cancel());
    let ticket = blocked.wait().unwrap();
    assert!(cancel());
    assert!(!cancel());
    rejected(ticket, Failure::Cancelled);
    let next = begin(&q, 0);
    let too_late = next.cancellation();
    let accepted = next.wait().unwrap();
    let waiting = begin(&q, 4);
    q.close();
    assert!(matches!(waiting.wait(), Err(Failure::Closed)));
    let mut sim = Simulator::reopen(seed());
    serve(&q, &mut sim).unwrap();
    assert!(!too_late());
    once(accepted.ack).unwrap();
    once(accepted.drained).unwrap();
    assert_eq!(sim.trace().iter().filter(|&&op| op == Flush).count(), 9);
    verify(sim.into_durable(), 4);
}

// Pause an actual install flush after the non-sync publication reply.
// The timeout also detects a queue mutex held through storage I/O.
struct Held {
    sim: Simulator,
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<bool>,
}
impl ReadBlocks for Held {
    type Error = SimError;
    fn capacity(&mut self) -> std::result::Result<u64, SimError> {
        self.sim.capacity()
    }
    fn read(&mut self, b: u64, to: &mut Block) -> std::result::Result<(), SimError> {
        self.sim.read(b, to)
    }
}
impl BlockDevice for Held {
    fn write(&mut self, b: u64, data: &Block) -> std::result::Result<(), SimError> {
        self.sim.write(b, data)
    }
    fn flush(&mut self) -> std::result::Result<(), SimError> {
        self.sim.flush()
    }
    fn flush_for(&mut self, phase: Phase) -> std::result::Result<(), SimError> {
        if phase == Phase::Install {
            self.entered.send(()).unwrap();
            if self.release.recv_timeout(LIMIT).unwrap() {
                return Err(SimError::InjectedIo);
            }
        }
        self.flush()
    }
}

#[test]
fn shutdown_or_drain_error_releases_waiters_but_preserves_publication() {
    for failed in [false, true] {
        let q = Queue::new(Policy::Fair);
        let (entered, rx) = mpsc::channel();
        let (tx, release) = mpsc::channel();
        let mut device = Held {
            sim: Simulator::reopen(seed()),
            entered,
            release,
        };
        let active = offer(&q, 0);
        thread::scope(|s| {
            let service = s.spawn(|| serve(&q, &mut device));
            rx.recv_timeout(LIMIT).unwrap();
            assert!(!active.cancel());
            assert_eq!(active.ack.try_recv().unwrap().unwrap().width, 1);
            let queued = fill(&q);
            let waiting = begin(&q, 4);
            let waiter = s.spawn(|| waiting.wait());
            let cause = Cause::CommittedDrain;
            let reason = if failed {
                tx.send(true).unwrap();
                Failure::NotSubmitted(cause)
            } else {
                q.shutdown();
                Failure::Closed
            };
            assert_eq!(waiter.join().unwrap().err(), Some(reason));
            assert_eq!(
                q.submit(write(5), Instant::now() + LIMIT).err(),
                Some(reason)
            );
            if !failed {
                assert_eq!(active.drained.try_recv(), Err(TryRecvError::Empty));
                tx.send(false).unwrap();
            }
            assert_eq!(service.join().unwrap().err(), failed.then_some(cause));
            assert!(matches!(
                active.ack.try_recv(),
                Err(TryRecvError::Disconnected)
            ));
            for ticket in queued {
                rejected(ticket, reason);
            }
            assert_eq!(
                once(active.drained).err(),
                failed.then_some(Failure::Group(cause))
            );
        });
        verify(device.sim.into_durable(), 1);
    }
}

#[test]
fn unequal_producers_keep_registration_order_under_pressure() {
    let q = Queue::new(Policy::Fair);
    let _initial = fill(&q);
    let mut sim = Simulator::reopen(seed());
    thread::scope(|s| {
        let mut producers = Vec::new();
        for (lane, n) in [64, 17, 5, 2].into_iter().enumerate() {
            let first = begin(&q, lane);
            let q = &q;
            producers.push(s.spawn(move || {
                let mut tickets = vec![first.wait().unwrap()];
                for _ in 1..n {
                    tickets.push(offer(q, lane));
                }
                for ticket in tickets {
                    assert_eq!(ticket.arrival, ticket.id);
                    assert!(ticket.other_admissions < 4);
                    once_after_service(ticket);
                }
            }));
        }
        let service = s.spawn(|| serve(&q, &mut sim));
        let results: Vec<_> = producers.into_iter().map(|p| p.join()).collect();
        q.close();
        for result in results {
            result.unwrap();
        }
        service.join().unwrap().unwrap();
    });
    verify(sim.into_durable(), 4);
}

fn once_after_service(ticket: Ticket<'_>) {
    let ack = ticket.ack.recv_timeout(LIMIT).unwrap().unwrap();
    let drain = ticket.drained.recv_timeout(LIMIT).unwrap().unwrap();
    assert!(ack.at <= drain);
}

#[test]
fn every_fair_width_respects_the_restart_and_reply_contract() {
    let cases = (1..=MAX_GROUP)
        .map(|n| matrix(Policy::Fair, n))
        .sum::<usize>();
    assert_eq!(cases, 1048);
}
