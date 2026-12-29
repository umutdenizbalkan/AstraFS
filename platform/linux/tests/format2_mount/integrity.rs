// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Damaged file contents from outside (AFS-INTEGRITY1). An image at rest gets a wrong block.
//! Then the real command checks it without a write, and a real mount reads it, through the
//! page cache and around it.

use crate::{
    ASTRAFS, Checked, FSCK, MODES, Mounted, PLAIN, Rng, clean, format,
    recorder::{Fault, Op, Recorder},
    report,
    reports::lines,
    sessions::{free, until},
};
use astrafs_core::format2::{Context, anchor::Anchor, envelope::Generation, layout::TailSlot};
use nix::{errno::Errno, libc::O_DIRECT};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::{TempDir, tempdir};

const B: usize = 4096;
const QUIET: [&str; 2] = ["--idle-checkpoint", "0"];
/// The first block at 4 GiB.
const FAR: u64 = 1 << 20;

/// The number of a file, its block there and the block of the image.
type Place = (usize, u64, u64);

const NAMES: [&str; 5] = ["inline", "tree", "sparse", "healthy", "far"];
/// The last byte of each file is byte 100 of its last block.
const TAIL: usize = 100;

/// The mapping of a file in its stored inode record.
#[derive(Debug, PartialEq, Eq)]
enum Fork {
    /// First file block and number of blocks of each item in the record itself.
    Inline(Vec<(u64, u32)>),
    Tree,
}

/// The forks in the inode leaf of an image at rest, by their offsets in `doc/format1.md`.
fn forks(image: &[u8], checked: &Checked, digests: bool) -> BTreeMap<u64, Fork> {
    let block = |at: u64| &image[at as usize * B..][..B];
    let word = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let half = |b: &[u8], at: usize| usize::from(u16::from_le_bytes([b[at], b[at + 1]]));
    let ctx = Context::new(checked.choice.decoded(), 1).unwrap();
    let group = &checked.groups[0];
    let newest = Generation::AtMost(group.newest);
    let anchor = block(ctx.group.start()).try_into().unwrap();
    let anchor = Anchor::decode(anchor, newest, &ctx).unwrap();
    // A small volume has one leaf.
    assert_eq!(anchor.inode_root_level, 0);
    let leaf = block(anchor.inode_root);
    assert_eq!(&leaf[..8], b"AFS2INOD");
    assert_eq!(half(leaf, 38) as u64, group.inodes);
    let records = leaf[64..].chunks(256).take(half(leaf, 38));
    let fork = |r: &[u8]| {
        let items = &r[136..136 + half(r, 122)];
        match r[18] {
            1 => {
                let (mut at, mut all) = (0, Vec::new());
                while at < items.len() {
                    let count = u32::from_le_bytes(items[at + 16..at + 20].try_into().unwrap());
                    assert_eq!(items[at + 20], 1, "a written item");
                    all.push((word(items, at), count));
                    at += 40 + if digests { 8 * count as usize } else { 0 };
                }
                assert_eq!(at, items.len());
                Some(Fork::Inline(all))
            }
            2 => Some(Fork::Tree),
            _ => None,
        }
    };
    records
        .filter_map(|r| Some((word(r, 0), fork(r)?)))
        .collect()
}

struct Volume {
    dir: TempDir,
    image: PathBuf,
    root: PathBuf,
    bytes: Vec<u8>,
    /// The written blocks of each file, and its size.
    files: Vec<(BTreeMap<u64, Vec<u8>>, u64)>,
    inodes: Vec<u64>,
    target: String,
    link: u64,
}

fn is_eio<T: std::fmt::Debug>(result: io::Result<T>) {
    assert_eq!(result.unwrap_err().raw_os_error(), Some(Errno::EIO as i32));
}

/// One `pread` with memory at a block boundary.
fn pread(file: &File, at: u64, length: usize) -> io::Result<Vec<u8>> {
    let mut space = vec![0xee; length + B];
    let from = space.as_ptr().align_offset(B);
    let out = &mut space[from..from + length];
    let count = file.read_at(out, at)?;
    Ok(out[..count].to_vec())
}

fn open(path: &Path, direct: bool) -> File {
    let flags = if direct { O_DIRECT } else { 0 };
    let mut options = OpenOptions::new();
    options.read(true).custom_flags(flags).open(path).unwrap()
}

impl Volume {
    fn new(mode: &[&str]) -> Self {
        let dir = tempdir().unwrap();
        let (image, root) = (dir.path().join("image"), dir.path().join("root"));
        fs::create_dir(&root).unwrap();
        format(&image, 2_500, mode);
        let mut rng = Rng::new(31);
        let mut files = Vec::new();
        let mounted = Mounted::start(&image, &root, &QUIET);
        // Bytes of one call have one item. A file with an inline mapping takes one call, its
        // tail included: a second transaction makes a second item, and with digests two items
        // for five blocks need 120 bytes of the 112. Every second block of the tree file is
        // written twice, so it has an item each.
        let tail = |at| vec![(at, 0, TAIL)];
        let writes: [Vec<(u64, usize, usize)>; 5] = [
            vec![(0, 3, TAIL)],
            std::iter::once((0, 24, 0))
                .chain((0..12).map(|i| (2 * i, 1, 0)))
                .chain(tail(24))
                .collect(),
            vec![(0, 1, 0), (FAR - 1, 2, 0), (FAR + 1, 0, TAIL)],
            vec![(0, 30, 0), (30, 0, TAIL)],
            vec![(FAR - 1, 2, TAIL)],
        ];
        for (name, writes) in NAMES.iter().zip(writes) {
            let file = File::create_new(root.join(name)).unwrap();
            let mut blocks = BTreeMap::new();
            for (at, count, rest) in writes {
                let mut bytes = rng.bytes(count * B + rest);
                file.write_all_at(&bytes, at * B as u64).unwrap();
                // Zeros behind the end of the file.
                bytes.resize(bytes.len().next_multiple_of(B), 0);
                blocks.extend((at..).zip(bytes.chunks(B).map(<[u8]>::to_vec)));
            }
            let last = *blocks.keys().last().unwrap();
            files.push((blocks, last * B as u64 + TAIL as u64));
        }
        let target = "t".repeat(300);
        symlink(&target, root.join("link")).unwrap();
        let inode = |n: &str| root.join(n).symlink_metadata().unwrap().ino();
        let inodes = NAMES.map(inode).to_vec();
        let link = inode("link");
        mounted.finish();
        let checked = clean(&image);
        let bytes = fs::read(&image).unwrap();
        // The names say what is stored, or a test would damage another form than it claims.
        let digests = mode != PLAIN;
        let forks = forks(&bytes, &checked, digests);
        let form = |i: usize| &forks[&inodes[i]];
        assert_eq!(*form(0), Fork::Inline(vec![(0, 4)]), "{mode:?}");
        assert_eq!(*form(1), Fork::Tree, "{mode:?}");
        assert_eq!(*form(2), Fork::Tree, "{mode:?}");
        assert_eq!(*form(4), Fork::Inline(vec![(FAR - 1, 3)]), "{mode:?}");
        Self {
            dir,
            image,
            root,
            bytes,
            files,
            inodes,
            target,
            link,
        }
    }

    /// Where a file block lies, by its bytes.
    fn place(&self, file: usize, at: u64) -> Place {
        let wanted = &self.files[file].0[&at];
        let mut all = self.bytes.chunks(B).enumerate();
        let block = all.find(|(_, b)| b == wanted).unwrap().0;
        assert!(all.all(|(_, b)| b != wanted));
        (file, at, block as u64)
    }

    /// Read every block alone, and then across the bad ones. `image` is what the device has.
    /// Without digests these bytes come back as they are, up to the end of the file.
    fn reads(&self, bad: &[Place], image: &[u8], direct: bool, digests: bool) {
        for (i, (blocks, size)) in self.files.iter().enumerate() {
            let harmed = |at: u64| bad.iter().find(|b| (b.0, b.1) == (i, at));
            let file = open(&self.root.join(NAMES[i]), direct);
            let expected = |at: u64| {
                let zeros = [0; B];
                let block = match (harmed(at), blocks.get(&at)) {
                    (Some((_, _, block)), _) => &image[*block as usize * B..][..B],
                    (None, Some(block)) => block,
                    (None, None) => &zeros,
                };
                block[..B.min((size - at * B as u64) as usize)].to_vec()
            };
            // From the bad block itself, before any other request. Every time.
            for (_, at, _) in bad.iter().filter(|b| b.0 == i) {
                for _ in 0..2 {
                    let found = pread(&file, at * B as u64, B);
                    if digests {
                        is_eio(found);
                    } else {
                        assert!(found.unwrap() == expected(*at), "{i} {at}");
                    }
                }
            }
            // Holes behind and before a block, too.
            let near = blocks
                .keys()
                .flat_map(|at| [at.saturating_sub(1), *at, at + 1]);
            for at in near.filter(|at| at * (B as u64) < *size) {
                let found = pread(&file, at * B as u64, B);
                if digests && harmed(at).is_some() {
                    is_eio(found);
                } else {
                    assert!(found.unwrap() == expected(at), "{i} {at}");
                }
            }
            // One long call. An earlier part may arrive, and nothing after the bad block.
            let first = bad.iter().filter(|b| b.0 == i).map(|b| b.1).min();
            let start = first.map_or(0, |at| at.saturating_sub(3));
            let file = open(&self.root.join(NAMES[i]), direct);
            let length = 64 * B;
            match (pread(&file, start * B as u64, length), first) {
                (Ok(found), Some(first)) if digests => {
                    assert!(!found.is_empty(), "a false end of the file");
                    assert!(found.len() as u64 <= (first - start) * B as u64);
                    for (at, page) in (start..).zip(found.chunks(B)) {
                        assert!(page == &expected(at)[..page.len()], "{i} {at}");
                    }
                }
                (Err(e), Some(_)) if digests => {
                    assert_eq!(e.raw_os_error(), Some(Errno::EIO as i32));
                }
                (found, _) => {
                    let found = found.unwrap();
                    let end = (*size - start * B as u64).min(length as u64);
                    assert_eq!(found.len() as u64, end);
                    for (at, page) in (start..).zip(found.chunks(B)) {
                        assert!(page == expected(at), "{i} {at}");
                    }
                }
            }
        }
    }

    /// Both checks of the real command, on a device that would show a write.
    fn checked(&self, bad: &[Place], link: bool, digests: bool) {
        let recorder = Recorder::start(&self.image);
        let before = fs::read(&self.image).unwrap();
        let ask = |options: &[&str]| {
            let mut command = Command::new(ASTRAFS);
            command.arg("check").arg(recorder.image()).args(options);
            let out = command.output().unwrap();
            assert!(out.stderr.is_empty(), "{out:?}");
            (
                out.status.code().unwrap(),
                String::from_utf8(out.stdout).unwrap(),
            )
        };
        // Each file has blocks of its own, and the target of the link is one more.
        let written = self.files.iter().map(|f| f.0.len()).sum::<usize>() + 1;
        let (code, text) = ask(&[]);
        assert_eq!(code, 0, "{text}");
        let line = format!(
            "data=not_requested written_blocks={written} compared_blocks=0 mismatched_blocks=0\n"
        );
        assert!(
            text.starts_with("status=clean ") && text.contains(&line),
            "{text}"
        );
        let (code, text) = ask(&["--data"]);
        let (wrong, state, compared) = match digests {
            true => (bad.len() + usize::from(link), "compared", written),
            false => (0, "unverifiable", 0),
        };
        assert_eq!(code, if wrong == 0 { 0 } else { 4 }, "{text}");
        let line = format!(
            "data={state} written_blocks={written} compared_blocks={compared} \
             mismatched_blocks={wrong}\n"
        );
        assert!(text.contains(&line), "{line} {text}");
        assert_eq!(text.matches("finding=digest ").count(), wrong.min(8));
        if digests && wrong <= 8 {
            for (file, at, block) in bad {
                let inode = self.inodes[*file];
                let line =
                    format!("finding=digest group=1 block={block} inode={inode} logical={at} ");
                assert!(text.contains(&line), "{line} {text}");
            }
        }
        assert_eq!(recorder.writes_and_flushes(0), (0, 0));
        recorder.stop();
        assert!(fs::read(&self.image).unwrap() == before);
    }

    /// All of it for one damaged image.
    fn judge(&self, bad: &[Place], digests: bool, change: impl Fn(&mut [u8])) {
        let mut bytes = self.bytes.clone();
        for (_, _, block) in bad {
            change(&mut bytes[*block as usize * B..][..B]);
        }
        fs::write(&self.image, &bytes).unwrap();
        self.checked(bad, false, digests);
        for direct in [false, true] {
            let mounted = Mounted::start(&self.image, &self.root, &QUIET);
            self.reads(bad, &bytes, direct, digests);
            assert_eq!(
                fs::read_link(self.root.join("link")).unwrap().to_str(),
                Some(&*self.target)
            );
            // The group still takes changes.
            fs::write(self.root.join("new"), "new").unwrap();
            fs::remove_file(self.root.join("new")).unwrap();
            let mut said = lines(&mounted.finish());
            said.sort();
            let mut wanted: Vec<_> = bad
                .iter()
                .filter(|_| digests)
                .map(|b| self.line(*b))
                .collect();
            wanted.sort();
            assert_eq!(said, wanted);
        }
    }

    fn line(&self, (file, at, block): Place) -> String {
        format!(
            "astrafs: warning: group 1: the contents of inode {}, file block {at}, block {block} \
             do not match their digest. Requests that need the block fail",
            self.inodes[file]
        )
    }
}

/// First, middle and last block of both mapping forms, both sides of 4 GiB, a byte behind the
/// end of a file, several blocks at once, and old contents.
#[test]
#[ignore = "requires FUSE"]
fn a_wrong_block_is_an_error_at_its_place() {
    for mode in MODES {
        let volume = Volume::new(mode);
        let digests = mode != PLAIN;
        let place = |file, at| volume.place(file, at);
        for bad in [
            vec![],
            vec![place(0, 0)],
            vec![place(0, 1)],
            vec![place(0, 2)],
            vec![place(1, 0)],
            vec![place(1, 11)],
            vec![place(1, 23)],
            vec![place(2, FAR - 1)],
            vec![place(2, FAR)],
            vec![place(4, FAR - 1)],
            vec![place(4, FAR)],
            vec![
                place(0, 1),
                place(1, 5),
                place(1, 6),
                place(1, 17),
                place(2, 0),
            ],
        ] {
            volume.judge(&bad, digests, |b| b[1_234] ^= 8);
        }
        // The last block of each file: a byte that it has, and one behind its end.
        let tails = [
            place(0, 3),
            place(1, 24),
            place(2, FAR + 1),
            place(4, FAR + 1),
        ];
        for tail in tails {
            volume.judge(&[tail], digests, |b| b[TAIL - 1] ^= 1);
            volume.judge(&[tail], digests, |b| b[4_000] ^= 1);
        }
        // A lost write: the block still has what another file had there.
        volume.judge(&[place(1, 7)], digests, |b| {
            b.copy_from_slice(&volume.files[3].0[&9]);
        });
        volume.judge(&[place(1, 8)], digests, |b| b.fill(0));
        // More than the check shows of one kind.
        let many: Vec<_> = (0..24).map(|at| place(1, at)).collect();
        volume.judge(&many, digests, |b| b[0] ^= 1);
        println!("MOUNTED,{mode:?},images=23");
    }
}

/// A partial write needs the old bytes and fails. A whole block is a repair by the
/// application. The target of a long symlink fails like contents.
#[test]
#[ignore = "requires FUSE"]
fn writes_and_links_over_damage() {
    for mode in [MODES[1], MODES[2]] {
        let volume = Volume::new(mode);
        let bad = volume.place(1, 5);
        let mut bytes = volume.bytes.clone();
        bytes[bad.2 as usize * B] ^= 1;
        let mut all = volume.bytes.chunks(B);
        let link = all
            .position(|b| b.starts_with(volume.target.as_bytes()))
            .unwrap();
        bytes[link * B + 4_000] ^= 1;
        fs::write(&volume.image, &bytes).unwrap();
        volume.checked(&[bad], true, true);
        let mounted = Mounted::start(&volume.image, &volume.root, &QUIET);
        let mut options = OpenOptions::new();
        // Around the cache, or the kernel reads the page before it writes.
        let options = options.read(true).write(true).custom_flags(O_DIRECT);
        let file = options.open(volume.root.join("tree")).unwrap();
        let at = 5 * B as u64;
        for _ in 0..2 {
            is_eio(file.write_all_at(b"part", at + 9));
            is_eio(fs::read_link(volume.root.join("link")));
        }
        let new = Rng::new(5).bytes(B);
        file.write_all_at(&new, at).unwrap();
        file.sync_data().unwrap();
        assert!(pread(&file, at, B).unwrap() == new);
        file.write_all_at(b"part", at + 9).unwrap();
        fs::remove_file(volume.root.join("link")).unwrap();
        drop(file);
        let said = lines(&mounted.finish());
        assert_eq!(said.len(), 2, "{said:?}");
        assert_eq!(said[0], volume.line(bad));
        let line = format!(
            "inode {}, file block 0, block {link} do not match",
            volume.link
        );
        assert!(said[1].contains(&line), "{said:?}");
        clean(&volume.image);
        drop(volume.dir);
    }
}

/// The last name of an open file is gone, and then its block changes on the device. The open
/// file reports it, and so does the check of what a kill leaves.
#[test]
#[ignore = "requires FUSE"]
fn an_open_file_without_a_name_is_guarded() {
    for mode in MODES {
        let digests = mode != PLAIN;
        let volume = Volume::new(mode);
        let bad = volume.place(1, 9);
        // The server refuses an image that somebody else has changed. This one hides that.
        let recorder = Recorder::start(&volume.image);
        let mounted = Mounted::start(&recorder.image(), &volume.root, &QUIET);
        let file = open(&volume.root.join("tree"), true);
        let before = free(&volume.root);
        fs::remove_file(volume.root.join("tree")).unwrap();
        assert_eq!(file.metadata().unwrap().nlink(), 0);
        let at = 9 * B as u64;
        assert!(pread(&file, at, B).unwrap() == volume.files[1].0[&9]);
        recorder.change(bad.2 as usize, |b| b[..16].fill(0));
        let found = pread(&file, at, B);
        match digests {
            true => is_eio(found),
            false => assert_eq!(found.unwrap()[..16], [0; 16]),
        }
        assert!(pread(&file, at + B as u64, B).unwrap() == volume.files[1].0[&10]);
        mounted.kill_under(|| drop(file));
        let checked = report(&recorder.image());
        let digest = checked
            .findings
            .iter()
            .filter(|f| f.block == Some(bad.2))
            .count();
        assert_eq!(digest, usize::from(digests), "{:?}", checked.findings);
        assert_eq!(checked.groups[0].orphans, 1);
        // The next mount removes the file in the background. That needs no contents.
        let mounted = Mounted::start(&recorder.image(), &volume.root, &[]);
        let blocks = volume.files[1].0.len() as u64;
        until("the blocks of the file", || {
            free(&volume.root) >= before + blocks
        });
        assert!(!volume.root.join("tree").exists());
        let said = mounted.finish();
        assert_eq!(lines(&said), [""; 0]);
        clean(&recorder.image());
        recorder.stop();
    }
}

/// A wrong digest, a device that cannot read and damaged metadata have lines of their own.
/// The check calls an unreadable block an I/O error, and gives no report.
#[test]
#[ignore = "requires FUSE"]
fn each_kind_of_failure_has_its_own_line() {
    for mode in MODES {
        let volume = Volume::new(mode);
        let bad = volume.place(0, 1);
        let recorder = Recorder::start(&volume.image);
        let block = bad.2 as usize;
        recorder.arm(Fault::Read { block });
        let mut command = Command::new(ASTRAFS);
        let out = command
            .arg("check")
            .arg(recorder.image())
            .arg("--data")
            .output();
        let out = out.unwrap();
        let text = String::from_utf8(out.stderr).unwrap();
        if mode == PLAIN {
            // It has no reason to read the block.
            assert!(out.status.success() && text.is_empty(), "{text}");
        } else {
            assert!(!out.status.success() && out.stdout.is_empty());
            let line = format!("group=1 block={block} ");
            assert!(
                text.starts_with("status=io_error") && text.contains(&line),
                "{text}"
            );
        }
        let mounted = Mounted::start(&recorder.image(), &volume.root, &QUIET);
        let file = open(&volume.root.join("inline"), true);
        for _ in 0..2 {
            is_eio(pread(&file, B as u64, B));
        }
        drop(file);
        let (code, said) = mounted.stop();
        assert_ne!(code, 0);
        let said = lines(&said);
        let place = format!(
            "the device cannot read inode {}, file block 1, block {block}: ",
            volume.inodes[0]
        );
        assert_eq!(
            said.iter().filter(|l| l.contains(&place)).count(),
            1,
            "{said:?}"
        );
        assert!(!said.iter().any(|l| l.contains("digest")), "{said:?}");
        recorder.stop();

        // The mapping leaf of the tree file.
        let mut bytes = volume.bytes.clone();
        // The journal has copies of it. Only the home is at its own address.
        let mut leaves = Vec::new();
        for (at, page) in bytes.chunks_mut(B).enumerate() {
            if page.starts_with(b"AFS2EXTT") && page[8..16] == (at as u64).to_le_bytes() {
                page[2_000] ^= 1;
                leaves.push(format!("block {at}"));
            }
        }
        fs::write(&volume.image, &bytes).unwrap();
        let mounted = Mounted::start(&volume.image, &volume.root, &QUIET);
        is_eio(fs::read(volume.root.join("tree")));
        let (_, said) = mounted.stop();
        let said = lines(&said);
        let metadata = |l: &&String| {
            l.contains("metadata is damaged") && leaves.iter().any(|at| l.contains(at))
        };
        assert_eq!(
            said.iter().filter(metadata).count(),
            1,
            "{leaves:?} {said:?}"
        );
        assert!(!said.iter().any(|l| l.contains("their digest")), "{said:?}");
    }
}

/// A read that fails in either of two groups ends both commands with an I/O error, exit 32 and
/// 8, the exact place, and nothing on standard output: not even the group before it. The next
/// try is good.
#[test]
#[ignore = "requires FUSE"]
fn a_failed_read_gives_no_report() {
    let dir = tempdir().unwrap();
    let (image, a, b) = (
        dir.path().join("image"),
        dir.path().join("a"),
        dir.path().join("b"),
    );
    format(&image, 1_402, &["--experimental-digests", "--groups", "2"]);
    let mut rng = Rng::new(8);
    let contents = [rng.bytes(3 * B), rng.bytes(3 * B)];
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    let mounted = Mounted::groups(&image, &[(1, &a), (2, &b)], &QUIET);
    fs::write(a.join("file"), &contents[0]).unwrap();
    fs::write(b.join("file"), &contents[1]).unwrap();
    mounted.finish();
    let groups = clean(&image).groups;
    let bytes = fs::read(&image).unwrap();
    let recorder = Recorder::start(&image);
    let ask = |program: &str, first: &str, last: &[&str]| {
        let mut command = Command::new(program);
        command.arg(first).arg(recorder.image()).args(last);
        let out = command.output().unwrap();
        let text = |b| String::from_utf8(b).unwrap();
        (
            out.status.code().unwrap(),
            text(out.stdout),
            text(out.stderr),
        )
    };
    let native = || ask(ASTRAFS, "check", &["--data"]);
    let good = native();
    assert_eq!((good.0, &*good.2), (0, ""));
    assert!(
        good.1
            .contains("data=compared written_blocks=6 compared_blocks=6 mismatched")
    );
    for (group, contents) in groups.iter().zip(&contents) {
        let layout = group.group;
        let data = bytes.chunks(B).position(|b| *b == contents[B..2 * B]);
        for block in [
            layout.tail_address(TailSlot::ALL[0]),
            (layout.start()..)
                .find(|b| layout.ring_index(*b) == Some(7))
                .unwrap(),
            layout.start(),
            data.unwrap() as u64,
        ] {
            recorder.arm(Fault::Read {
                block: block as usize,
            });
            let (code, out, err) = native();
            assert_eq!((code, &*out), (32, ""), "{err}");
            let line = format!(
                "status=io_error format=2 group={} block={block} ",
                layout.id()
            );
            assert!(err.starts_with(&line), "{line} {err}");
            // The helper reads no contents.
            if Some(block as usize) != data {
                let (code, out, err) = ask(FSCK, "-n", &[]);
                assert_eq!((code, &*out), (8, ""), "{err}");
                assert!(err.starts_with(&line), "{line} {err}");
            }
            // No block has this number.
            recorder.arm(Fault::Read { block: usize::MAX });
            assert_eq!(native(), good);
        }
    }
    assert_eq!(recorder.writes_and_flushes(0), (0, 0));
    recorder.stop();
    assert!(fs::read(&image).unwrap() == bytes);
}

/// `failed_blocks` counts requests, not places: each repetition too, and those behind the
/// last line. The lines are another matter, one for each place and at most 64.
#[test]
#[ignore = "requires FUSE"]
fn the_count_has_every_failed_request() {
    const BLOCKS: usize = 70;
    for mode in [MODES[1], MODES[2]] {
        let dir = tempdir().unwrap();
        let (image, root) = (dir.path().join("image"), dir.path().join("root"));
        fs::create_dir(&root).unwrap();
        format(&image, 1_500, mode);
        let contents = Rng::new(12).bytes((BLOCKS + 1) * B);
        let mounted = Mounted::start(&image, &root, &QUIET);
        fs::write(root.join("file"), &contents).unwrap();
        mounted.finish();
        clean(&image);
        // Every block but the last.
        let mut bytes = fs::read(&image).unwrap();
        for block in contents[..BLOCKS * B].chunks(B) {
            let at = bytes.chunks(B).position(|b| b == block).unwrap();
            bytes[at * B] ^= 1;
        }
        fs::write(&image, &bytes).unwrap();
        // Which blocks, how often each, and the lines of that.
        for (places, times, named) in [(0, 5, 0), (1, 1, 1), (1, 7, 1), (64, 2, 64), (70, 3, 65)] {
            let options = ["--idle-checkpoint", "0", "--stats"];
            let mounted = Mounted::start(&image, &root, &options);
            let file = open(&root.join("file"), true);
            for _ in 0..times {
                for at in 0..places {
                    is_eio(pread(&file, (at * B) as u64, B));
                }
                let good = pread(&file, (BLOCKS * B) as u64, B).unwrap();
                assert!(good == contents[BLOCKS * B..]);
            }
            drop(file);
            // A write that needs the old bytes is one failed request as well.
            let mut options = OpenOptions::new();
            let file = options.write(true).custom_flags(O_DIRECT);
            let file = file.open(root.join("file")).unwrap();
            for at in 0..places {
                is_eio(file.write_all_at(b"part", (at * B) as u64 + 9));
            }
            drop(file);
            let said = mounted.finish();
            let stats = said.lines().find(|l| l.contains("MountStats")).unwrap();
            let count = format!(" failed_blocks: {} ", places * (times + 1));
            assert!(stats.contains(&count), "{count} {stats}");
            let warned = |what: &str| said.lines().filter(|l| l.contains(what)).count();
            assert_eq!(warned("do not match their digest"), places.min(64));
            assert_eq!(warned("at more than 64 places"), usize::from(places > 64));
            assert_eq!(warned("astrafs: warning: group 1: "), named, "{said}");
        }
    }
}

/// Requests below the server for 200 random overwrites, for each phase apart. The commits
/// are what an acknowledged sync waits for. `doc/integrity1.md` has the rows.
#[test]
#[ignore = "requires FUSE"]
fn traffic_by_phase() {
    const N: usize = 200;
    for tree in [false, true] {
        for data_only in [false, true] {
            let mut rows = Vec::new();
            for mode in MODES {
                let dir = tempdir().unwrap();
                let (image, root) = (dir.path().join("image"), dir.path().join("root"));
                fs::create_dir(&root).unwrap();
                format(&image, 4_500, mode);
                let recorder = Recorder::start(&image);
                let options = ["--idle-checkpoint", "0", "--stats"];
                let mounted = Mounted::start(&recorder.image(), &root, &options);
                let mut rng = Rng::new(3);
                let file = File::create_new(root.join("file")).unwrap();
                let blocks = if tree { 64 } else { 1 };
                file.write_all_at(&rng.bytes(blocks * B), 0).unwrap();
                if tree {
                    for at in (0..64).step_by(4) {
                        file.write_all_at(&rng.bytes(B), at * B as u64).unwrap();
                    }
                }
                file.sync_all().unwrap();
                drop(file);
                mounted.finish();

                let count = |range: std::ops::Range<usize>| {
                    let trace = recorder.trace();
                    let of =
                        |f: fn(&Op) -> bool| trace[range.clone()].iter().filter(|o| f(o)).count();
                    [
                        of(|o| matches!(o, Op::Read(_))),
                        of(|o| matches!(o, Op::Write(_))),
                        of(|o| matches!(o, Op::Flush)),
                    ]
                };
                let start = recorder.trace().len();
                let mounted = Mounted::start(&recorder.image(), &root, &options);
                let mut options = OpenOptions::new();
                let options = options.read(true).write(true).custom_flags(O_DIRECT);
                let file = options.open(root.join("file")).unwrap();
                let ready = recorder.trace().len();
                for _ in 0..N {
                    // Another version of the whole file, or one block among many items.
                    let at = rng.below(blocks);
                    file.write_all_at(&rng.bytes(B), (at * B) as u64).unwrap();
                    if data_only {
                        file.sync_data().unwrap();
                    } else {
                        file.sync_all().unwrap();
                    }
                }
                drop(file);
                let used = recorder.trace().len();
                let said = mounted.finish();
                let end = recorder.trace().len();
                // The server counts commits and checkpoints for itself.
                let stats = said.lines().find(|l| l.contains("MountStats")).unwrap();
                let number = |name: &str| {
                    let from = stats.split(&format!(" {name}: ")).nth(1).unwrap();
                    let end = from.find(|c: char| !c.is_ascii_digit()).unwrap();
                    from[..end].parse::<usize>().unwrap()
                };
                let commits = [number("commit_writes"), number("commit_flushes")];
                let (all, last) = (count(ready..used), count(used..end));
                assert_eq!(number("commits"), N, "{stats}");
                assert_eq!(commits[0] + number("checkpoint_writes"), all[1] + last[1]);
                assert_eq!(commits[1] + number("checkpoint_flushes"), all[2] + last[2]);
                let between = [all[1] - commits[0], all[2] - commits[1]];
                println!(
                    "TRAFFIC,{mode:?},{},data_only={data_only},N={N},reads={},commits={commits:?} \
                     ,checkpoints={} {between:?},unmount={last:?},mount={:?}",
                    if tree {
                        "4 KiB in a tree"
                    } else {
                        "4 KiB in the inode"
                    },
                    all[0],
                    number("checkpoints") - 1,
                    count(start..ready),
                );
                rows.push(commits);
                recorder.stop();
                clean(&image);
            }
            // Digests add no write to a commit here, and the last mode saves one flush.
            assert_eq!(rows[0], rows[1]);
            assert_eq!(rows[1][0], rows[2][0]);
            assert_eq!([rows[1][1], rows[2][1]], [2 * N, N]);
        }
    }
}
