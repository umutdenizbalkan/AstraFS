// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::*;
use astrafs_core::{BLOCK_SIZE as B, InodeId, fs::Access};
use astrafs_linux::Workspace;
use astrafs_simulator::{
    Edge, Fault, Image,
    Operation::{self, Flush},
    Simulator,
};
use std::sync::mpsc::TryRecvError;

fn seed() -> Image {
    let mut sim = Simulator::new(96).unwrap();
    let mut w = Workspace::default();
    w.format_incremental(&mut sim, [9; 16]).unwrap();
    let mut fs = w.reopen(&mut sim).unwrap();
    let h = fs
        .create(InodeId::ROOT, b"stream", Access::ReadWrite)
        .unwrap();
    fs.write_at(h, 0, &[0x11; B * 6]).unwrap();
    sim.into_durable()
}

fn serve(q: &Queue, sim: &mut Simulator) -> std::result::Result<(), Cause> {
    let mut w = Workspace::default();
    let mut fs = w.reopen(sim).unwrap();
    let file = fs
        .open(InodeId::ROOT, b"stream", Access::ReadWrite)
        .unwrap();
    q.serve(&mut fs, file)
}

fn write(i: usize) -> Write {
    Write {
        offset: (i * B) as u64,
        bytes: Box::new([0x20 + i as u8; B]),
        sync: i == 4,
    }
}

fn offer(q: &Queue, i: usize) -> Ticket<'_> {
    q.submit(write(i), Instant::now() + Duration::from_secs(30))
        .unwrap()
}

fn once<T>(rx: Receiver<Result<T>>) -> Result<T> {
    let message = rx.try_recv().unwrap();
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    message
}

fn rejected(ticket: Ticket<'_>, reason: Failure) {
    assert_eq!(once(ticket.ack).unwrap_err(), reason);
    assert_eq!(once(ticket.drained).unwrap_err(), reason);
}

#[test]
fn admission_expiry_cancel_and_close() {
    let q = Queue::new(4, WINDOW);
    let mut pending: Vec<_> = (0..CAPACITY).map(|i| offer(&q, i)).collect();
    assert!(matches!(
        q.submit(write(0), Instant::now() + Duration::from_millis(1)),
        Err(Failure::Expired)
    ));
    let removed = pending.remove(1);
    assert!(removed.cancel());
    assert!(!removed.cancel());
    rejected(removed, Failure::Cancelled);
    pending.push(offer(&q, 0));
    q.state.lock().unwrap().pending[0].deadline = Instant::now();
    q.close();
    assert!(matches!(
        q.submit(write(0), Instant::now() + WINDOW),
        Err(Failure::Closed)
    ));
    let (_, group) = q.take().unwrap();
    rejected(pending.remove(0), Failure::Expired);
    assert_eq!(group.len(), 2);
    assert_eq!(group[0].write.offset, 2 * B as u64);
    assert!(!pending[0].cancel());
    q.stop(Cause::CommittedDrain);
    for ticket in pending.into_iter().skip(2) {
        rejected(ticket, Failure::NotSubmitted(Cause::CommittedDrain));
    }
    assert!(q.take().is_none());
}

#[test]
fn cancelled_and_expired_members_never_reach_the_journal() {
    let q = Queue::new(4, WINDOW);
    let first = offer(&q, 0);
    let cancelled = offer(&q, 2);
    let expired = offer(&q, 4);
    let last = offer(&q, 1);
    assert!(cancelled.cancel());
    q.state.lock().unwrap().pending[1].deadline = Instant::now();
    q.close();

    let mut sim = Simulator::reopen(seed());
    serve(&q, &mut sim).unwrap();
    rejected(cancelled, Failure::Cancelled);
    rejected(expired, Failure::Expired);
    let ack = once(first.ack).unwrap();
    assert_eq!(ack.width, 2);
    assert_eq!(ack.sequence, once(last.ack).unwrap().sequence);
    assert_eq!(once(first.drained).unwrap(), once(last.drained).unwrap());
    // The rejected sync did not add a caller fence. Only reopen + one commit.
    assert_eq!(sim.trace().iter().filter(|&&op| op == Flush).count(), 5);
    verify(sim.into_durable(), 2);
}

#[test]
fn same_block_splits_and_receiver_loss_does_not_cancel() {
    let q = Queue::new(4, WINDOW);
    drop(offer(&q, 0));
    let later = offer(&q, 0);
    let other = offer(&q, 1);
    q.close();
    let mut sim = Simulator::reopen(seed());
    serve(&q, &mut sim).unwrap();
    let second = once(later.ack).unwrap();
    assert_eq!(second.width, 2);
    assert_eq!(second.sequence, once(other.ack).unwrap().sequence);
    assert_eq!(
        sim.trace()
            .iter()
            .filter(|op| **op == Operation::Write(3))
            .count(),
        2
    );
    verify(sim.into_durable(), 2);
}

#[test]
fn cancellation_races_with_seal() {
    for _ in 0..32 {
        let q = Queue::new(4, WINDOW);
        let ticket = offer(&q, 0);
        q.close();
        let group = std::thread::scope(|s| {
            let worker = s.spawn(|| q.take());
            let won = ticket.cancel();
            let result = worker.join().unwrap();
            assert_eq!(won, result.is_none());
            result
        });
        if let Some((_, requests)) = group {
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].id, ticket.id);
            assert!(!ticket.cancel());
        } else {
            rejected(ticket, Failure::Cancelled);
        }
    }
}

fn verify(mut image: Image, changed: usize) {
    let mut w = Workspace::default();
    w.fsck(&mut Simulator::reopen(image.clone())).unwrap();
    for pass in 0..2 {
        let mut sim = Simulator::reopen(image);
        let mut fs = w.reopen(&mut sim).unwrap();
        let h = fs.open(InodeId::ROOT, b"stream", Access::Read).unwrap();
        for i in 0..6 {
            let mut block = [0; B];
            assert_eq!(fs.read(h, &mut block).unwrap(), B);
            assert_eq!(
                block,
                if i < changed {
                    *write(i).bytes
                } else {
                    [0x11; B]
                }
            );
        }
        if pass == 1 {
            assert!(
                sim.trace()
                    .iter()
                    .all(|o| matches!(o, Operation::Read(_) | Operation::Capacity))
            );
        }
        image = sim.into_durable();
    }
}

// The FIFO has a group of four, a synchronous singleton and a trailing
// request. Observe both notifications for each of the six callers.
fn exercise(sim: &mut Simulator, failed: Option<(usize, Cause)>) {
    let q = Queue::new(4, WINDOW);
    let tickets: Vec<_> = (0..6).map(|i| offer(&q, i)).collect();
    q.close();
    assert_eq!(serve(&q, sim), failed.map_or(Ok(()), |(_, c)| Err(c)));
    let mut first = None;
    let mut previous = None;
    for (i, ticket) in tickets.into_iter().enumerate() {
        let group = i.saturating_sub(3);
        let mut drain_error = None;
        if let Some((failed_group, cause)) = failed {
            if group > failed_group {
                rejected(ticket, Failure::NotSubmitted(cause));
                continue;
            }
            if group == failed_group {
                if cause == Cause::CommittedDrain && i != 4 {
                    drain_error = Some(Failure::Group(cause));
                } else {
                    rejected(ticket, Failure::Group(cause));
                    continue;
                }
            }
        }
        let ack = once(ticket.ack).unwrap();
        let seq = *first.get_or_insert(ack.sequence);
        assert_eq!(ack.sequence, seq + group as u64);
        assert_eq!(ack.width, if i < 4 { 4 } else { 1 });
        assert!(ack.admitted <= ack.sealed && ack.sealed <= ack.at);
        if i >= 4 {
            assert!(previous.unwrap() <= ack.sealed);
        }
        let done = once(ticket.drained);
        assert_eq!(done.err(), drain_error);
        if let Ok(at) = done {
            assert!(ack.at <= at);
            previous = Some(at);
        }
    }
    if let Some((_, cause)) = failed {
        assert!(
            matches!(q.submit(write(0),Instant::now()+WINDOW),Err(Failure::NotSubmitted(c)) if c==cause)
        );
    }
}

#[test]
fn queued_publication_sync_and_drain_faults() {
    let base = seed();
    let mut good = Simulator::reopen(base.clone());
    exercise(&mut good, None);
    let trace = good.trace().to_vec();
    verify(good.into_durable(), 6);
    let barriers = |block| {
        trace
            .iter()
            .enumerate()
            .filter_map(|(at, op)| (*op == Operation::Write(block)).then_some(at + 1))
            .collect::<Vec<_>>()
    };
    let publish = barriers(3);
    let checkpoint = barriers(2);
    assert_eq!((publish.len(), checkpoint.len()), (3, 3));
    let caller = checkpoint[1] + 1;
    assert_eq!(trace[caller], Flush);
    assert_eq!(trace.iter().filter(|&&op| op == Flush).count(), 14);
    let mut pending = Vec::new();
    let mut cases = 0;
    for (at, op) in trace.iter().enumerate() {
        match *op {
            Operation::Write(block) => pending.push(block),
            Flush => {}
            _ => continue,
        }
        let group = usize::from(at > checkpoint[0]) + usize::from(at > caller);
        let point = publish[group];
        assert_eq!(trace[point], Flush);
        let cause = if at == caller {
            Cause::CallerSync
        } else if at + 1 < point {
            Cause::BeforePublish
        } else if at <= point {
            Cause::PublicationUnknown
        } else {
            Cause::CommittedDrain
        };
        let mut check = |mut sim: Simulator, persisted: bool| {
            exercise(&mut sim, Some((group, cause)));
            let committed = group + usize::from(at > point || persisted);
            verify(sim.into_durable(), [0, 4, 5, 6][committed]);
            cases += 1;
        };
        for edge in [Edge::Before, Edge::After] {
            for fault in [Fault::Io(edge), Fault::PowerCut(edge)] {
                let mut sim = Simulator::reopen(base.clone());
                sim.inject_at(at, fault).unwrap();
                check(sim, at == point && edge == Edge::After);
            }
        }
        if *op == Flush {
            for mask in [0, 0x55, 0xff] {
                let mut sim = Simulator::reopen(base.clone());
                let sectors: Vec<_> = pending.iter().map(|&b| (b, mask)).collect();
                sim.inject_flush_cut_at(at, &sectors).unwrap();
                check(sim, at == point && mask == 0xff);
            }
            pending.clear();
        } else {
            for n in [0, 1, 512, 2048, B - 1, B] {
                let mut sim = Simulator::reopen(base.clone());
                sim.inject_at(at, Fault::Tear(n)).unwrap();
                check(sim, at + 1 == point && n == B);
            }
        }
    }
    assert_eq!(cases, 278);
    eprintln!("PERF3 verified {cases} queue interruptions");
}
