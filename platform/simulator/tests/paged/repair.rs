// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Repair a disposable durable clone and compare it to an independent oracle.
use super::*;
use journal::repair::{Action, Buffers, Change, Error as RepairError, Refusal, Report};

const REPLAY: Action = Action::Replay { group: Some(2) };
const CATALOG: Action = Action::Catalog { group: Some(2) };

fn buffers<'a>(p: &'a mut Pool, spare: &'a mut Block) -> Buffers<'a> {
    Buffers {
        scratch: &mut p.scratch,
        spare,
        images: &mut p.images,
        storage: p.banks[0].storage(),
        limits: RecoveryLimits::default(),
    }
}

fn apply<D: BlockDevice>(sim: &mut D, action: Action) -> Result<Report, RepairError<D::Error>> {
    buffers(&mut pool(), &mut ZERO.clone()).apply(sim, action)
}

fn reject(image: &Image, action: Action) -> RepairError<SimError> {
    let mut sim = Simulator::reopen(image.clone());
    let err = apply(&mut sim, action).unwrap_err();
    reads_only(&sim);
    assert_eq!(sim.into_durable(), *image);
    err
}

fn retry(image: Image, action: Action, expected: &Image) {
    let mut next = Simulator::reopen(image);
    apply(&mut next, action).unwrap();
    assert_eq!(next.into_durable(), *expected);
    let mut again = Simulator::reopen(expected.clone());
    assert_eq!(apply(&mut again, action).unwrap().change, Change::Unchanged);
    reads_only(&again);
    assert_eq!(again.into_durable(), *expected);
}

fn matrix(source: &Image, expected: &Image, action: Action, writes: &[Operation]) {
    let mut preview = Simulator::reopen(source.clone());
    let plan = buffers(&mut pool(), &mut ZERO.clone())
        .preview(&mut preview, action)
        .unwrap();
    reads_only(&preview);
    assert_eq!(preview.into_durable(), *source);
    let mut reference = Simulator::reopen(source.clone());
    let done = apply(&mut reference, action).unwrap();
    assert_eq!(done.change, plan.change);
    assert_ne!(done.change, Change::Unchanged);
    let trace = reference.trace().to_vec();
    assert_eq!(reference.into_durable(), *expected);
    assert_eq!(
        trace
            .iter()
            .copied()
            .filter(|op| matches!(op, Write(_) | Flush))
            .collect::<Vec<_>>(),
        writes
    );
    for (at, op) in trace.iter().enumerate() {
        let mut faults = vec![
            Fault::Io(Edge::Before),
            Fault::Io(Edge::After),
            Fault::PowerCut(Edge::Before),
            Fault::PowerCut(Edge::After),
        ];
        if matches!(op, Write(_)) {
            faults.extend([0, 1, 512, 2048, B - 1, B].map(Fault::Tear));
        }
        for fault in faults {
            let mut sim = Simulator::reopen(source.clone());
            sim.inject_at(at, fault).unwrap();
            assert!(
                apply(&mut sim, action).is_err(),
                "{action:?} op {at} {fault:?}"
            );
            retry(sim.into_durable(), action, expected);
        }
    }
}

#[test]
fn cuts_errors_and_torn_writes_converge_and_repetition_issues_no_mutations() {
    let clean = seed();
    let header = changed_block(&clean, 0, |b| *b = ZERO);
    matrix(&header, &clean, Action::Header, &[Flush, Write(0), Flush]);
    let page = changed_block(&clean, 35, |b| *b = ZERO);
    matrix(&page, &clean, CATALOG, &[Flush, Write(35), Flush]);
    let source = pending(&clean, 2);
    let mut ordinary = Simulator::reopen(clean.clone());
    write(&mut ordinary, 2).unwrap();
    let expected = ordinary.into_durable();
    matrix(
        &source,
        &expected,
        REPLAY,
        &[
            Flush,
            Write(39),
            Write(35),
            Write(34),
            Flush,
            Write(24),
            Flush,
        ],
    );
    verified(&clean, expected, true);
}

#[test]
fn repeated_partial_home_flushes_then_a_torn_checkpoint_keep_redo_authoritative() {
    let clean = seed();
    let mut expected = Simulator::reopen(clean.clone());
    write(&mut expected, 2).unwrap();
    let expected = expected.into_durable();
    let mut image = pending(&clean, 2);
    let mut normal = Simulator::reopen(image.clone());
    apply(&mut normal, REPLAY).unwrap();
    let flushes: Vec<_> = normal
        .trace()
        .iter()
        .enumerate()
        .filter_map(|(i, op)| (*op == Flush).then_some(i))
        .collect();
    for (at, masks) in [
        (flushes[1], vec![(34, 0xff), (35, 0x81), (39, 0x55)]),
        (flushes[1], vec![(35, 0x3e), (39, 0x0f)]),
        (flushes[2], vec![(24, 0x01)]),
    ] {
        let mut sim = Simulator::reopen(image);
        sim.inject_flush_cut_at(at, &masks).unwrap();
        assert!(apply(&mut sim, REPLAY).is_err());
        image = sim.into_durable();
        let r = check(&image).unwrap()[1];
        assert!(matches!(
            r.inspection.state,
            JournalState::Committed { sequence: 3, .. }
        ));
        assert_eq!(r.torn_control, (at == flushes[2]).then_some(24));
    }
    retry(image, REPLAY, &expected);
}

#[test]
fn reusable_payload_is_evidence_only_for_the_bound_current_home() {
    let clean = seed();
    let lost = changed_block(&clean, 35, |b| b[200] ^= 1);
    let two = changed_block(&lost, 34, |b| b[172] ^= 1);
    assert_eq!(
        reject(&two, CATALOG),
        RepairError::Refused(Refusal::MultipleDamagedHomes)
    );
    // A different generation is internally checksummed but stale.
    let old = block(&mut Simulator::reopen(initial()), 35);
    let stale = changed_block(&lost, 26, |b| *b = old);
    assert_eq!(
        reject(&stale, CATALOG),
        RepairError::Refused(Refusal::MissingReplacement)
    );
    let torn = changed_block(&lost, 25, |b| b[0] ^= 0xff);
    assert_eq!(
        reject(&torn, CATALOG),
        RepairError::Refused(Refusal::TornDescriptor)
    );
    let corrupt = changed_block(&lost, 25, |b| b[90] ^= 1);
    assert!(matches!(reject(&corrupt, CATALOG), RepairError::Check(_)));
    // A data-only successor does not certify inherited catalog slots.
    let mut sim = Simulator::reopen(clean);
    write(&mut sim, 2).unwrap();
    write(&mut sim, 2).unwrap();
    let missing = changed_block(&sim.into_durable(), 34, |b| *b = ZERO);
    assert!(matches!(reject(&missing, CATALOG), RepairError::Check(_)));
}

#[test]
fn corruption_or_limit_failure_in_another_group_prevents_all_writes() {
    let source = seed();
    for (image, action) in [
        (changed_block(&source, 1, |b| b[1] ^= 1), Action::Header),
        (changed_block(&source, 34, |b| *b = ZERO), CATALOG),
        (pending(&source, 2), REPLAY),
    ] {
        let bad = changed_block(&image, 55, |b| *b = ZERO);
        assert!(matches!(
            reject(&bad, action),
            RepairError::Check(CheckError { group: Some(3), .. })
        ));
        let mut sim = Simulator::reopen(pending(&image, 3));
        let mut p = pool();
        let mut spare = ZERO;
        let mut limited = buffers(&mut p, &mut spare);
        limited.limits.redo_images = 0;
        assert!(
            matches!(limited.apply(&mut sim,action),Err(RepairError::Check(e)) if e.kind() == journal::CheckFailure::ResourceLimit)
        );
        reads_only(&sim);
    }
}

#[test]
fn each_action_leaves_other_pending_groups_and_shared_header_for_explicit_consent() {
    let source = pending(&pending(&seed(), 2), 3);
    let mut sim = Simulator::reopen(changed_block(&source, 1, |b| b[100] ^= 1));
    let done = apply(&mut sim, REPLAY).unwrap();
    assert_eq!(done.pending_groups, 1);
    assert!(matches!(done.volume.redundancy, Redundancy::Degraded(_)));
    assert!(
        sim.trace()
            .iter()
            .all(|op| !matches!(op,Write(n) if !MID.contains(n)))
    );
    let header = apply(&mut sim, Action::Header).unwrap();
    assert_eq!(header.pending_groups, 1);
    assert_eq!(header.volume.redundancy, Redundancy::Both);
    let last = apply(&mut sim, Action::Replay { group: Some(3) }).unwrap();
    assert_eq!(last.pending_groups, 0);
    let checked = check(&sim.into_durable()).unwrap();
    assert_eq!(
        checked[2].inspection.state,
        JournalState::Clean { sequence: 4 }
    );
    assert_eq!(checked[2].inspection.metadata_generation, 3);
}

struct LostWrite {
    sim: Simulator,
    ignore: u64,
}

impl ReadBlocks for LostWrite {
    type Error = SimError;
    fn capacity(&mut self) -> Result<u64, SimError> {
        self.sim.capacity()
    }
    fn read(&mut self, n: u64, b: &mut Block) -> Result<(), SimError> {
        self.sim.read(n, b)
    }
}

impl BlockDevice for LostWrite {
    fn write(&mut self, n: u64, b: &Block) -> Result<(), SimError> {
        if n == self.ignore {
            Ok(())
        } else {
            self.sim.write(n, b)
        }
    }
    fn flush(&mut self) -> Result<(), SimError> {
        self.sim.flush()
    }
}

#[test]
fn readback_catches_lost_writes_including_file_data_before_checkpoint() {
    let clean = seed();
    let source = pending(&clean, 2);
    for (image, action, ignore) in [
        (changed_block(&clean, 0, |b| *b = ZERO), Action::Header, 0),
        (changed_block(&clean, 34, |b| *b = ZERO), CATALOG, 34),
        (source.clone(), REPLAY, 39),
        (source.clone(), REPLAY, 35),
        (source, REPLAY, 24),
    ] {
        let mut d = LostWrite {
            sim: Simulator::reopen(image),
            ignore,
        };
        let err = apply(&mut d, action).unwrap_err();
        assert_eq!(
            err,
            RepairError::VerificationFailed {
                block: Some(ignore)
            }
        );
        assert!(!d.sim.trace().contains(&Write(24)));
        if action == REPLAY {
            assert!(matches!(
                check(&d.sim.into_durable()).unwrap()[1].inspection.state,
                JournalState::Committed { .. }
            ));
        }
    }
}

#[test]
fn ambiguous_control_or_bad_active_payload_is_never_salvaged() {
    let source = pending(&seed(), 2);
    // Matching end tags with a broken CRC do not establish a prefix tear.
    for n in [24, 25, 26, 27, 28] {
        let lost = changed_block(&source, n, |b| b[83] ^= 1);
        assert!(matches!(reject(&lost, REPLAY), RepairError::Check(_)));
    }
    let clean = seed();
    let torn = changed_block(&clean, 25, |b| b[0] ^= 0xff);
    let mut sim = Simulator::reopen(torn);
    let report = apply(&mut sim, REPLAY).unwrap();
    assert_eq!(report.change, Change::Unchanged);
    assert_eq!(report.torn_controls, 1);
    reads_only(&sim);
}
