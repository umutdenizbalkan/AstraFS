// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

// Pause exact transfers and sync acknowledgements on one real backing file.
// Timeouts bound the gates. Only explicit messages determine the schedule.
use super::super::tests::Call;
use super::*;
use crate::{Workspace, format_grouped, fsck_volume};
use astrafs_core::{
    BlockDevice, InodeId, ReadBlocks,
    fs::{Access, FileError},
    journal::{JournalError, JournalState, Phase},
};
use nix::libc;
use std::{fs, path::PathBuf, sync::mpsc, thread, time::Duration};
use tempfile::{TempDir, tempdir};

const ROOT: InodeId = InodeId::ROOT;
const WAIT: Duration = Duration::from_secs(10);

fn pair() -> (TempDir, PathBuf, GroupVolume) {
    let dir = tempdir().unwrap();
    let path = dir.path().join("pair");
    format_grouped(&path, 130, [1; 16], 2).unwrap();
    let volume = GroupVolume::open(&path).unwrap();
    (dir, path, volume)
}

// Two independent sessions with equal initial inode, slot and serial numbers.
#[test]
fn physical_bounds_and_open_handles_stay_local() {
    let (_dir, path, volume) = pair();
    let mut writers = volume.try_claim(&[2, 1]).unwrap();
    let [a, b] = writers.as_mut_slice() else {
        unreachable!()
    };
    let original = fs::read(&path).unwrap();
    let mut block = [0; BLOCK_SIZE];
    let foreign = b.group.data_range().start;
    for n in [0, 1, b.group.root(), foreign, u64::MAX] {
        assert!(a.image.write(n, &block).is_err());
    }
    assert!(a.image.read(foreign, &mut block).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
    let (mut wa, mut wb) = (Workspace::default(), Workspace::default());
    let mut first = a.reopen(&mut wa).unwrap();
    let mut second = b.reopen(&mut wb).unwrap();
    let x = first.create(ROOT, b"x", Access::ReadWrite).unwrap();
    let y = second.create(ROOT, b"x", Access::ReadWrite).unwrap();
    let before = second.state();
    assert!(matches!(
        second.write(x, b"wrong"),
        Err(FileError::InvalidHandle)
    ));
    assert!(matches!(first.close(y), Err(FileError::InvalidHandle)));
    assert_eq!(second.state(), before);
    second.write(y, b"own").unwrap();
}

fn pause(
    volume: &GroupVolume,
    at: Call,
    result: std::result::Result<usize, i32>,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, ready) = mpsc::channel();
    let (release, go) = mpsc::channel();
    volume.backing.faults.on(at, move || {
        entered.send(()).unwrap();
        go.recv_timeout(WAIT).expect("stalled schedule");
        result
    });
    (ready, release)
}

#[test]
fn sibling_can_checkpoint_while_a_partial_log_write_is_stalled() {
    let (_dir, path, volume) = pair();
    {
        let mut writers = volume.try_claim(&[1, 2]).unwrap();
        let [a, b] = writers.as_mut_slice() else {
            unreachable!()
        };
        let (mut wa, mut wb) = (Workspace::default(), Workspace::default());
        let mut first = a.reopen(&mut wa).unwrap();
        let mut second = b.reopen(&mut wb).unwrap();
        volume.backing.faults.queue(Call::Write, &[Ok(128)]);
        let (ready, release) = pause(&volume, Call::Write, Ok(BLOCK_SIZE));
        thread::scope(|scope| {
            let paused = scope.spawn(|| first.mkdir(ROOT, b"paused"));
            ready.recv_timeout(WAIT).unwrap();
            let file = second.create(ROOT, b"done", Access::Write).unwrap();
            second.write(file, &[7; BLOCK_SIZE]).unwrap();
            second.fsync(file).unwrap();
            assert_eq!(second.state(), JournalState::Clean { sequence: 3 });
            assert!(!paused.is_finished());
            release.send(()).unwrap();
            paused.join().unwrap().unwrap();
        });
        first.sync().unwrap();
        second.sync().unwrap();
    }
    drop(volume);
    let reports = fsck_volume(&path).unwrap();
    assert_eq!(reports[0].accounting.directories, 2);
    assert_eq!(reports[1].accounting.allocated_blocks, 1);
}

#[test]
fn delayed_publish_error_stops_a_barrier_waiter_before_its_syscall() {
    let (_dir, path, volume) = pair();
    {
        let mut writers = volume.try_claim(&[1, 2]).unwrap();
        let [a, b] = writers.as_mut_slice() else {
            unreachable!()
        };
        let (mut wa, mut wb) = (Workspace::default(), Workspace::default());
        let mut first = a.reopen(&mut wa).unwrap();
        let mut second = b.reopen(&mut wb).unwrap();
        // Satisfy the first-use fence. Hold the Publish acknowledgement
        // after sync_all has actually persisted this commit.
        first.sync().unwrap();
        volume.backing.faults.queue(Call::Sync, &[Ok(0)]);
        let (ready, release) = pause(&volume, Call::Sync, Err(libc::EIO));
        thread::scope(|scope| {
            let failing = scope.spawn(|| first.mkdir(ROOT, b"published"));
            ready.recv_timeout(WAIT).unwrap();
            let (queued, waiting) = mpsc::channel();
            volume.backing.faults.on(Call::EnterSync, move || {
                queued.send(()).unwrap();
                Ok(0)
            });
            volume
                .backing
                .faults
                .on(Call::Sync, || panic!("late sync escaped failure latch"));
            let waiter = scope.spawn(|| second.sync());
            waiting.recv_timeout(WAIT).unwrap();
            assert!(volume.backing.barrier.try_lock().is_err());
            release.send(()).unwrap();
            assert!(matches!(failing.join().unwrap(),
                Err(FileError::Journal(JournalError::Io {phase:Phase::Publish,source}))
                if source.raw_os_error()==Some(libc::EIO)));
            assert!(waiter.join().unwrap().is_err());
        });
        assert_eq!(
            first.state(),
            JournalState::ReopenRequired {
                phase: Phase::Publish
            }
        );
        assert!(second.lookup(ROOT, b"missing").is_err());
        assert!(second.mkdir(ROOT, b"late").is_err());
        assert!(first.sync().is_err());
    }
    assert!(volume.requires_reopen());
    assert!(volume.try_claim(&[1]).is_err());
    drop(volume);
    let reports = fsck_volume(&path).unwrap();
    assert!(matches!(
        reports[0].inspection.state,
        JournalState::Committed { sequence: 2, .. }
    ));
    assert_eq!(
        reports[1].inspection.state,
        JournalState::Clean { sequence: 1 }
    );
    let fresh = GroupVolume::open(&path).unwrap();
    let mut writers = fresh.try_claim(&[1]).unwrap();
    let mut work = Workspace::default();
    writers[0]
        .reopen(&mut work)
        .unwrap()
        .lookup(ROOT, b"published")
        .unwrap();
}

#[test]
fn a_late_transfer_cannot_erase_a_failed_sibling_sync() {
    let (_dir, path, volume) = pair();
    {
        let mut writers = volume.try_claim(&[1, 2]).unwrap();
        let [a, b] = writers.as_mut_slice() else {
            unreachable!()
        };
        let (mut wa, mut wb) = (Workspace::default(), Workspace::default());
        let mut first = a.reopen(&mut wa).unwrap();
        let mut second = b.reopen(&mut wb).unwrap();
        volume.backing.faults.queue(Call::Write, &[Ok(128)]);
        let (ready, release) = pause(&volume, Call::Write, Ok(BLOCK_SIZE));
        thread::scope(|scope| {
            let paused = scope.spawn(|| first.mkdir(ROOT, b"unpublished"));
            ready.recv_timeout(WAIT).unwrap();
            volume.backing.faults.queue(Call::Sync, &[Err(libc::EIO)]);
            assert!(second.sync().is_err());
            let stopped = fs::read(&path).unwrap();
            release.send(()).unwrap();
            assert!(paused.join().unwrap().is_err());
            assert_eq!(fs::read(&path).unwrap(), stopped);
        });
        assert!(first.sync().is_err());
        assert!(second.free_blocks().is_err());
    }
    drop(volume);
    for report in fsck_volume(&path).unwrap() {
        assert_eq!(report.inspection.state, JournalState::Clean { sequence: 1 });
        assert_eq!(report.accounting.entries, 0);
    }
}

#[test]
fn quiescent_external_change_stops_cached_sibling_access() {
    let (_dir, path, volume) = pair();
    let mut writers = volume.try_claim(&[1, 2]).unwrap();
    let [a, b] = writers.as_mut_slice() else {
        unreachable!()
    };
    let (mut wa, mut wb) = (Workspace::default(), Workspace::default());
    let mut first = a.reopen(&mut wa).unwrap();
    let mut second = b.reopen(&mut wb).unwrap();
    second.mkdir(ROOT, b"cached").unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH)
        .unwrap();
    assert!(first.sync().is_err());
    assert_eq!(
        second.state(),
        JournalState::ReopenRequired {
            phase: Phase::SharedDevice
        }
    );
    assert!(matches!(
        second.lookup(ROOT, b"cached"),
        Err(FileError::Journal(JournalError::ReopenRequired))
    ));
    assert!(second.sync().is_err());
}

#[test]
fn one_failed_flush_can_cover_two_distinct_commit_records() {
    let (_dir, path, volume) = pair();
    {
        let mut writers = volume.try_claim(&[1, 2]).unwrap();
        let [a, b] = writers.as_mut_slice() else {
            unreachable!()
        };
        let (mut wa, mut wb) = (Workspace::default(), Workspace::default());
        let mut first = a.reopen(&mut wa).unwrap();
        let mut second = b.reopen(&mut wb).unwrap();
        first.sync().unwrap();
        second.sync().unwrap();
        // Stop group one between its descriptor write and its publish
        // barrier. Group two's log barrier can persist that descriptor.
        volume.backing.faults.queue(Call::EnterSync, &[Ok(0)]);
        let (ready, release) = pause(&volume, Call::EnterSync, Ok(0));
        thread::scope(|scope| {
            let one = scope.spawn(|| first.mkdir(ROOT, b"one"));
            ready.recv_timeout(WAIT).unwrap();
            volume
                .backing
                .faults
                .queue(Call::Sync, &[Ok(0), Err(libc::EIO)]);
            assert!(second.mkdir(ROOT, b"two").is_err());
            release.send(()).unwrap();
            assert!(one.join().unwrap().is_err());
        });
        for state in [first.state(), second.state()] {
            assert_eq!(
                state,
                JournalState::ReopenRequired {
                    phase: Phase::Publish
                }
            );
        }
    }
    drop(volume);
    for report in fsck_volume(&path).unwrap() {
        assert!(matches!(
            report.inspection.state,
            JournalState::Committed { sequence: 2, .. }
        ));
    }
    {
        let fresh = GroupVolume::open(&path).unwrap();
        let mut work = Workspace::default();
        for mut writer in fresh.try_claim(&[1, 2]).unwrap().into_iter().rev() {
            let name = if writer.group().id() == 1 {
                b"one"
            } else {
                b"two"
            };
            let fs = writer.reopen(&mut work).unwrap();
            fs.lookup(ROOT, name).unwrap();
        }
    }
    for report in fsck_volume(&path).unwrap() {
        assert_eq!(report.inspection.state, JournalState::Clean { sequence: 2 });
        assert_eq!(report.accounting.directories, 2);
    }
}
