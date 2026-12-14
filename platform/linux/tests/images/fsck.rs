// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Exercise the public command against disposable regular files.
use super::*;
use astrafs_linux::{format_incremental, format_paged, fsck};

fn command(path: &Path, code: i32, status: &str) -> String {
    let before = fs::read(path).unwrap();
    let output = Command::new(BIN).arg("fsck").arg(path).output().unwrap();
    assert_eq!(fs::read(path).unwrap(), before);
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    let bytes = if code <= 3 {
        assert!(output.stderr.is_empty());
        output.stdout
    } else {
        assert!(output.stdout.is_empty());
        output.stderr
    };
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(
        text.split_whitespace().next().unwrap(),
        format!("status={status}")
    );
    text
}

#[test]
fn all_formats_count_hard_links_sparse_data_and_fragmented_space() {
    let dir = tempdir().unwrap();
    for (create, name) in [
        (
            format as fn(&Path, u64, [u8; 16]) -> io::Result<()>,
            "Compact",
        ),
        (format_paged, "Paged"),
        (format_incremental, "Incremental"),
    ] {
        let path = dir.path().join(name);
        create(&path, BLOCKS, VOLUME).unwrap();
        {
            let mut image = Image::open(&path).unwrap();
            let mut work = Workspace::default();
            let mut fs = work.reopen(&mut image).unwrap();
            let sub = fs.mkdir(ROOT, b"sub").unwrap();
            let nested = fs.mkdir(sub, b"nested").unwrap();
            let a = fs.create(nested, b"a", Access::ReadWrite).unwrap();
            let b = fs.create(ROOT, b"b", Access::ReadWrite).unwrap();
            let gap = fs.create(ROOT, b"gap", Access::ReadWrite).unwrap();
            fs.link(ROOT, b"alias", fs.stat(a).unwrap().id).unwrap();
            // Give the higher inode the lower address. Free a block between
            // owners, then leave a sparse hole and two mappings in a.
            fs.write(b, b"b").unwrap();
            fs.write(gap, b"gap").unwrap();
            fs.write(a, b"a").unwrap();
            fs.write_at(a, 2 * B as u64, b"x").unwrap();
            fs.close(gap).unwrap();
            fs.unlink(ROOT, b"gap").unwrap();
            fs.write_at(a, 0, b"z").unwrap();
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        let reader = ReadOnlyImage::open(&path).unwrap();
        let summary = command(&path, 0, "clean");
        assert!(summary.contains(&format!("catalog={name} ")));
        assert!(summary.contains("inodes=5 directories=3 files=2 entries=5"));
        assert!(summary.contains("allocated_blocks=3 "));
        assert!(summary.contains("mappings=3 free_runs=2"));
        assert_eq!(summary, command(&path, 0, "clean"));
        let info = fsck(&path).unwrap().inspection;
        assert_eq!(info, inspect(&path).unwrap());
        assert_eq!(
            info.free_blocks + info.layout.data_range().start + 3,
            BLOCKS
        );
        assert_eq!(
            info.state,
            JournalState::Clean {
                sequence: info.metadata_generation + u64::from(name == "Incremental")
            }
        );
        drop(reader);
    }
}

#[test]
fn pending_and_degraded_are_independent_and_do_not_repair_mixed_homes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("pending");
    pending(&path);
    let mut bytes = fs::read(&path).unwrap();
    let home = inspect(&path).unwrap().layout.metadata_range().start as usize;
    bytes[home * B..(home + 1) * B].fill(0xcc);
    fs::write(&path, &bytes).unwrap();
    let result = command(&path, 2, "replay_required");
    assert!(result.contains("sequence=3 pending_images=2"));
    assert!(result.contains("allocated_blocks=1 "));
    bytes[..B].fill(0);
    bytes[2 * B] ^= 0xff; // Strict prefix of checkpoint 3.
    fs::write(&path, &bytes).unwrap();
    let result = command(&path, 3, "replay_required_degraded");
    assert!(result.contains("header_block=1 "));
    assert!(result.contains("headers=Degraded(Blank)"));
    assert!(result.contains("torn_control=2"));
    assert_eq!(result, command(&path, 3, "replay_required_degraded"));
    bytes[4 * B] ^= 1;
    fs::write(&path, &bytes).unwrap();
    let failure = command(&path, 4, "corrupt");
    assert!(failure.contains("block=4 "));
    assert!(failure.contains("PayloadChecksum { slot: 0 }"));
}

#[test]
fn checkpoint_survives_unpublished_commit_and_stale_payload() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("clean");
    format_paged(&path, BLOCKS, VOLUME).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[3 * B] ^= 0xff;
    bytes[4 * B..5 * B].fill(0xab);
    bytes[B + 1] ^= 1;
    fs::write(&path, bytes).unwrap();
    let status = command(&path, 1, "degraded");
    assert!(status.contains("headers=Degraded(BadChecksum)"));
    assert!(status.contains("torn_control=3"));
    assert!(status.contains("sequence=1 pending_images=0"));
}

#[test]
fn checksummed_incompatibility_is_distinct_from_conflict_and_truncation() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    format(&path, BLOCKS, VOLUME).unwrap();
    let original = fs::read(&path).unwrap();
    for (block, offset, end, cause) in [
        (1, 8, B - 4, "UnsupportedVersion"),
        (0, 48, B - 4, "UnsupportedFeatures"),
        (2, 8, B - 5, "UnsupportedVersion"),
    ] {
        let mut bytes = original.clone();
        bytes[block * B + offset] = 99;
        seal(&mut bytes, block, end);
        fs::write(&path, bytes).unwrap();
        let error = command(&path, 8, "unsupported");
        assert!(error.contains(&format!("block={block} ")));
        assert!(error.contains(cause));
    }
    for (offset, cause) in [(24, "IdentityConflict"), (40, "WrongVolume")] {
        let mut bytes = original.clone();
        bytes[offset] = 2;
        seal(&mut bytes, 0, B - 4);
        fs::write(&path, bytes).unwrap();
        let error = command(&path, 4, "corrupt");
        assert!(error.contains(cause));
    }
    for n in [0, B, original.len() - 1, original.len() - B] {
        fs::write(&path, &original[..n]).unwrap();
        command(&path, 4, "corrupt");
    }
}

#[test]
fn refuses_live_writer_nonregular_paths_and_repair_options() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    format(&path, BLOCKS, VOLUME).unwrap();
    let original = fs::read(&path).unwrap();
    let writer = Image::open(&path).unwrap();
    command(&path, 32, "io_error");
    drop(writer);
    let link = dir.path().join("link");
    symlink(&path, &link).unwrap();
    command(&link, 32, "io_error");
    let missing = dir.path().join("absent");
    for p in [dir.path(), &missing, Path::new("/dev/null")] {
        let result = Command::new(BIN).arg("fsck").arg(p).output().unwrap();
        assert_eq!(result.status.code(), Some(32));
    }
    assert!(!missing.exists());
    for args in [
        vec![],
        vec!["--repair"],
        vec!["--repair", "image"],
        vec!["image", "--repair"],
    ] {
        let result = Command::new(BIN)
            .current_dir(dir.path())
            .arg("fsck")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(64));
    }
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn intact_checkpoint_descriptor_must_agree_with_the_installed_catalog() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    for create in [format, format_paged, format_incremental] {
        create(&path, BLOCKS, VOLUME).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        // The first metadata entry is the compact catalog or page zero.
        // Keep both controls complete, the root binding intact, and the
        // homes valid. The obsolete payload may already have been reused.
        bytes[3 * B + 72] ^= 1;
        seal(&mut bytes, 3, B - 5);
        bytes[4 * B..5 * B].fill(0xbb);
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            inspect(&path).unwrap().state,
            JournalState::Clean { sequence: 1 }
        );
        assert!(command(&path, 4, "corrupt").contains("InvalidRecord(Conflict)"));
        fs::remove_file(&path).unwrap();
    }
}
