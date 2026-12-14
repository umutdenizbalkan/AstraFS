// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! One regular image, several independently reopenable roots.

use super::*;
use astrafs_core::{RecoveryLimits, journal::CheckFailure};
use astrafs_linux::{format_grouped, fsck_volume, inspect_volume};

fn cli(path: &Path, command: &str, code: i32) -> String {
    let before = fs::read(path).unwrap();
    let output = Command::new(BIN).arg(command).arg(path).output().unwrap();
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert_eq!(fs::read(path).unwrap(), before);
    if code < 4 {
        assert!(output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    } else {
        assert!(output.stdout.is_empty());
        String::from_utf8(output.stderr).unwrap()
    }
}

#[test]
fn opt_in_cli_checks_the_full_directory_and_leaves_old_formats_alone() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("volume");
    for args in [
        vec!["93", "--groups", "2"],
        vec!["256", "--groups", "1"],
        vec!["256", "--groups", "0"],
        vec!["10000", "--groups", "65"],
        vec!["256", "--groups", "2", "--incremental"],
    ] {
        assert!(
            !Command::new(BIN)
                .arg("format")
                .arg(&path)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(!path.exists());
    }
    assert!(
        Command::new(BIN)
            .arg("format")
            .arg(&path)
            .args(["201", "--groups", "3"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let original = fs::read(&path).unwrap();
    assert!(format_grouped(&path, 201, VOLUME, 3).is_err());
    assert!(
        Workspace::default()
            .reopen(&mut Image::open(&path).unwrap())
            .is_err()
    );
    assert!(inspect(&path).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
    let text = cli(&path, "fsck", 0);
    assert!(text.contains("groups=3 total_reserved=137 total_allocated=0 total_free=64"));
    let summary = cli(&path, "inspect", 0);
    for line in [
        "group=1 range=2..69 data=47..69",
        "group=2 range=69..135 data=114..135",
        "group=3 range=135..201 data=180..201",
    ] {
        assert!(summary.contains(line) && text.contains(line));
    }
    for create in [
        format,
        astrafs_linux::format_paged,
        astrafs_linux::format_incremental,
    ] {
        fs::remove_file(&path).unwrap();
        create(&path, 96, VOLUME).unwrap();
        let old = fs::read(&path).unwrap();
        assert!(
            Workspace::default()
                .reopen_group(&mut Image::open(&path).unwrap(), 1)
                .is_err()
        );
        assert_eq!(inspect_volume(&path).unwrap(), [inspect(&path).unwrap()]);
        assert_eq!(
            fsck_volume(&path).unwrap(),
            [astrafs_linux::fsck(&path).unwrap()]
        );
        assert_eq!(fs::read(&path).unwrap(), old);
    }
}

#[test]
fn full_group_does_not_borrow_space_and_reclamation_stays_local() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("small");
    format_grouped(&path, 94, VOLUME, 2).unwrap();
    let mut work = Workspace::default();
    for id in [1, 2] {
        let mut device = Image::open(&path).unwrap();
        let mut fs = work.reopen_group(&mut device, id).unwrap();
        let f = fs.create(ROOT, b"x", Access::ReadWrite).unwrap();
        assert_eq!(fs.write(f, &[id as u8; B]).unwrap(), B);
        assert_eq!(fs.free_blocks().unwrap(), 0);
        assert!(fs.write(f, b"extra").is_err());
        assert_eq!(fs.free_blocks().unwrap(), 0);
    }
    let before = fs::read(&path).unwrap();
    {
        let mut device = Image::open(&path).unwrap();
        let mut fs = work.reopen_group(&mut device, 1).unwrap();
        fs.unlink(ROOT, b"x").unwrap();
        assert_eq!(fs.free_blocks().unwrap(), 1);
    }
    let after = fs::read(&path).unwrap();
    assert_eq!(&before[..2 * B], &after[..2 * B]);
    assert_eq!(&before[48 * B..], &after[48 * B..]);
    let reports = fsck_volume(&path).unwrap();
    assert_eq!(reports[0].inspection.free_blocks, 1);
    assert_eq!(reports[1].inspection.free_blocks, 0);
    let mut device = Image::open(&path).unwrap();
    let mut fs = work.reopen_group(&mut device, 2).unwrap();
    let f = fs.open(ROOT, b"x", Access::Read).unwrap();
    let mut bytes = [0; B];
    assert_eq!(fs.read(f, &mut bytes).unwrap(), B);
    assert_eq!(bytes, [2; B]);
}

#[test]
fn one_pending_group_is_diagnosed_and_only_its_own_reopen_may_install_it() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("pending");
    format_grouped(&path, 192, VOLUME, 2).unwrap();
    let second = inspect_volume(&path).unwrap()[1].layout;
    let mut work = Workspace::default();
    {
        let mut device = Image::open(&path).unwrap();
        work.reopen_group(&mut device, 2)
            .unwrap()
            .create(ROOT, b"x", Access::Write)
            .unwrap();
        let mut stop = Stop {
            image: device,
            at: second.data_range().start,
        };
        let mut fs = work.reopen_group(&mut stop, 2).unwrap();
        let f = fs.open(ROOT, b"x", Access::Write).unwrap();
        assert!(fs.write(f, b"pending").is_err());
    }
    let mut original = fs::read(&path).unwrap();
    assert!(cli(&path, "fsck", 2).contains("sequence=3 pending_images=3"));
    assert!(cli(&path, "inspect", 0).contains("recovery required sequence=3 images=3"));
    work.reopen_group(&mut Image::open(&path).unwrap(), 1)
        .unwrap();
    work.set_recovery_limits(RecoveryLimits {
        redo_images: 2,
        ..RecoveryLimits::default()
    });
    let err = work
        .fsck_volume(&mut ReadOnlyImage::open(&path).unwrap())
        .unwrap_err();
    assert_eq!(
        (err.group, err.kind()),
        (Some(2), CheckFailure::ResourceLimit)
    );
    assert!(
        work.reopen_group(&mut Image::open(&path).unwrap(), 2)
            .is_err()
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    original[..B].fill(0);
    fs::write(&path, &original).unwrap();
    assert!(cli(&path, "fsck", 3).contains("replay_required_degraded"));
    let mut bad = original.clone();
    let payload = second.payload_range().start as usize;
    bad[payload * B] ^= 1;
    fs::write(&path, &bad).unwrap();
    assert!(cli(&path, "fsck", 4).contains(&format!("group=2 block={payload} ")));
    fs::write(&path, &original).unwrap();
    work.set_recovery_limits(RecoveryLimits::default());
    {
        let mut image = Image::open(&path).unwrap();
        let mut fs = work.reopen_group(&mut image, 2).unwrap();
        let f = fs.open(ROOT, b"x", Access::Read).unwrap();
        let mut b = [0; 7];
        assert_eq!(fs.read(f, &mut b).unwrap(), 7);
        assert_eq!(&b, b"pending");
    }
    assert!(cli(&path, "fsck", 1).contains("status=degraded"));
    let split = second.checkpoint() as usize * B;
    assert_eq!(&fs::read(&path).unwrap()[..split], &original[..split]);
}

#[test]
fn volume_scan_and_selected_journal_have_separate_budgets() {
    use astrafs_core::journal::repair::{Action, Error};
    let dir = tempdir().unwrap();
    let mut work = Workspace::default();
    for (i, create) in [
        format,
        astrafs_linux::format_paged,
        astrafs_linux::format_incremental,
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(i.to_string());
        create(&path, BLOCKS, VOLUME).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes[..B].fill(0);
        fs::write(&path, &bytes).unwrap();
        let mut image = Image::open(&path).unwrap();
        let limits = RecoveryLimits {
            scan_groups: 0,
            catalog_pages: 0,
            ..RecoveryLimits::default()
        };
        work.set_recovery_limits(limits);
        assert_eq!(
            work.inspect_volume(&mut image).unwrap_err().kind(),
            CheckFailure::ResourceLimit
        );
        assert!(
            matches!(work.apply_repair(&mut image,Action::Header),Err(Error::Check(e)) if e.kind()==CheckFailure::ResourceLimit)
        );
        work.set_recovery_limits(RecoveryLimits {
            scan_groups: 1,
            ..limits
        });
        if i == 0 {
            work.fsck_volume(&mut image).unwrap();
        } else {
            assert_eq!(
                work.fsck_volume(&mut image).unwrap_err().kind(),
                CheckFailure::ResourceLimit
            );
            assert!(work.reopen(&mut image).is_err());
            assert!(work.apply_repair(&mut image, Action::Header).is_err());
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    let path = dir.path().join("groups");
    format_grouped(&path, 192, VOLUME, 2).unwrap();
    let mut image = Image::open(&path).unwrap();
    work.set_recovery_limits(RecoveryLimits {
        scan_groups: 1,
        catalog_pages: 1,
        ..RecoveryLimits::default()
    });
    assert_eq!(
        work.fsck_volume(&mut image).unwrap_err().kind(),
        CheckFailure::ResourceLimit
    );
    work.reopen_group(&mut image, 2).unwrap();
}
