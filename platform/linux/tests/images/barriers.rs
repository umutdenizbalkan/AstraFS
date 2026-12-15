// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Executable permitted restart views for the current single-slot journal.
//! Derive the expected view from the cut, never from the decoded controls.
use super::*;
use astrafs_core::{
    fs::FileError,
    journal::{JournalError, Phase, RecordError},
};
use astrafs_simulator::{Edge, Fault, Operation, SimError};

const OLD: [u8; 4 * B] = [0x24; 4 * B];
const NEW: [Block; 4] = [[1; B], [2; B], [3; B], [4; B]];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Old,
    Redo,
    Installed,
    Refuse,
}

#[derive(Debug, Clone, Copy)]
enum Cut {
    Full(Fault),
    Sectors(u8),
}

fn expected(phase: Phase, cut: Cut) -> View {
    // With this descriptor only the first and last sectors change.
    // Last-new, first-old is the reverse of a permitted prefix tear.
    if matches!(phase, Phase::Publish | Phase::Checkpoint) && matches!(cut, Cut::Sectors(0xaa)) {
        return View::Refuse;
    }
    let complete = matches!(
        cut,
        Cut::Full(Fault::Io(Edge::After) | Fault::PowerCut(Edge::After))
    );
    match phase {
        Phase::Fence | Phase::Log => View::Old,
        Phase::Publish if !complete => View::Old,
        Phase::Publish | Phase::Install => View::Redo,
        Phase::Checkpoint if !complete => View::Redo,
        Phase::Checkpoint | Phase::Sync => View::Installed,
        _ => unreachable!(),
    }
}

#[derive(Clone, Copy)]
enum PathKind {
    Ordinary,
    #[cfg(feature = "commit-experiments")]
    Group,
}

fn transact(
    sim: &mut Simulator,
    kind: PathKind,
    acked: &mut bool,
) -> Result<(), FileError<SimError>> {
    let mut w = Workspace::default();
    let mut fs = w.reopen(sim)?;
    let h = fs.open(ROOT, b"data", Access::ReadWrite)?;
    match kind {
        PathKind::Ordinary => {
            assert_eq!(fs.write_at(h, 0, NEW.as_flattened())?, OLD.len());
            *acked = true;
        }
        #[cfg(feature = "commit-experiments")]
        PathKind::Group => {
            let entries =
                std::array::from_fn::<_, 4, _>(|i| astrafs_core::fs::group_commit::Overwrite {
                    handle: h,
                    offset: (i * B) as u64,
                    data: &NEW[i],
                });
            let pending = fs.publish_overwrites(&entries)?;
            *acked = true;
            pending.finish()?;
        }
    }
    fs.fsync(h)
}

fn verify(mut sim: Simulator, path: &Path, view: View) {
    let mut image = File::create(path).unwrap();
    let mut block = [0; B];
    for i in 0..BLOCKS {
        sim.read(i, &mut block).unwrap();
        std::io::Write::write_all(&mut image, &block).unwrap();
    }
    drop(image);
    if view == View::Refuse {
        let before = fs::read(path).unwrap();
        let diagnosis = cli::diagnose(path, 4);
        assert!(String::from_utf8_lossy(&diagnosis.stderr).contains("InvalidRecord(Conflict)"));
        for _ in 0..2 {
            let mut device = Image::open(path).unwrap();
            assert!(matches!(
                Workspace::default().reopen(&mut device),
                Err(FileError::Journal(JournalError::InvalidRecord(
                    RecordError::Conflict
                )))
            ));
            assert_eq!(fs::read(path).unwrap(), before);
        }
        return;
    }
    // Native replay-required (2) must become Linux uncorrected (4).
    // A clean old checkpoint can be legitimate after a failed publish.
    cli::diagnose(path, if view == View::Redo { 2 } else { 0 });
    for _ in 0..2 {
        let mut w = Workspace::default();
        let mut device = Image::open(path).unwrap();
        let mut fs = w.reopen(&mut device).unwrap();
        let h = fs.open(ROOT, b"data", Access::Read).unwrap();
        let mut bytes = [0; 4 * B];
        assert_eq!(fs.read(h, &mut bytes).unwrap(), bytes.len());
        assert_eq!(
            bytes.as_slice(),
            if view == View::Old {
                &OLD[..]
            } else {
                NEW.as_flattened()
            }
        );
    }
    cli::diagnose(path, 0);
}

fn matrix(kind: PathKind) {
    let tmp = tempdir().unwrap();
    let path = tmp.path().join("restart");
    let mut sim = Simulator::new(BLOCKS).unwrap();
    let mut w = Workspace::default();
    w.format_incremental(&mut sim, VOLUME).unwrap();
    let mut fs = w.reopen(&mut sim).unwrap();
    let h = fs.create(ROOT, b"data", Access::ReadWrite).unwrap();
    fs.write_at(h, 0, &OLD).unwrap();
    let seed = sim.into_durable();
    let mut control = Simulator::reopen(seed.clone());
    let mut acked = false;
    transact(&mut control, kind, &mut acked).unwrap();
    assert!(acked);
    let ops = control.trace().to_vec();
    verify(
        Simulator::reopen(control.into_durable()),
        &path,
        View::Installed,
    );
    let mut phases = [
        Phase::Fence,
        Phase::Log,
        Phase::Publish,
        Phase::Install,
        Phase::Checkpoint,
        Phase::Sync,
    ]
    .into_iter();
    let mut pending = Vec::new();
    for (at, op) in ops.into_iter().enumerate() {
        match op {
            Operation::Write(block) => {
                pending.push(block);
                continue;
            }
            Operation::Flush => {}
            _ => continue,
        }
        let phase = phases.next().expect("unexpected extra barrier");
        for cut in [
            Cut::Full(Fault::Io(Edge::Before)),
            Cut::Full(Fault::Io(Edge::After)),
            Cut::Full(Fault::PowerCut(Edge::Before)),
            Cut::Full(Fault::PowerCut(Edge::After)),
            Cut::Sectors(0x55),
            Cut::Sectors(0xaa),
        ] {
            let mut sim = Simulator::reopen(seed.clone());
            match cut {
                Cut::Full(f) => sim.inject_at(at, f).unwrap(),
                Cut::Sectors(mask) => {
                    let sectors: Vec<_> = pending.iter().map(|&b| (b, mask)).collect();
                    sim.inject_flush_cut_at(at, &sectors).unwrap();
                }
            }
            let mut acked = false;
            let err = transact(&mut sim, kind, &mut acked).unwrap_err();
            assert!(
                matches!(err,FileError::Journal(JournalError::Io{phase:p,..}) if p==phase),
                "operation {at}, expected {phase:?}, observed {err:?}"
            );
            let view = expected(phase, cut);
            let owed = match kind {
                PathKind::Ordinary => phase == Phase::Sync,
                #[cfg(feature = "commit-experiments")]
                PathKind::Group => {
                    matches!(phase, Phase::Install | Phase::Checkpoint | Phase::Sync)
                }
            };
            assert_eq!(acked, owed);
            assert!(!acked || view != View::Old, "{phase:?} {cut:?}");
            verify(Simulator::reopen(sim.into_durable()), &path, view);
        }
        pending.clear();
    }
    assert!(phases.next().is_none());
}

#[test]
fn offline_helpers_preserve_permitted_restart_views() {
    matrix(PathKind::Ordinary);
}

#[test]
#[cfg(feature = "commit-experiments")]
fn interrupted_group_drain_never_selects_an_old_or_mixed_view() {
    matrix(PathKind::Group);
}
