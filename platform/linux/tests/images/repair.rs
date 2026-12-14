// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

use super::*;
use astrafs_linux::{
    GroupVolume, format_grouped, format_incremental, format_paged, inspect_volume,
};

fn command(path: &Path, args: &[&str], code: i32) -> String {
    let out = Command::new(BIN)
        .arg("repair")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(code), "{args:?} {out:?}");
    let (text, empty) = if code == 0 {
        (out.stdout, out.stderr)
    } else {
        (out.stderr, out.stdout)
    };
    assert!(empty.is_empty());
    String::from_utf8(text).unwrap()
}

fn refused(path: &Path, args: &[&str], code: i32) -> String {
    let before = fs::read(path).unwrap();
    let result = command(path, args, code);
    assert_eq!(fs::read(path).unwrap(), before);
    result
}

#[test]
fn independent_header_and_replay_actions_on_a_copy_leave_the_original_alone() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("copy");
    let original = dir.path().join("original");
    pending(&original);
    let mut bytes = fs::read(&original).unwrap();
    bytes[..B].fill(0);
    fs::write(&original, &bytes).unwrap();
    fs::copy(&original, &path).unwrap();
    let report = command(&path, &["--header"], 0);
    assert!(report.contains("status=planned mode=preview action=header source=1 target=0"));
    assert!(report.contains("degraded=true pending_groups=1"));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let applied = command(&path, &["--header", "--apply"], 0);
    assert!(applied.contains("degraded=false pending_groups=1"));
    bytes.copy_within(B..2 * B, 0);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert!(refused(&path, &["--catalog", "--apply"], 4).contains("CompactCatalog"));
    assert!(refused(&path, &["--replay", "--group", "1", "--apply"], 4).contains("WrongGroup"));
    assert!(command(&path, &["--replay"], 0).contains("sequence=3 images=2 checkpoint=2"));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let report = command(&path, &["--replay", "--apply"], 0);
    assert!(report.contains("status=applied") && report.contains("pending_groups=0"));
    let done = fs::read(&path).unwrap();
    for opt in ["--header", "--replay"] {
        assert!(command(&path, &[opt, "--apply"], 0).contains("status=unchanged"));
        assert_eq!(fs::read(&path).unwrap(), done);
    }
    let data = inspect(&path).unwrap().layout.data_range().start as usize * B;
    assert_eq!(&done[data..data + 3], b"new");
    bytes[..B].fill(0);
    assert_eq!(fs::read(&original).unwrap(), bytes);
}

#[test]
fn preview_is_never_authority_to_overwrite_a_new_conflict() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("copy");
    format(&path, BLOCKS, VOLUME).unwrap();
    let good = fs::read(&path).unwrap();
    let mut bytes = good.clone();
    bytes[B + 24] ^= 1;
    fs::write(&path, &bytes).unwrap();
    assert!(command(&path, &["--header"], 0).contains("source=0 target=1"));
    seal(&mut bytes, 1, B - 4);
    fs::write(&path, &bytes).unwrap();
    assert!(refused(&path, &["--header", "--apply"], 4).contains("IdentityConflict"));
    bytes = good;
    bytes[B + 48] = 1;
    seal(&mut bytes, 1, B - 4);
    fs::write(&path, &bytes).unwrap();
    assert!(refused(&path, &["--header", "--apply"], 8).contains("unsupported"));
    bytes[..2 * B].fill(0);
    fs::write(&path, &bytes).unwrap();
    refused(&path, &["--header", "--apply"], 4);
}

#[test]
fn only_one_explicit_action_on_an_exclusive_single_link_regular_image() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("copy");
    format_grouped(&path, 192, VOLUME, 2).unwrap();
    for args in [
        &[][..],
        &["--apply"],
        &["--all", "--apply"],
        &["--header", "--replay"],
        &["--header", "--group", "1"],
        &["--catalog", "--group", "-2"],
        &["--replay", "--group", "4294967296"],
        &["--replay", "--apply", "--apply"],
    ] {
        refused(&path, args, 64);
    }
    let opts = ["--header", "--apply"];
    let active = GroupVolume::open(&path).unwrap();
    refused(&path, &opts, 32);
    refused(&path, &["--header"], 32);
    drop(active);
    let mut bytes = fs::read(&path).unwrap();
    bytes[17] ^= 0x80;
    fs::write(&path, &bytes).unwrap();
    let shared = ReadOnlyImage::open(&path).unwrap();
    assert!(command(&path, &["--header"], 0).contains("planned"));
    refused(&path, &opts, 32);
    drop(shared);
    let alias = dir.path().join("alias");
    symlink(&path, &alias).unwrap();
    refused(&alias, &opts, 32);
    fs::hard_link(&path, dir.path().join("second")).unwrap();
    assert!(refused(&path, &opts, 32).contains("hard links"));
    command(Path::new("/dev/null"), &opts, 32);
    command(dir.path(), &opts, 32);
    bytes.pop();
    let short = dir.path().join("short");
    fs::write(&short, bytes).unwrap();
    assert!(refused(&short, &opts, 4).contains("invalid_length"));
}

#[test]
fn root_and_page_restoration_preserve_every_other_byte_in_v2_and_v3() {
    let dir = tempdir().unwrap();
    for (i, create) in [format_paged, format_incremental].into_iter().enumerate() {
        let path = dir.path().join(i.to_string());
        create(&path, BLOCKS, VOLUME).unwrap();
        let layout = inspect(&path).unwrap().layout;
        let root = layout.metadata_range().start as usize;
        let good = fs::read(&path).unwrap();
        for target in [root, root + 1] {
            let mut bad = good.clone();
            bad[target * B + 71] ^= 1;
            fs::write(&path, &bad).unwrap();
            assert!(astrafs_linux::fsck_volume(&path).is_err());
            assert!(command(&path, &["--catalog"], 0).contains(&format!("target={target} ")));
            assert_eq!(fs::read(&path).unwrap(), bad);
            assert!(command(&path, &["--catalog", "--apply"], 0).contains("applied"));
            assert!(command(&path, &["--catalog", "--apply"], 0).contains("unchanged"));
            assert_eq!(fs::read(&path).unwrap(), good);
            // A valid CRC with contradictory content is never a damage signal.
            seal(&mut bad, target, B - 4);
            fs::write(&path, &bad).unwrap();
            refused(&path, &["--catalog", "--apply"], 4);
        }
    }
}

#[test]
fn grouped_replay_and_catalog_repair_require_an_exact_group() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("copy");
    format_grouped(&path, 192, VOLUME, 2).unwrap();
    let layout = inspect_volume(&path).unwrap()[1].layout;
    let data = layout.data_range().start;
    {
        let mut work = Workspace::default();
        let mut image = Image::open(&path).unwrap();
        work.reopen_group(&mut image, 2)
            .unwrap()
            .create(ROOT, b"x", Access::Write)
            .unwrap();
        let mut stop = Stop { image, at: data };
        let mut fs = work.reopen_group(&mut stop, 2).unwrap();
        let f = fs.open(ROOT, b"x", Access::Write).unwrap();
        assert!(fs.write(f, b"pending").is_err());
    }
    let before = fs::read(&path).unwrap();
    for opt in ["--replay", "--catalog"] {
        for args in [
            &[opt, "--apply"][..],
            &[opt, "--group", "0", "--apply"],
            &[opt, "--group", "3", "--apply"],
        ] {
            assert!(refused(&path, args, 4).contains("WrongGroup"));
        }
    }
    let catalog = ["--catalog", "--group", "2", "--apply"];
    assert!(refused(&path, &catalog, 4).contains("ReplayFirst"));
    assert!(
        command(&path, &["--replay", "--group", "1", "--apply"], 0).contains("pending_groups=1")
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(
        command(&path, &["--replay", "--group", "2", "--apply"], 0).contains("pending_groups=0")
    );
    let good = fs::read(&path).unwrap();
    let start = layout.checkpoint() as usize * B;
    assert_eq!(&good[..start], &before[..start]);
    let data = data as usize * B;
    assert_eq!(&good[data..data + 7], b"pending");
    let root = layout.metadata_range().start as usize;
    let mut bad = good.clone();
    bad[root * B..(root + 1) * B].fill(0);
    fs::write(&path, bad).unwrap();
    refused(&path, &["--catalog", "--group", "1", "--apply"], 4);
    let msg = command(&path, &catalog, 0);
    assert!(msg.contains("action=catalog group=2") && msg.contains(&format!("target={root} ")));
    assert_eq!(fs::read(&path).unwrap(), good);
}

#[test]
fn cli_retries_a_copy_interrupted_after_home_sync_and_before_checkpoint() {
    use astrafs_core::journal::repair::Action;
    let dir = tempdir().unwrap();
    let original = dir.path().join("original");
    let copy = dir.path().join("copy");
    pending(&original);
    let layout = inspect(&original).unwrap().layout;
    let before = fs::read(&original).unwrap();
    fs::copy(&original, &copy).unwrap();
    let mut workspace = Workspace::default();
    for _ in 0..2 {
        let mut stop = Stop {
            image: Image::open(&copy).unwrap(),
            at: layout.checkpoint(),
        };
        assert!(
            workspace
                .apply_repair(&mut stop, Action::Replay { group: None })
                .is_err()
        );
        drop(stop);
        let mixed = fs::read(&copy).unwrap();
        let data = layout.data_range().start as usize * B;
        assert_eq!(&mixed[data..data + 3], b"new");
        let control_end = layout.metadata_range().start as usize * B;
        assert_eq!(&mixed[..control_end], &before[..control_end]);
        assert!(command(&copy, &["--replay"], 0).contains("pending_groups=1"));
        assert_eq!(fs::read(&copy).unwrap(), mixed);
    }
    assert!(command(&copy, &["--replay", "--apply"], 0).contains("applied"));
    let done = fs::read(&copy).unwrap();
    assert!(command(&copy, &["--replay", "--apply"], 0).contains("unchanged"));
    assert_eq!(fs::read(&copy).unwrap(), done);
    assert_eq!(fs::read(&original).unwrap(), before);
}
