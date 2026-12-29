// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a mount says about its recovery. Each damaged image exists twice. The
//! check looks at one copy without a write, and the mount recovers the other. What
//! both say is held against what this file knows itself: which write came last,
//! where its bytes lie, and the raw descriptors in the ring.

use crate::{
    ASTRAFS, DATA_CHECK, DIGESTS, MODES, Mounted, OPT_IN, PLAIN, Rng, clean, format,
    recorder::{Event, Fault, Recorder},
    report,
};
use astrafs_core::{
    BLOCK_SIZE,
    format2::{
        fsck::{Code, Detail, Status},
        journal::scan::DiscardCause,
        layout::{GroupLayout, TailSlot},
    },
};
use nix::errno::Errno;
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::{TempDir, tempdir};

const B: usize = BLOCK_SIZE;
const BLOCKS: u64 = 2_500;
const QUIET: [&str; 2] = ["--idle-checkpoint", "0"];
const COUNTS: [&str; 3] = ["--idle-checkpoint", "0", "--stats"];

/// A group that a kill has left with live transactions. The last two wrote one
/// block each: to `first`, then to `second`.
struct Volume {
    dir: TempDir,
    image: PathBuf,
    root: PathBuf,
    group: GroupLayout,
    /// The images right before and right after the last write.
    earlier: Vec<u8>,
    bytes: Vec<u8>,
    inodes: [u64; 2],
}

/// The contents of `first` and `second`.
fn text(i: usize) -> Vec<u8> {
    Rng::new(70 + i as u64).bytes(B)
}

/// A descriptor, decoded here and not by the scanner.
#[derive(Clone, Copy, Debug)]
struct Raw {
    block: u64,
    sequence: u64,
    images: u64,
}

impl Volume {
    fn new(mode: &[&str]) -> Self {
        let dir = tempdir().unwrap();
        let (image, root) = (dir.path().join("image"), dir.path().join("root"));
        fs::create_dir(&root).unwrap();
        format(&image, BLOCKS, mode);
        let mounted = Mounted::start(&image, &root, &QUIET);
        let files = ["first", "second"].map(|n| File::create_new(root.join(n)).unwrap());
        let inodes = [0, 1].map(|i| files[i].metadata().unwrap().ino());
        files[0].write_all_at(&text(0), 0).unwrap();
        let earlier = fs::read(&image).unwrap();
        files[1].write_all_at(&text(1), 0).unwrap();
        mounted.kill();
        let bytes = fs::read(&image).unwrap();
        let group = report(&image).groups[0].group;
        Self {
            dir,
            image,
            root,
            group,
            earlier,
            bytes,
            inodes,
        }
    }

    /// The descriptors of the last epoch in order.
    fn ring(&self) -> Vec<Raw> {
        let word = |block: u64, at: usize| {
            let at = block as usize * B + at;
            u64::from_le_bytes(self.bytes[at..at + 8].try_into().unwrap())
        };
        let ring = self.group.ring_start()..self.group.ring_start() + self.group.ring_len();
        let magic = u64::from_le_bytes(*b"AFS2JDSC");
        let all: Vec<_> = ring.filter(|b| word(*b, 0) == magic).collect();
        let epoch = all.iter().map(|b| word(*b, 72)).max().unwrap();
        let own = all.iter().filter(|b| word(**b, 72) == epoch);
        let mut own: Vec<_> = own
            .map(|b| Raw {
                block: *b,
                sequence: word(*b, 48),
                images: word(*b, 32) >> 48,
            })
            .collect();
        own.sort_by_key(|r| r.sequence);
        // The two writes and at least the creation of their files.
        assert!(own.len() >= 4, "{own:?}");
        own
    }

    /// Where the contents of a file lie.
    fn place(&self, file: usize) -> u64 {
        let mut all = self.bytes.chunks(B).enumerate();
        let found = all.find(|(_, b)| *b == text(file)).unwrap().0;
        assert!(all.all(|(_, b)| b != text(file)));
        found as u64
    }

    fn flip(&mut self, block: u64) {
        self.bytes[block as usize * B + 200] ^= 0x40;
    }

    fn store(&self) {
        fs::write(&self.image, &self.bytes).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

/// The lines beside the warning of the opt-in and the counts at the unmount.
pub fn lines(log: &str) -> Vec<String> {
    let own = log.lines().filter(|l| l.starts_with("astrafs: "));
    own.filter(|l| !l.contains("MountStats") && !l.contains("is experimental"))
        .map(Into::into)
        .collect()
}

/// Take out the lines about reads that met a wrong digest. There is one for each block.
fn without_reads(said: Vec<String>, damaged: &[u64]) -> Vec<String> {
    let of_read = |line: &String| line.contains("do not match their digest");
    let (reads, rest): (Vec<_>, Vec<_>) = said.into_iter().partition(of_read);
    assert_eq!(reads.len(), damaged.len(), "{reads:?}");
    for block in damaged {
        let place = format!("block {block} do not match");
        assert!(reads.iter().any(|l| l.contains(&place)), "{reads:?}");
    }
    rest
}

/// The check of a copy. It issues no write and no flush.
fn examined(volume: &Volume) -> crate::Checked {
    volume.store();
    let recorder = Recorder::start(&volume.image);
    let checked = report(&recorder.image());
    assert_eq!(recorder.len(), 0, "the check wrote something");
    recorder.stop();
    assert!(fs::read(&volume.image).unwrap() == volume.bytes);
    checked
}

fn eio(result: std::io::Result<Vec<u8>>) {
    assert_eq!(result.unwrap_err().raw_os_error(), Some(Errno::EIO as i32));
}

/// The accepted state: what each file holds, or that it cannot be read.
fn holds(volume: &Volume, files: [Option<&[u8]>; 2]) {
    for ((name, expected), inode) in ["first", "second"].iter().zip(files).zip(volume.inodes) {
        let path = volume.path(name);
        assert_eq!(path.metadata().unwrap().ino(), inode);
        match expected {
            Some(bytes) => assert!(fs::read(&path).unwrap() == bytes, "{name}"),
            None => {
                assert_eq!(path.metadata().unwrap().len(), B as u64);
                eio(fs::read(&path));
            }
        }
    }
}

/// Damaged data blocks are all that the check still finds, or nothing.
fn rest(volume: &Volume, damaged: &[u64]) {
    let checked = report(&volume.image);
    let found: Vec<_> = checked
        .findings
        .iter()
        // Advisory. It lags behind plain data writes on a sound volume, too.
        .filter(|f| f.code != Code::FreeCount)
        .map(|f| (f.code, f.block.unwrap()))
        .collect();
    let expected: Vec<_> = damaged.iter().map(|b| (Code::Digest, *b)).collect();
    assert_eq!(found, expected);
    if damaged.is_empty() {
        assert_eq!(checked.report.status(), Status::Clean);
    }
    assert_eq!(checked.groups[0].transactions, 0);
}

/// Recover, use the group, unmount with a checkpoint, and do it once more.
/// Returns what the first mount said.
fn recovered(
    volume: &Volume,
    options: &[&str],
    files: [Option<&[u8]>; 2],
    damaged: &[u64],
) -> Vec<String> {
    volume.store();
    let mounted = Mounted::start(&volume.image, &volume.root, options);
    holds(volume, files);
    // The group takes changes.
    fs::write(volume.path("third"), "3").unwrap();
    let said = without_reads(lines(&mounted.finish()), damaged);
    rest(volume, damaged);
    let mounted = Mounted::start(&volume.image, &volume.root, &QUIET);
    holds(volume, files);
    assert_eq!(fs::read(volume.path("third")).unwrap(), b"3");
    fs::remove_file(volume.path("third")).unwrap();
    // Nothing is left to say about the recovery. This is why the first mount has to say it.
    assert_eq!(without_reads(lines(&mounted.finish()), damaged), [""; 0]);
    rest(volume, damaged);
    said
}

fn contains(line: &str, parts: &[String]) {
    for part in parts {
        assert!(line.contains(part), "{part}: {line}");
    }
}

/// Nothing happened, or an ordinary replay. The default says nothing, and the
/// counts tell both apart.
#[test]
#[ignore = "requires FUSE"]
fn a_sound_journal_is_quiet() {
    for mode in MODES {
        let volume = Volume::new(mode);
        let live = volume.ring();
        let newest = live.last().unwrap().sequence;
        let checked = examined(&volume);
        assert_eq!(checked.groups[0].transactions, live.len() as u64);
        assert_eq!(checked.groups[0].discarded, None);
        let files = [text(0), text(1)];
        let files = [Some(&files[0][..]), Some(&files[1][..])];
        assert_eq!(recovered(&volume, &QUIET, files, &[]), [""; 0]);
        let said = recovered(&volume, &COUNTS, files, &[]);
        assert_eq!(said.len(), 1, "{said:?}");
        let images: u64 = live.iter().map(|r| r.images).sum();
        contains(
            &said[0],
            &[
                "group 1: recovery: ".into(),
                format!("newest transaction {newest}, "),
                format!("{} replayed with {images} images", live.len()),
                "0 discarded, 0 damaged".into(),
                "0 tail copies repaired, 0 summary blocks rebuilt".into(),
            ],
        );
        // The same volume after an orderly end.
        let mounted = Mounted::start(&volume.image, &volume.root, &COUNTS);
        let said = lines(&mounted.finish());
        contains(&said[0], &["0 replayed with 0 images, 0 discarded".into()]);
        clean(&volume.image);
    }
}

/// One wrong byte in a journal image of the newest transaction.
#[test]
#[ignore = "requires FUSE"]
fn a_discard_after_a_bad_image_is_reported() {
    for mode in MODES {
        let mut volume = Volume::new(mode);
        let newest = *volume.ring().last().unwrap();
        for i in [0, newest.images - 1] {
            let sound = volume.bytes.clone();
            let ring = volume.group.ring_index(newest.block).unwrap();
            let place = volume.group.ring_address(ring + 1 + i);
            let entry = newest.block as usize * B + 80 + 16 * i as usize;
            let home = u64::from_le_bytes(sound[entry..entry + 8].try_into().unwrap());
            volume.flip(place);
            let checked = examined(&volume);
            let (sequence, cause) = checked.groups[0].discarded.unwrap();
            assert_eq!(sequence, newest.sequence);
            let DiscardCause::Image {
                entry: at,
                home: its,
                ..
            } = cause
            else {
                panic!("{cause:?}");
            };
            assert_eq!((u64::from(at), its), (i, home));
            let said = recovered(&volume, &QUIET, [Some(&text(0)), Some(b"")], &[]);
            println!("DISCARD,{mode:?},{said:?}");
            assert_eq!(said.len(), 1, "{said:?}");
            contains(
                &said[0],
                &[
                    "warning: group 1: recovery discards".into(),
                    format!("newest transaction {}, ", newest.sequence),
                    format!("descriptor is at block {}: ", newest.block),
                    format!("journal image {i} at block {place} for block {home} is not valid"),
                    // It does not say that an acknowledged change is lost.
                    "The journal cannot tell which".into(),
                    format!("continues after transaction {}.", newest.sequence - 1),
                ],
            );
            volume.bytes = sound;
        }
    }
}

/// One wrong byte in the data of the newest transaction, with one flush.
#[test]
#[ignore = "requires FUSE"]
fn a_discard_after_bad_data_is_reported() {
    let mut volume = Volume::new(DATA_CHECK);
    let newest = *volume.ring().last().unwrap();
    let place = volume.place(1);
    volume.flip(place);
    let checked = examined(&volume);
    let (sequence, cause) = checked.groups[0].discarded.unwrap();
    assert_eq!(sequence, newest.sequence);
    let DiscardCause::Data(damage) = cause else {
        panic!("{cause:?}");
    };
    let found = (damage.inode, damage.logical, damage.physical);
    assert_eq!(found, (volume.inodes[1], 0, place));
    let said = recovered(&volume, &QUIET, [Some(&text(0)), Some(b"")], &[]);
    println!("DISCARD,data,{said:?}");
    assert_eq!(said.len(), 1, "{said:?}");
    contains(
        &said[0],
        &[
            format!("newest transaction {}, ", newest.sequence),
            format!(
                "data block that it wrote is damaged: inode {}, file block 0, block {place}.",
                volume.inodes[1]
            ),
            format!("continues after transaction {}.", newest.sequence - 1),
        ],
    );
}

/// The same with two flushes: recovery reads no data, so it has nothing to say. The
/// read finds it, and without digests nothing does.
#[test]
#[ignore = "requires FUSE"]
fn bad_data_with_two_flushes_is_not_a_discard() {
    for mode in [PLAIN, DIGESTS] {
        let mut volume = Volume::new(mode);
        let place = volume.place(1);
        volume.flip(place);
        assert_eq!(examined(&volume).groups[0].discarded, None);
        let mut wrong = text(1);
        wrong[200] ^= 0x40;
        let digests = mode == DIGESTS;
        let second = (!digests).then_some(&wrong[..]);
        let damaged: &[u64] = if digests { &[place] } else { &[] };
        let said = recovered(&volume, &QUIET, [Some(&text(0)), second], damaged);
        assert_eq!(said, [""; 0]);
    }
}

/// Damaged data of a transaction that has to stay, because a later one follows or
/// because its installation had begun.
#[test]
#[ignore = "requires FUSE"]
fn installed_damage_is_reported() {
    for covered in [false, true] {
        let mut volume = Volume::new(DATA_CHECK);
        let live = volume.ring();
        let newest = live.last().unwrap().sequence;
        let file = usize::from(covered);
        if covered {
            // A recovery that ends right behind its floor record: fence, two
            // copies, flush.
            volume.store();
            let recorder = Recorder::start(&volume.image);
            Mounted::start(&recorder.image(), &volume.root, &QUIET).finish();
            let log = recorder.stop();
            let writes = |n: usize| matches!(log.events[n], Event::Write(..));
            assert_eq!([0, 1, 2, 3].map(writes), [false, true, true, false]);
            log.cut(4, 4, &mut Rng::new(1), &volume.image);
            volume.bytes = fs::read(&volume.image).unwrap();
        }
        let (place, inode) = (volume.place(file), volume.inodes[file]);
        volume.flip(place);
        let checked = examined(&volume);
        let group = &checked.groups[0];
        assert_eq!(group.discarded, None);
        assert_eq!(group.tail.unwrap().floor, if covered { newest } else { 0 });
        assert_eq!(group.transactions, live.len() as u64);
        let found = checked
            .findings
            .iter()
            .find(|f| f.code == Code::JournalData);
        let Detail::Data(damage) = found.unwrap().detail else {
            panic!("{found:?}");
        };
        let found = (damage.inode, damage.logical, damage.physical);
        assert_eq!(found, (inode, 0, place));

        let mut files = [Some(text(0)), Some(text(1))];
        files[file] = None;
        let files = [files[0].as_deref(), files[1].as_deref()];
        let said = recovered(&volume, &QUIET, files, &[place]);
        println!("DAMAGE,covered={covered},{said:?}");
        assert_eq!(said.len(), 1, "{said:?}");
        // The first file was written by the last transaction but one.
        let sequence = newest - u64::from(!covered);
        contains(
            &said[0],
            &[
                format!("warning: group 1: transaction {sequence} is kept"),
                format!("damaged: inode {inode}, file block 0, block {place}"),
            ],
        );
        // A write of the whole block repairs it.
        let mounted = Mounted::start(&volume.image, &volume.root, &QUIET);
        let name = ["first", "second"][file];
        let target = OpenOptions::new().write(true).open(volume.path(name));
        target.unwrap().write_all_at(&text(file), 0).unwrap();
        mounted.finish();
        clean(&volume.image);
    }
}

/// Several damaged blocks of several files in two transactions. Each line names the
/// transaction that wrote the block and the place in its file.
#[test]
#[ignore = "requires FUSE"]
fn each_damaged_block_names_its_transaction() {
    let dir = tempdir().unwrap();
    let (image, root) = (dir.path().join("image"), dir.path().join("root"));
    fs::create_dir(&root).unwrap();
    format(&image, BLOCKS, DATA_CHECK);
    let mounted = Mounted::start(&image, &root, &QUIET);
    let files = ["first", "second"].map(|n| File::create_new(root.join(n)).unwrap());
    let inodes = [0, 1].map(|i| files[i].metadata().unwrap().ino());
    let block = |file: usize, at: u64| Rng::new(1_000 * (file as u64 + 1) + at).bytes(B);
    let write = |file: usize, blocks: std::ops::Range<u64>| {
        let bytes: Vec<_> = blocks.clone().flat_map(|at| block(file, at)).collect();
        files[file].write_all_at(&bytes, blocks.start * B as u64)
    };
    // One transaction each. The last one keeps the others from being the newest.
    write(0, 5..9).unwrap();
    write(1, 0..3).unwrap();
    write(0, 20..21).unwrap();
    mounted.kill();
    drop(files);
    let mut bytes = fs::read(&image).unwrap();
    let newest = report(&image).groups[0].newest;
    let mut expected = Vec::new();
    for (back, file, at) in [(2, 0, 5), (2, 0, 7), (2, 0, 8), (1, 1, 0), (1, 1, 2)] {
        let mut all = bytes.chunks(B).enumerate();
        let place = all.find(|(_, b)| *b == block(file, at)).unwrap().0;
        expected.push(format!(
            "astrafs: warning: group 1: transaction {} is kept, but a data block that it wrote \
             is damaged: inode {}, file block {at}, block {place}",
            newest - back,
            inodes[file]
        ));
        bytes[place * B + 99] ^= 0x10;
    }
    fs::write(&image, &bytes).unwrap();
    let mounted = Mounted::start(&image, &root, &QUIET);
    let said = lines(&mounted.finish());
    println!("DAMAGE,{said:#?}");
    assert_eq!(said, expected);
}

/// A lost copy of the selected tail and a damaged summary block. Recovery mends
/// both without a loss, so only the counts have them.
#[test]
#[ignore = "requires FUSE"]
fn repairs_are_in_the_counts() {
    for mode in MODES {
        for tail in [false, true] {
            let mut volume = Volume::new(mode);
            let selected = report(&volume.image).groups[0].tail.unwrap();
            let slot = TailSlot::for_count(selected.k).copies()[1];
            let place = match tail {
                true => volume.group.tail_address(slot),
                false => volume.group.summary_start(),
            };
            volume.flip(place);
            let checked = examined(&volume);
            // The check does not judge a summary that a replay may write.
            let found = checked.findings.iter().any(|f| f.block == Some(place));
            assert_eq!(found, tail, "{:?}", checked.findings);
            let files = [text(0), text(1)];
            let files = [Some(&files[0][..]), Some(&files[1][..])];
            assert_eq!(recovered(&volume, &QUIET, files, &[]), [""; 0]);
            let said = recovered(&volume, &COUNTS, files, &[]);
            println!("REPAIR,{mode:?},{said:?}");
            let part = match tail {
                true => format!("1 tail copies repaired at block {place}, 0 summary blocks"),
                false => "0 tail copies repaired, 1 summary blocks rebuilt".into(),
            };
            contains(&said[0], &[part]);
        }
    }
}

/// Run a mount that has to fail, and return what it says.
fn fails(image: &Path, root: &Path) -> String {
    let mut command = Command::new(ASTRAFS);
    let out = command
        .arg("mount")
        .arg(image)
        .arg(root)
        .arg(OPT_IN)
        .output();
    let out = out.unwrap();
    assert!(!out.status.success());
    String::from_utf8(out.stderr).unwrap()
}

/// A refusal names its reason and place, and writes nothing.
#[test]
#[ignore = "requires FUSE"]
fn a_refusal_names_its_evidence() {
    for mode in MODES {
        for lost in [false, true] {
            let mut volume = Volume::new(mode);
            let ring = volume.ring();
            let before = ring[ring.len() - 2];
            let newest = ring[ring.len() - 1];
            if lost {
                // Its descriptor never arrived, and the next transaction did.
                let at = before.block as usize * B;
                volume.bytes[at..at + B].fill(0);
            } else {
                volume.flip(before.block + 1);
            }
            volume.store();
            let recorder = Recorder::start(&volume.image);
            let log = fails(&recorder.image(), &volume.root);
            assert_eq!(recorder.len(), 0, "{log}");
            recorder.stop();
            println!("REFUSAL,{mode:?},{log}");
            let evidence = match lost {
                true => format!(
                    "GapEvidence {{ position: {}, epoch: 1, sequence: {}, examined: {}",
                    newest.block,
                    newest.sequence,
                    before.sequence - 1
                ),
                false => format!("FollowedImage {{ sequence: {}, entry: 0", before.sequence),
            };
            contains(
                &log,
                &["group 1".into(), "Nothing was written".into(), evidence],
            );
            assert!(!log.contains("discards"), "{log}");
        }
    }
}

/// The descriptor of the newest transaction is gone and nothing else shows that
/// there was one. The mount is quiet, although an acknowledged write is lost. So
/// silence does not prove that nothing was lost. The counts must not suggest it
/// either: they are the same as for a volume where that write never began.
#[test]
#[ignore = "requires FUSE"]
fn silence_is_no_proof() {
    for mode in MODES {
        let mut volume = Volume::new(mode);
        let newest = *volume.ring().last().unwrap();
        let at = newest.block as usize * B;
        let never = volume.earlier.clone();
        assert_ne!(volume.bytes[at..at + B], never[at..at + B]);
        volume.bytes[at..at + B].copy_from_slice(&never[at..at + B]);
        assert_eq!(examined(&volume).groups[0].discarded, None);
        let files = [Some(&text(0)[..]), Some(&b""[..])];
        assert_eq!(recovered(&volume, &QUIET, files, &[]), [""; 0]);
        let lost = recovered(&volume, &COUNTS, files, &[]);
        volume.bytes = never;
        let never = recovered(&volume, &COUNTS, files, &[]);
        assert_eq!(lost, never);
        println!("SILENCE,{mode:?},{lost:?}");
        contains(
            &lost[0],
            &[
                "0 discarded".into(),
                format!("sequence: {}", newest.sequence),
            ],
        );
    }
}

/// The last flush of the recovery fails. Its tail may have arrived, and then no
/// scan shows the discard again. The report came before that.
#[test]
#[ignore = "requires FUSE"]
fn a_discard_is_reported_before_the_evidence_goes() {
    for mode in MODES {
        let mut volume = Volume::new(mode);
        let newest = *volume.ring().last().unwrap();
        volume.flip(newest.block + 1);
        assert!(examined(&volume).groups[0].discarded.is_some());
        let recorder = Recorder::start(&volume.image);
        // Fence, floor record, homes, final tail.
        recorder.arm(Fault::Flush { skip: 3 });
        let log = fails(&recorder.image(), &volume.root);
        assert!(recorder.fired(), "{log}");
        assert_eq!(recorder.writes_and_flushes(0).1, 3);
        contains(
            &log,
            &[
                format!(
                    "recovery discards the newest transaction {}",
                    newest.sequence
                ),
                "recovery failed: Io { step: TailFlush".into(),
            ],
        );
        // All of its writes have arrived.
        let checked = report(&recorder.image());
        assert_eq!(checked.groups[0].discarded, None);
        recorder.stop();
        drop(volume.dir);
    }
}
