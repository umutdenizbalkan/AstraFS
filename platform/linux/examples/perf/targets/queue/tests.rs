// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

mod fair;
use super::*;
use astrafs_core::{
    BLOCK_SIZE as B, InodeId, RecoveryError,
    fs::Access,
    journal::{JournalState, RecordError},
};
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

fn serve<D: BlockDevice>(q: &Queue, sim: &mut D) -> std::result::Result<(), Cause>
where
    D::Error: std::fmt::Debug,
{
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
fn ready_seals_only_the_legal_prefix_without_a_timer() {
    // Drive the actual decision at admission time. Elapsed wall-clock
    // assertions could let an accidental batching delay pass unnoticed.
    for (ids, expected) in [
        (&[0][..], 1),
        (&[0, 1], 2),
        (&[0, 1, 2], 3),
        (&[0, 1, 2, 3, 5], 4),
        (&[4, 0, 1], 1),
        (&[0, 1, 4, 2], 2),
        (&[0, 1, 0, 2], 2),
        (&[0, 1, 2, 1, 3], 3),
    ] {
        let q = Queue::new(Policy::Ready);
        for &i in ids {
            drop(offer(&q, i));
        }
        let state = q.state.lock().unwrap();
        let now = state.pending[0].admitted;
        assert_eq!(Policy::Ready.decide(&state, now), Decision::Seal(expected));
        assert_eq!(Policy::Single.decide(&state, now), Decision::Seal(1));
        if expected == ids.len() && expected < MAX_GROUP {
            assert_eq!(
                Policy::Fixed.decide(&state, now),
                Decision::WaitUntil(now + WINDOW)
            );
            assert_eq!(
                Policy::Fixed.decide(&state, now + WINDOW),
                Decision::Seal(expected)
            );
        }
        drop(state);
        let (_, group) = q.take().unwrap();
        assert_eq!(group.len(), expected);
        for (request, &index) in group.iter().zip(ids) {
            assert_eq!(request.write.offset, (index * B) as u64);
        }
    }
}

#[test]
fn admission_expiry_cancel_and_close() {
    for policy in [Policy::Fixed, Policy::Ready, Policy::Fair] {
        let q = Queue::new(policy);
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
}

#[test]
fn cancelled_and_expired_members_never_reach_the_journal() {
    for policy in [Policy::Fixed, Policy::Ready, Policy::Fair] {
        let q = Queue::new(policy);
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
}

#[test]
fn same_block_splits_and_receiver_loss_does_not_cancel() {
    for policy in [Policy::Fixed, Policy::Ready, Policy::Fair] {
        let q = Queue::new(policy);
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
}

#[test]
fn cancellation_races_with_seal() {
    for policy in [Policy::Fixed, Policy::Ready, Policy::Fair] {
        for _ in 0..32 {
            let q = Queue::new(policy);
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
                assert_eq!(requests[0].arrival, ticket.arrival);
                assert!(!ticket.cancel());
            } else {
                rejected(ticket, Failure::Cancelled);
            }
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

// One legal prefix, a synchronous singleton and a trailing request.
// Observe both notifications for every caller, including unsubmitted work.
fn exercise(sim: &mut Simulator, policy: Policy, width: usize, failed: Option<(usize, Cause)>) {
    let q = Queue::new(policy);
    let tickets: Vec<_> = (0..width + 2)
        .map(|i| {
            let request = Write {
                sync: i == width,
                ..write(i)
            };
            q.submit(request, Instant::now() + Duration::from_secs(30))
                .unwrap()
        })
        .collect();
    q.close();
    assert_eq!(serve(&q, sim), failed.map_or(Ok(()), |(_, c)| Err(c)));
    let mut first = None;
    let mut previous = None;
    for (i, ticket) in tickets.into_iter().enumerate() {
        let group = (i + 1).saturating_sub(width);
        let mut drain_error = None;
        if let Some((failed_group, cause)) = failed {
            if group > failed_group {
                rejected(ticket, Failure::NotSubmitted(cause));
                continue;
            }
            if group == failed_group {
                if cause == Cause::CommittedDrain && i != width {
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
        assert_eq!(ack.width, if i < width { width } else { 1 });
        assert!(ack.admitted <= ack.sealed && ack.sealed <= ack.at);
        if i >= width {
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

fn refuse(image: Image) {
    // Reversed control tags cannot be interpreted as a strict prefix.
    let mut w = Workspace::default();
    let mut sim = Simulator::reopen(image.clone());
    assert!(matches!(
        w.fsck(&mut sim).unwrap_err().source,
        RecoveryError::Journal(JournalError::InvalidRecord(RecordError::Conflict))
    ));
    for _ in 0..2 {
        assert!(matches!(
            w.reopen(&mut sim),
            Err(FileError::Journal(JournalError::InvalidRecord(
                RecordError::Conflict
            )))
        ));
    }
    assert!(
        sim.trace()
            .iter()
            .all(|op| matches!(op, Operation::Read(_) | Operation::Capacity))
    );
    assert_eq!(sim.into_durable(), image);
}

fn matrix(policy: Policy, width: usize) -> usize {
    let base = seed();
    let mut good = Simulator::reopen(base.clone());
    exercise(&mut good, policy, width, None);
    let trace = good.trace().to_vec();
    verify(good.into_durable(), width + 2);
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
        let mut check = |mut sim: Simulator, complete: bool, reverse: bool| {
            exercise(&mut sim, policy, width, Some((group, cause)));
            let stable = sim.into_durable();
            if reverse && (at == point || at == checkpoint[group]) {
                refuse(stable);
            } else {
                // Predict old, pending redo or installed from the schedule,
                // independently of what recovery actually selects.
                let published = at > point || (at + 1 >= point && complete);
                let installed = at > checkpoint[group] || (at + 1 >= checkpoint[group] && complete);
                let redo = published && !installed;
                let report = Workspace::default()
                    .fsck(&mut Simulator::reopen(stable.clone()))
                    .unwrap();
                assert_eq!(
                    matches!(report.inspection.state, JournalState::Committed { .. }),
                    redo
                );
                let committed = group + usize::from(published);
                verify(stable, [0, width, width + 1, width + 2][committed]);
            }
            cases += 1;
        };
        for edge in [Edge::Before, Edge::After] {
            for fault in [Fault::Io(edge), Fault::PowerCut(edge)] {
                let mut sim = Simulator::reopen(base.clone());
                sim.inject_at(at, fault).unwrap();
                check(sim, *op == Flush && edge == Edge::After, false);
            }
        }
        if *op == Flush {
            for mask in [0, 0x55, 0xff]
                .into_iter()
                .chain(matches!(policy, Policy::Ready | Policy::Fair).then_some(0xaa))
            {
                let mut sim = Simulator::reopen(base.clone());
                let sectors: Vec<_> = pending.iter().map(|&b| (b, mask)).collect();
                sim.inject_flush_cut_at(at, &sectors).unwrap();
                check(sim, mask == 0xff, mask == 0xaa);
            }
            pending.clear();
        } else {
            for n in [0, 1, 512, 2048, B - 1, B] {
                let mut sim = Simulator::reopen(base.clone());
                sim.inject_at(at, Fault::Tear(n)).unwrap();
                check(sim, n == B, false);
            }
        }
    }
    cases
}

#[test]
fn queued_publication_sync_and_drain_faults() {
    assert_eq!(matrix(Policy::Fixed, 4), 278);
    assert_eq!(matrix(Policy::Single, 1), 218);
}

#[test]
fn ready_faults_at_every_prefix_width() {
    let cases = (1..=MAX_GROUP)
        .map(|width| matrix(Policy::Ready, width))
        .sum::<usize>();
    assert_eq!(cases, 1048);
    eprintln!("PERF4 verified {cases} ready-only queue interruptions");
}
