// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Public API exercises against one regular file and one advisory lock.
use astrafs_core::{BLOCK_SIZE as B, InodeId, fs::Access, journal::JournalState};
use astrafs_linux::{GroupVolume, Image, Workspace, format_grouped, fsck_volume};
use std::{fs, io::ErrorKind, sync::mpsc, thread, time::Duration};
use tempfile::tempdir;

const WAIT: Duration = Duration::from_secs(15);
const ROOT: InodeId = InodeId::ROOT;

#[test]
fn claims_are_bounded_ordered_exclusive_and_reusable() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("groups");
    astrafs_linux::format_incremental(&path, 96, [8; 16]).unwrap();
    assert!(GroupVolume::open(&path).is_err());
    let path = dir.path().join("max");
    format_grouped(&path, 2 + 64 * 46, [8; 16], 64).unwrap();
    let volume = GroupVolume::open(&path).unwrap();
    assert_eq!(volume.table().count(), 64);
    assert!(GroupVolume::open(&path).is_err());
    assert!(Image::open(&path).is_err());
    assert!(fsck_volume(&path).is_err());
    for ids in [&[][..], &[2, 2], &[0], &[65], &[1, u32::MAX], &[1; 65]] {
        assert!(matches!(volume.try_claim(ids), Err(e) if e.kind()==ErrorKind::InvalidInput));
    }
    let mut grants = volume.try_claim(&[64, 1, 32]).unwrap();
    assert_eq!(
        grants.iter().map(|w| w.group().id()).collect::<Vec<_>>(),
        [1, 32, 64]
    );
    for busy in [1, 32, 64] {
        for ids in [[busy, 2], [2, busy]] {
            assert!(matches!(volume.try_claim(&ids), Err(e) if e.kind()==ErrorKind::WouldBlock));
            // The failed batch did not reserve the other group.
            assert!(volume.try_claim(&[2]).is_ok());
        }
    }
    let mut work = Workspace::default();
    grants[2]
        .reopen(&mut work)
        .unwrap()
        .mkdir(ROOT, b"last")
        .unwrap();
    drop(grants.pop());
    assert!(volume.try_claim(&[64]).is_ok());
    assert!(volume.try_claim(&[1]).is_err());
    drop(grants);
    let all = volume
        .try_claim(&(1..=64).rev().collect::<Vec<_>>())
        .unwrap();
    assert_eq!(all.len(), 64);
    drop(all);
    drop(volume);
    assert_eq!(fsck_volume(&path).unwrap()[63].accounting.entries, 1);
}

#[test]
fn opposing_claim_orders_have_exactly_one_winner_and_no_held_subset() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("race");
    format_grouped(&path, 160, [9; 16], 3).unwrap();
    let volume = GroupVolume::open(&path).unwrap();
    thread::scope(|scope| {
        let (report, results) = mpsc::channel();
        let mut gates = Vec::new();
        let volume = &volume;
        for ids in [[1, 2], [2, 1]] {
            let (tick, wait) = mpsc::channel();
            gates.push(tick);
            let report = report.clone();
            scope.spawn(move || {
                for _ in 0..64 {
                    wait.recv_timeout(WAIT).unwrap();
                    let result = volume.try_claim(&ids);
                    let won = match &result {
                        Ok(permits) => {
                            assert_eq!(permits[0].group().id(), 1);
                            assert_eq!(permits[1].group().id(), 2);
                            true
                        }
                        Err(e) => {
                            assert_eq!(e.kind(), ErrorKind::WouldBlock);
                            false
                        }
                    };
                    report.send(won).unwrap();
                    wait.recv_timeout(WAIT).unwrap();
                    drop(result);
                    report.send(false).unwrap();
                }
            });
        }
        for _ in 0..64 {
            for tx in &gates {
                tx.send(()).unwrap();
            }
            assert_ne!(
                results.recv_timeout(WAIT).unwrap(),
                results.recv_timeout(WAIT).unwrap()
            );
            assert!(volume.try_claim(&[3, 1]).is_err());
            assert!(volume.try_claim(&[3]).is_ok());
            for tx in &gates {
                tx.send(()).unwrap();
            }
            for _ in 0..2 {
                results.recv_timeout(WAIT).unwrap();
            }
            assert!(volume.try_claim(&[3, 2, 1]).is_ok());
        }
    });
}

#[test]
fn four_writers_reuse_space_rename_and_commit_with_an_untouched_neighbor() {
    const ROUNDS: u8 = 16;
    let dir = tempdir().unwrap();
    let path = dir.path().join("stress");
    // Two data blocks per group. Every allocation needs both of them.
    format_grouped(&path, 2 + 47 * 5, [0x3f; 16], 5).unwrap();
    let original = fs::read(&path).unwrap();
    let volume = GroupVolume::open(&path).unwrap();
    let ids = [5, 1, 4, 2];
    let dormant = volume.table().group(3).unwrap().range();
    thread::scope(|scope| {
        let (sent, done) = mpsc::channel();
        let mut starts = Vec::new();
        for mut writer in volume.try_claim(&ids).unwrap() {
            let (start, ticks) = mpsc::channel();
            starts.push(start);
            let sent = sent.clone();
            scope.spawn(move || {
                let id = writer.group().id();
                let mut work = Workspace::default();
                let mut fs = writer.reopen(&mut work).unwrap();
                let file = fs.create(ROOT, b"x", Access::ReadWrite).unwrap();
                let other = fs.create(ROOT, b"tmp", Access::Write).unwrap();
                fs.write(file, &[0x5a; 2 * B]).unwrap();
                for round in 0..ROUNDS {
                    ticks.recv_timeout(WAIT).unwrap();
                    fs.truncate(file, 0).unwrap();
                    fs.write_at(other, 0, &[0xef; 2 * B]).unwrap();
                    fs.truncate(other, 0).unwrap();
                    let tag = id as u8 * 32 + round;
                    fs.write_at(file, 0, &[tag; 2 * B]).unwrap();
                    fs.write_at(file, 0, &[tag + 1; 2 * B]).unwrap();
                    let (from, to) = if round % 2 == 0 {
                        (b"x", b"y")
                    } else {
                        (b"y", b"x")
                    };
                    fs.rename(ROOT, from, ROOT, to).unwrap();
                    assert_eq!(fs.free_blocks().unwrap(), 0);
                    fs.fsync(file).unwrap();
                    sent.send(id).unwrap();
                }
            });
        }
        drop(sent);
        for _ in 0..ROUNDS {
            for tick in &starts {
                tick.send(()).unwrap();
            }
            let mut finished: Vec<_> = (0..4)
                .map(|_| done.recv_timeout(WAIT).expect("group stalled"))
                .collect();
            finished.sort_unstable();
            assert_eq!(finished, [1, 2, 4, 5]);
        }
    });
    assert!(!volume.requires_reopen());
    drop(volume);
    let after = fs::read(&path).unwrap();
    assert_eq!(original[..2 * B], after[..2 * B]);
    let span = dormant.start as usize * B..dormant.end as usize * B;
    assert_eq!(original[span.clone()], after[span]);
    for (index, report) in fsck_volume(&path).unwrap().iter().enumerate() {
        let idle = index == 2;
        assert_eq!(
            report.inspection.state,
            JournalState::Clean {
                sequence: if idle { 1 } else { 4 + 6 * u64::from(ROUNDS) }
            }
        );
        assert_eq!(report.accounting.allocated_blocks, if idle { 0 } else { 2 });
    }
    let volume = GroupVolume::open(&path).unwrap();
    let mut work = Workspace::default();
    for mut writer in volume.try_claim(&ids).unwrap() {
        let id = writer.group().id();
        let mut fs = writer.reopen(&mut work).unwrap();
        let file = fs.open(ROOT, b"x", Access::Read).unwrap();
        let mut out = [0; 2 * B];
        assert_eq!(fs.read(file, &mut out).unwrap(), out.len());
        assert_eq!(out, [id as u8 * 32 + ROUNDS; 2 * B]);
    }
}
