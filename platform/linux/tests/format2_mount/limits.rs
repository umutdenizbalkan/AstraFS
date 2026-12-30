// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Full groups, many inodes, large directories, large files, several groups and
//! small limits.

use crate::{
    DATA_CHECK, DIGESTS, Mounted, PLAIN, Rng, clean, format,
    model::PAGE,
    sessions::{TIGHT, free, until},
};
use nix::{errno::Errno, sys::statvfs::statvfs};
use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
    process::Command,
};
use tempfile::tempdir;

fn code<T: std::fmt::Debug>(result: io::Result<T>) -> Errno {
    Errno::from_raw(result.unwrap_err().raw_os_error().unwrap())
}

/// Write until the group is full. Returns the length.
pub fn fill(path: &Path, chunk: usize) -> u64 {
    let mut file = File::create(path).unwrap();
    let bytes = vec![5; chunk];
    loop {
        if let Err(error) = file.write_all(&bytes) {
            assert_eq!(error.raw_os_error(), Some(Errno::ENOSPC as i32));
            return file.metadata().unwrap().len();
        }
    }
}

/// Run `body` where no other test runs. A process that another test starts has a copy of
/// every open file until its own program begins. If that is the file just read here, the
/// file stays open after its removal and keeps its blocks, rightly.
pub fn in_its_own_process(name: &str, body: impl FnOnce()) {
    const ALONE: &str = "ASTRAFS_TEST_ALONE";
    if std::env::var_os(ALONE).is_some() {
        return body();
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--include-ignored", "--nocapture"])
        .env(ALONE, "1")
        .output()
        .unwrap();
    let (said, log) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    print!("{said}");
    assert!(out.status.success(), "{log}");
    // A name that matches nothing must not pass.
    assert!(said.contains("test result: ok. 1 passed"), "{said}");
}

fn full(mode: &[&str]) {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 4_000, mode);
    // Without the idle checkpoint only the mount itself can make space.
    let mounted = Mounted::start(&image, &root, &["--idle-checkpoint", "0"]);
    let empty = free(&root);
    let first = fill(&root.join("file"), 128 << 10);
    println!(
        "FULL {} of {empty} blocks, {} left",
        first / PAGE as u64,
        free(&root)
    );
    // What stays is the reserve, which `f_bavail` leaves out.
    assert!(statvfs(&root).unwrap().blocks_available() < 40);
    assert!(first / PAGE as u64 + 560 > empty);
    // Freed blocks wait for a commit or a checkpoint, and removed files for the
    // reclamation. Neither is an error of the application.
    // Memory that was never written makes the kernel cut a write into single pages,
    // and those need more mapping blocks. So no zeros.
    for round in 1..13 {
        fs::remove_file(root.join("file")).unwrap();
        let again = vec![round; first as usize - (16 << 10)];
        fs::write(root.join("file"), &again).unwrap_or_else(|e| {
            let m = root.join("file").metadata().unwrap();
            panic!(
                "round {round}: {e}, {} free, {} of {} bytes, {} blocks",
                free(&root),
                m.len(),
                again.len(),
                m.blocks() / 8
            )
        });
        assert!(fs::read(root.join("file")).unwrap() == again);
    }
    // The same for a file that shrinks and grows, and for single blocks.
    let file = OpenOptions::new()
        .write(true)
        .open(root.join("file"))
        .unwrap();
    let mut rng = Rng::new(3);
    for round in 1..41 {
        let blocks = 1 + rng.below(first as usize / PAGE / 2) as u64;
        let end = first - (16 << 10);
        file.set_len(end - blocks * PAGE as u64).unwrap();
        let bytes = vec![round; blocks as usize * PAGE];
        file.write_all_at(&bytes, end - bytes.len() as u64).unwrap();
    }
    drop(file);
    // New names find the end too, and removing always works.
    fill(&root.join("rest"), 4 << 10);
    let dir_of = |i: usize| root.join(format!("{i:0>250}"));
    let made = (0..20_000).position(|i| match fs::create_dir(dir_of(i)) {
        Ok(()) => false,
        Err(e) => {
            assert_eq!(e.raw_os_error(), Some(Errno::ENOSPC as i32));
            true
        }
    });
    let made = made.expect("no end of directories");
    println!("FULL {made} directories more, {} left", free(&root));
    (0..made).for_each(|i| fs::remove_dir(dir_of(i)).unwrap());
    fs::remove_file(root.join("rest")).unwrap();
    fs::remove_file(root.join("file")).unwrap();
    until("all blocks", || free(&root) + 1 >= empty);
    mounted.finish();
    clean(&image);
}

#[test]
#[ignore = "requires FUSE"]
fn a_full_group_plain() {
    in_its_own_process("limits::a_full_group_plain", || full(PLAIN));
}

#[test]
#[ignore = "requires FUSE"]
fn a_full_group_with_data_check() {
    in_its_own_process("limits::a_full_group_with_data_check", || full(DATA_CHECK));
}

#[test]
#[ignore = "requires FUSE"]
fn many_inodes_in_one_directory() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 30_000, DIGESTS);
    let mut mounted = Mounted::start(&image, &root, &[]);
    let large = root.join("large");
    fs::create_dir(&large).unwrap();
    let count = 6_000;
    for i in 0..count {
        File::create(large.join(format!("file-{i:05}"))).unwrap();
    }
    let list = |dir: &Path| {
        let names = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name());
        let names: Vec<_> = names.map(|n| n.into_string().unwrap()).collect();
        let unique: BTreeSet<_> = names.iter().cloned().collect();
        assert_eq!(names.len(), unique.len(), "a name twice");
        unique
    };
    assert_eq!(list(&large).len(), count);
    // Names that stay through a listing are in it, whatever else goes and comes.
    let mut listing = fs::read_dir(&large).unwrap();
    let mut seen = BTreeSet::new();
    for i in 0..count {
        if i % 3 == 0 {
            fs::remove_file(large.join(format!("file-{i:05}"))).unwrap();
            fs::write(large.join(format!("other-{i:05}")), "x").unwrap();
        }
        for entry in listing.by_ref().take(1) {
            assert!(seen.insert(entry.unwrap().file_name().into_string().unwrap()));
        }
    }
    seen.extend(listing.map(|e| e.unwrap().file_name().into_string().unwrap()));
    for i in (0..count).filter(|i| i % 3 != 0) {
        assert!(
            seen.contains(&format!("file-{i:05}")),
            "file {i} is not listed"
        );
    }
    mounted.finish();
    assert_eq!(clean(&image).groups[0].inodes, count as u64 + 2);
    mounted = Mounted::start(&image, &root, &[]);
    assert_eq!(list(&large).len(), count);
    assert_eq!(code(fs::remove_dir(&large)), Errno::ENOTEMPTY);
    fs::remove_dir_all(&large).unwrap();
    mounted.finish();
    assert_eq!(clean(&image).groups[0].inodes, 1);
}

#[test]
#[ignore = "requires FUSE"]
fn a_file_above_four_gib() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    // The volume itself is larger, too. The image has holes.
    format(&image, 3 << 20, PLAIN);
    let mut mounted = Mounted::start(&image, &root, &[]);
    let path = root.join("file");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path);
    let file = file.unwrap();
    let mut rng = Rng::new(8);
    let places = [
        0,
        (4 << 30) - 100,
        (4 << 30) + 50_000,
        1 << 40,
        (1 << 43) + 1,
    ];
    let parts: Vec<_> = places.iter().map(|at| (*at, rng.bytes(9_000))).collect();
    for (at, bytes) in &parts {
        file.write_all_at(bytes, *at).unwrap();
    }
    let verify = |file: &File, parts: &[(u64, Vec<u8>)]| {
        let mut got = vec![0; 9_000];
        for (at, bytes) in parts {
            file.read_exact_at(&mut got, *at).unwrap();
            assert!(got == *bytes, "at {at}");
        }
    };
    verify(&file, &parts);
    // Four GiB and more of real blocks, in one file.
    let filled = root.join("filled");
    let mut long = File::create(&filled).unwrap();
    let mut chunk = vec![0; 1 << 20];
    for i in 0..4_200u64 {
        chunk[..8].copy_from_slice(&i.to_le_bytes());
        long.write_all(&chunk).unwrap();
    }
    drop((file, long));
    mounted.finish();
    mounted = Mounted::start(&image, &root, &[]);
    verify(&File::open(&path).unwrap(), &parts);
    let long = File::open(&filled).unwrap();
    assert_eq!(long.metadata().unwrap().len(), 4_200 << 20);
    for i in 0..4_200u64 {
        let mut word = [1; 8];
        long.read_exact_at(&mut word, i << 20).unwrap();
        assert_eq!(u64::from_le_bytes(word), i);
    }
    let file = OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len((4 << 30) + 10).unwrap();
    assert_eq!(file.metadata().unwrap().len(), (4 << 30) + 10);
    drop((file, long));
    fs::remove_file(&filled).unwrap();
    mounted.finish();
    let options = astrafs_core::format2::fsck::Options::default();
    let checked = astrafs_linux::format2::check(&image, options)
        .unwrap()
        .unwrap();
    assert_eq!(checked.report.status(), crate::Status::Clean);
}

#[test]
#[ignore = "requires FUSE"]
fn several_groups() {
    let dir = tempdir().unwrap();
    let image = dir.path().join("image");
    let roots: Vec<_> = (1..=3)
        .map(|i| dir.path().join(format!("root{i}")))
        .collect();
    for root in &roots {
        fs::create_dir(root).unwrap();
    }
    format(&image, 9_000, &["--groups", "3"]);
    let pairs = [(1, &*roots[0]), (3, &*roots[2]), (2, &*roots[1])];
    let mounted = Mounted::groups(&image, &pairs, &[]);
    for (i, root) in roots.iter().enumerate() {
        fs::write(root.join("file"), format!("group {i}")).unwrap();
    }
    let (a, b) = (roots[0].join("file"), roots[1].join("other"));
    assert_eq!(code(fs::rename(&a, &b)), Errno::EXDEV);
    assert_eq!(code(fs::hard_link(&a, &b)), Errno::EXDEV);
    assert_ne!(
        roots[0].metadata().unwrap().dev(),
        roots[1].metadata().unwrap().dev()
    );
    // One full group leaves the others as they are.
    let before = free(&roots[1]);
    fill(&roots[0].join("full"), 128 << 10);
    assert_eq!(free(&roots[1]), before);
    fs::write(&b, vec![1; 1 << 20]).unwrap();
    std::thread::scope(|scope| {
        for root in &roots[1..] {
            scope.spawn(move || {
                for i in 0..200 {
                    fs::write(root.join(format!("f{i}")), [i as u8; 5000]).unwrap();
                }
            });
        }
    });
    mounted.kill();
    crate::sound(&image);
    // One group alone brings back only its own state. The next mount does the rest.
    let one = Mounted::groups(&image, &[(2, &roots[1])], &[]);
    assert_eq!(fs::read(roots[1].join("f199")).unwrap(), [199; 5000]);
    one.finish();
    crate::sound(&image);
    let mounted = Mounted::groups(&image, &pairs, &[]);
    for (i, root) in roots.iter().enumerate() {
        assert_eq!(
            fs::read(root.join("file")).unwrap(),
            format!("group {i}").as_bytes()
        );
    }
    mounted.finish();
    clean(&image);
}

#[test]
#[ignore = "requires FUSE"]
fn the_limit_of_open_files() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 3_000, PLAIN);
    let mounted = Mounted::start(&image, &root, TIGHT);
    let path = root.join("file");
    fs::write(&path, "x").unwrap();
    let mut open = Vec::new();
    let error = loop {
        match File::open(&path) {
            Ok(file) => open.push(file),
            Err(error) => break error,
        }
        assert!(open.len() <= 24);
    };
    assert_eq!(error.raw_os_error(), Some(Errno::ENFILE as i32));
    assert_eq!(open.len(), 24);
    // A size change by name needs none of them.
    nix::unistd::truncate(&path, 5).unwrap();
    // A refused create leaves no file.
    assert_eq!(code(File::create_new(root.join("other"))), Errno::ENFILE);
    assert_eq!(code(root.join("other").metadata()), Errno::ENOENT);
    open.pop();
    // The kernel sends the release without waiting for it.
    until("one free place", || File::open(&path).is_ok());
    drop(open);
    mounted.finish();
    clean(&image);
}

/// Peak memory after work on many files, against that after few. The volume with
/// many is also the larger one.
#[test]
#[ignore = "requires FUSE"]
fn memory_does_not_grow() {
    let peak = |blocks: u64, files: usize| {
        let dir = tempdir().unwrap();
        let (image, root) = (dir.path().join("image"), dir.path().join("root"));
        fs::create_dir(&root).unwrap();
        format(&image, blocks, PLAIN);
        let options = [
            "--cache-mib",
            "1",
            "--open-files",
            "64",
            "--inode-state",
            "16",
        ];
        let mounted = Mounted::start(&image, &root, &options);
        for i in 0..files {
            fs::write(root.join(format!("file{i}")), [1; 100]).unwrap();
        }
        for entry in fs::read_dir(&root).unwrap() {
            fs::read(entry.unwrap().path()).unwrap();
        }
        let peak = mounted.memory("VmHWM");
        mounted.finish();
        peak
    };
    let (few, many) = (peak(20_000, 300), peak(2_000_000, 12_000));
    println!("MEMORY {few} KiB with 300 files, {many} KiB with 12000");
    // The cache budget, and as much again for what the allocator keeps.
    assert!(many < few + 2048, "{few} {many}");
}
