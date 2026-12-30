// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Random sessions against a model, with parallel readers, open files that lose
//! their names, and remounts. Then the lifetime of removed inodes.

use crate::{
    DATA_CHECK, DIGESTS, MODES, Mounted, PLAIN, Rng, clean, format,
    model::{PAGE, Session},
    seeds,
};
use nix::{
    errno::Errno,
    fcntl::{FallocateFlags, OFlag, fallocate},
    sys::statvfs::statvfs,
};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::Path,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

/// Limits so small that every table is full at times.
pub const TIGHT: &[&str] = &[
    "--cache-mib",
    "0",
    "--open-files",
    "24",
    "--inode-state",
    "1",
    "--pinned-blocks",
    "250",
    "--held-extents",
    "1",
    "--threads",
    "2",
    "--idle-checkpoint",
    "0.05",
];

/// Readers of one file that a writer changes page by page. Each page names its
/// version in every word, so a page of two versions shows.
fn readers(dir: &Path, stop: &AtomicBool, versions: &[AtomicU64], reads: &AtomicU64) {
    // Around the page cache. The kernel copies a cached page without a lock, so it can
    // tear one that is being written, as for other file systems.
    let mut direct = OpenOptions::new();
    direct.read(true).custom_flags(OFlag::O_DIRECT.bits());
    let file = direct.open(dir.join("shared")).unwrap();
    let mut rng = Rng::new(reads.fetch_add(1, Ordering::Relaxed));
    let mut page = [0; PAGE];
    let mut newest = vec![0; versions.len()];
    while !stop.load(Ordering::Relaxed) {
        let at = rng.below(versions.len());
        file.read_exact_at(&mut page, (at * PAGE) as u64).unwrap();
        let after = versions[at].load(Ordering::SeqCst);
        let (words, _) = page.as_chunks::<8>();
        let version = u64::from_le_bytes(words[0]);
        assert!(words.iter().all(|w| *w == words[0]), "a torn page");
        assert!(newest[at] <= version && version <= after + 1, "an old page");
        newest[at] = version;
        reads.fetch_add(1, Ordering::Relaxed);
    }
}

fn session(mode: &[&str], seed: u64, options: &[&str]) {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 6_000, mode);
    let work = root.join("work");
    let mut mounted = Mounted::start(&image, &root, options);
    fs::create_dir(&work).unwrap();
    let mut session = Session::new(&work, seed);
    let versions: Vec<_> = (0..64).map(|_| AtomicU64::new(0)).collect();
    fs::write(root.join("shared"), vec![0; 64 * PAGE]).unwrap();
    let reads = AtomicU64::new(0);
    for round in 0..4 {
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| readers(&root, &stop, &versions, &reads));
            }
            scope.spawn(|| {
                let file = OpenOptions::new().write(true).open(root.join("shared"));
                let (file, mut rng) = (file.unwrap(), Rng::new(seed + 1));
                while !stop.load(Ordering::Relaxed) {
                    let at = rng.below(versions.len());
                    let next = versions[at].load(Ordering::SeqCst) + 1;
                    let page = next.to_le_bytes().repeat(PAGE / 8);
                    file.write_all_at(&page, (at * PAGE) as u64).unwrap();
                    versions[at].store(next, Ordering::SeqCst);
                }
            });
            // The other threads end also after a failure here.
            let steps = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for step in 0..150 {
                    session
                        .step()
                        .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
                    if step % 50 == 49 {
                        session.check();
                    }
                }
            }));
            stop.store(true, Ordering::Relaxed);
            steps.unwrap_or_else(|e| std::panic::resume_unwind(e));
        });
        if round == 3 {
            break;
        }
        session.close_all();
        mounted.finish();
        clean(&image);
        mounted = Mounted::start(&image, &root, options);
        session.check();
    }
    session.close_all();
    mounted.finish();
    clean(&image);
    assert!(reads.load(Ordering::Relaxed) > 100);
}

#[test]
#[ignore = "requires FUSE"]
fn sessions_plain() {
    for seed in seeds(100, 4) {
        session(PLAIN, seed, &[]);
    }
}

#[test]
#[ignore = "requires FUSE"]
fn sessions_digests() {
    for seed in seeds(200, 4) {
        session(DIGESTS, seed, &[]);
    }
}

#[test]
#[ignore = "requires FUSE"]
fn sessions_data_check() {
    for seed in seeds(300, 4) {
        session(DATA_CHECK, seed, &[]);
    }
}

#[test]
#[ignore = "requires FUSE"]
fn sessions_with_tight_limits() {
    for (seed, mode) in seeds(400, 3).into_iter().zip(MODES.iter().cycle()) {
        session(mode, seed, TIGHT);
    }
}

pub fn free(dir: &Path) -> u64 {
    statvfs(dir).unwrap().blocks_free()
}

/// Wait for the background work.
pub fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "waited for {what}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// A file of `items` single blocks between holes.
fn scattered(path: &Path, items: usize) -> File {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path);
    let file = file.unwrap();
    for i in 0..items {
        file.write_all_at(&[7; PAGE], (2 * i * PAGE) as u64)
            .unwrap();
    }
    file
}

#[test]
#[ignore = "requires FUSE"]
fn an_unlinked_file_lives_until_the_last_close() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 6_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let empty = free(&root);
    let path = root.join("file");
    let first = scattered(&path, 300);
    let second = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    fs::remove_file(&path).unwrap();
    let used = free(&root);
    assert!(used + 300 <= empty);
    // It reads, grows and shrinks without a name.
    second.write_all_at(&[9; 10], 5).unwrap();
    let mut bytes = [0; 16];
    first.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(bytes, [7, 7, 7, 7, 7, 9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 7]);
    first.set_len(3).unwrap();
    assert_eq!(
        (
            second.metadata().unwrap().len(),
            second.metadata().unwrap().nlink()
        ),
        (3, 0)
    );
    drop(first);
    assert_eq!(second.read_at(&mut bytes, 0).unwrap(), 3);
    drop(second);
    until("the blocks of the file", || free(&root) == empty);
    mounted.finish();
    let checked = clean(&image);
    assert_eq!(checked.groups[0].orphans, 0);
}

#[test]
#[ignore = "requires FUSE"]
fn a_removed_directory_stays_known() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 6_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let (inner, path) = (root.join("inner"), root.join("inner/below"));
    fs::create_dir_all(&path).unwrap();
    // One is open, and of the other the kernel knows only the inode.
    let open = File::open(&path).unwrap();
    fs::remove_dir(&path).unwrap();
    let mut known = OpenOptions::new();
    known.read(true).custom_flags(OFlag::O_PATH.bits());
    let known = known.open(&inner).unwrap();
    fs::remove_dir(&inner).unwrap();
    for handle in [&open, &known] {
        let meta = handle.metadata().unwrap();
        assert!(meta.is_dir() && meta.nlink() == 0);
        use std::os::fd::AsRawFd;
        let again = format!("/proc/self/fd/{}", handle.as_raw_fd());
        assert_eq!(fs::read_dir(&again).unwrap().count(), 0);
        let made = fs::write(format!("{again}/file"), "x").unwrap_err();
        assert_eq!(made.raw_os_error(), Some(Errno::ENOENT as i32));
    }
    drop((open, known));
    mounted.finish();
    clean(&image);
}

/// What a kill leaves to free: the rest of a long truncate and of a long removal, and
/// many files that were removed while open. It ends after the next mount, a
/// transaction for each file at least, and other requests go on in between.
#[test]
#[ignore = "requires FUSE"]
fn reclamation_goes_on_after_a_mount() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 20_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let empty = free(&root);
    let open: Vec<_> = (0..800)
        .map(|i| {
            let path = root.join(format!("open{i}"));
            fs::write(&path, [1; PAGE]).unwrap();
            let file = fs::File::open(&path).unwrap();
            fs::remove_file(&path).unwrap();
            file
        })
        .collect();
    let long = scattered(&root.join("long"), 1_000);
    drop(scattered(&root.join("gone"), 1_000));
    // The first steps only: the kill comes at once.
    long.set_len(1).unwrap();
    fs::remove_file(root.join("gone")).unwrap();
    mounted.kill();
    drop((long, open));
    crate::sound(&image);
    assert!(crate::report(&image).groups[0].orphans >= 800);

    let mounted = Mounted::start(&image, &root, &[]);
    assert_eq!(fs::read(root.join("long")).unwrap(), [7]);
    // New files do not wait for the end of the work.
    let made = 20;
    for i in 0..made {
        fs::write(root.join(format!("new{i}")), "x").unwrap();
    }
    let left = empty - free(&root);
    println!("RECLAIM {left} blocks in use after {made} files");
    assert!(left > 2 * made + 100);
    // Two blocks for `long`, its inode, and one for each new file and its share.
    until("the blocks of all files", || {
        free(&root) + 2 * made + 8 >= empty
    });
    mounted.finish();
    assert_eq!(clean(&image).groups[0].orphans, 0);
}

/// A write past the end of a file whose truncate is not finished waits for it, and
/// the application sees no error.
#[test]
#[ignore = "requires FUSE"]
fn growth_waits_for_a_pending_truncate() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, 20_000, PLAIN);
    let mounted = Mounted::start(&image, &root, &[]);
    let file = scattered(&root.join("file"), 3_000);
    for size in [100, 5_000] {
        file.set_len(size).unwrap();
        file.set_len(20_000_000).unwrap();
        file.write_all_at(b"end", 30_000_000).unwrap();
        let mut bytes = vec![1; PAGE];
        file.read_exact_at(&mut bytes, 4 * PAGE as u64).unwrap();
        assert!(bytes.iter().all(|b| *b == 0));
        let mode = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
        fallocate(&file, mode, 0, 40_000_000).unwrap();
        for i in 0..1_000 {
            file.write_all_at(&[7; PAGE], (2 * i * PAGE) as u64)
                .unwrap();
        }
    }
    drop(file);
    mounted.finish();
    clean(&image);
}
