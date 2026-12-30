// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The recovery of several groups at one mount: one after the other, each with one scan,
//! and nothing served before the last one. A [`Recorder`] below the server counts its
//! reads, writes and flushes, so no number here comes from the server itself.

use crate::{
    ASTRAFS, DATA_CHECK, MODES, Mounted, OPT_IN, PLAIN, Rng, clean,
    recorder::{Fault, Op, Recorder},
    report,
    reports::lines,
};
use astrafs_core::{
    BLOCK_SIZE, Block,
    format2::{
        Context,
        fsck::Status,
        journal::tail::Tail,
        layout::{GroupLayout, TailSlot},
    },
};
use std::{
    collections::BTreeMap,
    fs, io,
    ops::Range,
    os::unix::{fs::MetadataExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::{TempDir, tempdir};

const B: usize = BLOCK_SIZE;
const QUIET: [&str; 2] = ["--idle-checkpoint", "0"];
const COUNTS: [&str; 3] = ["--idle-checkpoint", "0", "--stats"];
/// Without a cache every read of the server reaches the image, repeated ones too.
const BARE: [&str; 5] = ["--idle-checkpoint", "0", "--cache-mib", "0", "--stats"];

/// What a kill leaves in the journal of a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Journal {
    /// Never used, or left in an orderly way.
    Clean,
    /// So many files of one block, each with a few transactions.
    Files(usize),
    /// The same, repeated until the live part runs over the end of the ring.
    Wrapped(usize),
}
use Journal::{Clean, Files, Wrapped};

/// A volume with one journal state for each group. It is what a killed mount left.
struct Volume {
    dir: TempDir,
    image: PathBuf,
    roots: Vec<PathBuf>,
    layouts: Vec<GroupLayout>,
    /// Files of each group.
    files: Vec<usize>,
    bytes: Vec<u8>,
}

fn name(i: usize) -> String {
    format!("file{i:04}")
}

fn content(group: usize, i: usize) -> Vec<u8> {
    crate::Rng::new((group * 100_000 + i) as u64 + 1).bytes(B)
}

impl Volume {
    fn new(blocks: u64, journal: u32, mode: &[&str], states: &[Journal]) -> Self {
        let dir = tempdir().unwrap();
        let image = dir.path().join("image");
        let made = Command::new(ASTRAFS)
            .arg("format")
            .arg(&image)
            .arg((2 + blocks * states.len() as u64).to_string())
            .args([OPT_IN, "--journal", &journal.to_string()])
            .args(["--groups", &states.len().to_string()])
            .args(mode)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let roots: Vec<_> = (1..=states.len())
            .map(|i| dir.path().join(format!("root{i}")))
            .collect();
        for root in &roots {
            fs::create_dir(root).unwrap();
        }
        let layouts = report(&image).groups.iter().map(|g| g.group).collect();
        let mut volume = Self {
            dir,
            image,
            roots,
            layouts,
            files: vec![0; states.len()],
            bytes: Vec::new(),
        };
        for (group, state) in states.iter().enumerate() {
            let mut rounds = 0;
            while let Files(count) | Wrapped(count) = *state {
                let id = group as u32 + 1;
                let mounted = Mounted::groups(&volume.image, &volume.pairs(&[id]), &QUIET);
                for _ in 0..count {
                    let i = volume.files[group];
                    fs::write(volume.roots[group].join(name(i)), content(group, i)).unwrap();
                    volume.files[group] += 1;
                }
                mounted.kill();
                rounds += 1;
                let found = &report(&volume.image).groups[group];
                assert!(found.transactions != 0);
                let first = found.group.ring_index(found.tail.unwrap().next).unwrap();
                let used = found.transactions + found.images;
                if !matches!(state, Wrapped(_)) || first + used > found.group.ring_len() {
                    break;
                }
                assert!(rounds < 12, "the ring never wraps");
            }
        }
        volume.bytes = fs::read(&volume.image).unwrap();
        volume
    }

    /// The arguments of a mount of these groups in this order.
    fn pairs(&self, ids: &[u32]) -> Vec<(u32, &Path)> {
        ids.iter()
            .map(|id| (*id, &*self.roots[*id as usize - 1]))
            .collect()
    }

    /// The bytes of a group.
    fn range(&self, id: u32) -> Range<usize> {
        let group = &self.layouts[id as usize - 1];
        group.start() as usize * B..group.end() as usize * B
    }

    fn block(&mut self, block: u64) -> &mut [u8] {
        &mut self.bytes[block as usize * B..][..B]
    }

    /// Try to mount these groups. It has to fail, and no group may be there, neither
    /// before nor after. Returns what it said.
    fn fails(&self, image: &Path, ids: &[u32], options: &[&str]) -> Vec<String> {
        let devices = |v: &Self| -> Vec<_> {
            v.roots
                .iter()
                .map(|r| r.metadata().unwrap().dev())
                .collect()
        };
        let before = devices(self);
        let mut command = Command::new(ASTRAFS);
        command.arg("mount").arg(image).arg("--groups");
        for (id, root) in self.pairs(ids) {
            command.arg(id.to_string()).arg(root);
        }
        let out = command.arg(OPT_IN).args(options).output().unwrap();
        // An abort has no code.
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_eq!(devices(self), before);
        lines(&String::from_utf8(out.stderr).unwrap())
    }

    fn holds(&self, ids: &[u32]) {
        for id in ids {
            let group = *id as usize - 1;
            let root = &self.roots[group];
            assert_eq!(fs::read_dir(root).unwrap().count(), self.files[group]);
            for i in 0..self.files[group] {
                assert!(fs::read(root.join(name(i))).unwrap() == content(group, i));
            }
        }
    }
}

/// The reads, writes and flushes of one mount, by what is at each address.
#[derive(Debug, Default)]
struct Traffic {
    /// Header copies and the end of the volume, before any group.
    discovery: usize,
    flushes: usize,
    writes: usize,
    /// More than one read of the same address, by kind.
    repeated: BTreeMap<&'static str, usize>,
    groups: Vec<Group>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Group {
    tails: usize,
    ring: usize,
    /// Ring reads after the first write to the group.
    late: usize,
    /// Data blocks before the first write to the group: `DATA_CHECK`.
    data: usize,
    summaries: usize,
    bitmaps: usize,
    other: usize,
    writes: usize,
}

fn kind(group: &GroupLayout, block: u64) -> &'static str {
    let (bitmap, summary) = (group.bitmap_start(), group.summary_start());
    if TailSlot::ALL
        .iter()
        .any(|s| group.tail_address(*s) == block)
    {
        "tail"
    } else if group.ring_index(block).is_some() {
        "ring"
    } else if (summary..summary + group.bitmap_blocks().div_ceil(1007)).contains(&block) {
        "summary"
    } else if (bitmap..bitmap + group.bitmap_blocks()).contains(&block) {
        "bitmap"
    } else {
        "other"
    }
}

/// Take a trace apart. Only a recovery flushes in a mount without a change, so what
/// comes behind the last flush belongs to the running mount and is left out.
fn traffic(volume: &Volume, trace: &[Op]) -> Traffic {
    let end = trace
        .iter()
        .rposition(|o| *o == Op::Flush)
        .map_or(0, |i| i + 1);
    let mut all = Traffic {
        groups: vec![Group::default(); volume.layouts.len()],
        ..Traffic::default()
    };
    let mut seen = BTreeMap::new();
    for op in &trace[..end] {
        let block = match op {
            Op::Flush => {
                all.flushes += 1;
                continue;
            }
            Op::Read(block) | Op::Write(block) => *block as u64,
        };
        let inside = |g: &GroupLayout| (g.start()..g.end()).contains(&block);
        let home = volume.layouts.iter().position(inside);
        let what = home.map_or("header", |i| kind(&volume.layouts[i], block));
        let write = matches!(op, Op::Write(_));
        all.writes += usize::from(write);
        if !write {
            let times: &mut usize = seen.entry(block).or_default();
            *times += 1;
            if *times > 1 {
                *all.repeated.entry(what).or_default() += 1;
            }
        }
        let Some(home) = home else {
            assert!(!write);
            all.discovery += 1;
            continue;
        };
        let group = &mut all.groups[home];
        if write {
            group.writes += 1;
            continue;
        }
        match what {
            "tail" => group.tails += 1,
            "ring" => {
                group.ring += 1;
                group.late += usize::from(group.writes != 0);
            }
            "summary" => group.summaries += 1,
            "bitmap" => group.bitmaps += 1,
            _ if group.writes == 0 => group.data += 1,
            _ => group.other += 1,
        }
    }
    all
}

/// One, two and several groups, whatever their journals hold: each ring block is read
/// once and each tail once, no matter how many groups there are.
#[test]
#[ignore = "requires FUSE"]
fn each_group_is_scanned_once() {
    let cases: [(u32, &[Journal]); 6] = [
        (512, &[Files(12)]),
        (512, &[Clean, Clean]),
        (512, &[Files(12), Files(5)]),
        (512, &[Files(9), Clean, Wrapped(25), Files(30)]),
        (1_024, &[Wrapped(60), Files(80)]),
        (4_096, &[Clean, Files(200), Clean]),
    ];
    for mode in MODES {
        for (journal, states) in cases {
            let blocks = u64::from(journal) + 700;
            let volume = Volume::new(blocks, journal, mode, states);
            let recorder = Recorder::start(&volume.image);
            let ids: Vec<_> = (1..=states.len() as u32).rev().collect();
            let mounted = Mounted::groups(&recorder.image(), &volume.pairs(&ids), &BARE);
            let seen = traffic(&volume, &recorder.trace());
            println!("TRAFFIC,{mode:?},J={journal},{states:?},{seen:?}");
            let r = journal as usize - 4;
            for (group, state) in seen.groups.iter().zip(states) {
                assert_eq!(
                    (group.ring, group.late, group.tails),
                    (r, 0, 4),
                    "{state:?}"
                );
                assert_eq!(group.other, 0);
                assert!(group.data <= journal as usize - 2);
                // Each file of one block is one data block of a live transaction.
                let checked = mode == DATA_CHECK && *state != Clean;
                assert_eq!(group.data != 0, checked, "{state:?}");
                assert!(group.summaries <= 1 && group.bitmaps == 0);
            }
            // The headers are read to find the format and again to open the volume.
            assert_eq!(seen.repeated.keys().collect::<Vec<_>>(), [&"header"]);
            volume.holds(&ids);
            mounted.finish();
            fs::copy(recorder.image(), &volume.image).unwrap();
            recorder.stop();
            clean(&volume.image);
            assert!(volume.dir.path().exists());
        }
    }
}

/// The same reads for the largest journal of a volume in one group.
#[test]
#[ignore = "requires FUSE"]
fn the_largest_ring_is_scanned_once() {
    let volume = Volume::new(66_300, 65_536, PLAIN, &[Files(60)]);
    let recorder = Recorder::over(&volume.image);
    let mounted = Mounted::groups(&recorder.image(), &volume.pairs(&[1]), &BARE);
    let seen = traffic(&volume, &recorder.trace());
    println!("TRAFFIC,largest,{seen:?}");
    let group = &seen.groups[0];
    assert_eq!((group.ring, group.late, group.tails), (65_532, 0, 4));
    volume.holds(&[1]);
    mounted.finish();
}

/// Why the recovery of a group refuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Damage {
    /// All four tail blocks are bad.
    Tails,
    /// The first live transaction has no descriptor, and later ones exist.
    Gap,
    /// The scan accepts the group, and no publication count is left.
    Counter,
}

impl Damage {
    const ALL: [Self; 3] = [Self::Tails, Self::Gap, Self::Counter];

    fn apply(self, volume: &mut Volume, id: u32) {
        let checked = report(&volume.image);
        let context = Context::new(checked.choice.decoded(), id).unwrap();
        let tail = checked.groups[id as usize - 1].tail.unwrap();
        match self {
            Self::Tails => {
                for slot in TailSlot::ALL {
                    volume.block(context.group.tail_address(slot))[100] ^= 0xff;
                }
            }
            Self::Gap => volume.block(tail.next).fill(0),
            Self::Counter => {
                let spent = Tail {
                    k: u64::MAX - 1,
                    ..tail
                };
                for slot in TailSlot::ALL {
                    volume.block(context.group.tail_address(slot)).fill(0);
                }
                for slot in spent.slot().copies() {
                    let mut page: Block = [0; B];
                    spent.encode_at(slot, &context, &mut page).unwrap();
                    volume
                        .block(context.group.tail_address(slot))
                        .copy_from_slice(&page);
                }
            }
        }
        fs::write(&volume.image, &volume.bytes).unwrap();
    }

    fn reason(self) -> &'static str {
        match self {
            Self::Tails => "recovery refuses: no journal tail is valid (NoValidTail(",
            Self::Gap => {
                "recovery refuses: the journal shows that a transaction is lost (GapEvidence {"
            }
            Self::Counter => "recovery refuses: a journal counter is used up (Error {",
        }
    }
}

fn groups(what: &str, ids: &[u32]) -> String {
    let all: Vec<_> = ids.iter().map(u32::to_string).collect();
    match ids.len() {
        0 => String::new(),
        1 => format!(" {what}: group {}.", all[0]),
        _ => format!(" {what}: groups {}.", all.join(", ")),
    }
}

/// The end of the message, from the first full stop behind the reason.
fn outcome(image: &Path, state: &str, before: &[u32], after: &[u32]) -> String {
    format!(
        "{state}{}{} No group is mounted. Run `astrafs check {}` for a report.",
        groups("Recovered before and complete", before),
        groups("Not examined", after),
        image.display()
    )
}

/// Three groups with live transactions, one of which refuses, as the first, the second
/// and the last, and in several orders. The groups before it have recovered once and for
/// good. It and the groups behind it keep every byte, and the latter are not even read.
#[test]
#[ignore = "requires FUSE"]
fn a_refusal_stops_the_groups_behind_it() {
    for mode in MODES {
        for damage in Damage::ALL {
            let mut volume = Volume::new(1_212, 512, mode, &[Files(7), Files(4), Files(9)]);
            let bad = 2;
            damage.apply(&mut volume, bad);
            let waiting: Vec<_> = report(&volume.image).groups;
            for order in [[2, 1, 3], [1, 2, 3], [3, 2, 1], [3, 1, 2]] {
                for options in [&BARE[..4], &BARE] {
                    fs::write(&volume.image, &volume.bytes).unwrap();
                    let recorder = Recorder::start(&volume.image);
                    let said = volume.fails(&recorder.image(), &order, options);
                    let at = order.iter().position(|id| *id == bad).unwrap();
                    let (before, after) = (&order[..at], &order[at + 1..]);

                    // What it said: with counts one line for each finished group.
                    let counts = options.len() == 5;
                    assert_eq!(said.len(), 1 + if counts { at } else { 0 }, "{said:?}");
                    for (line, id) in said.iter().zip(before).take(if counts { at } else { 0 }) {
                        assert!(line.starts_with(&format!("astrafs: group {id}: recovery: ")));
                    }
                    let state = match at {
                        0 => "Nothing was written.",
                        _ => "Nothing was written to this group.",
                    };
                    let last = said.last().unwrap();
                    let start = format!("astrafs: group {bad}: {}", damage.reason());
                    let end = format!("). {}", outcome(&recorder.image(), state, before, after));
                    assert!(last.starts_with(&start) && last.ends_with(&end), "{last}");

                    // What it did.
                    let seen = traffic_of_all(&volume, &recorder.trace());
                    fs::copy(recorder.image(), &volume.image).unwrap();
                    recorder.stop();
                    let bytes = fs::read(&volume.image).unwrap();
                    assert!(bytes[..2 * B] == volume.bytes[..2 * B]);
                    let same = |id: u32| bytes[volume.range(id)] == volume.bytes[volume.range(id)];
                    for id in before {
                        let group = &seen.groups[*id as usize - 1];
                        assert_eq!((group.ring, group.tails, group.late), (508, 4, 0));
                        assert!(group.writes > 2 && !same(*id));
                    }
                    let group = &seen.groups[bad as usize - 1];
                    assert!(group.ring <= 508 && group.tails == 4 && group.writes == 0);
                    assert!(same(bad));
                    for id in after {
                        assert_eq!(seen.groups[*id as usize - 1], Group::default());
                        assert!(same(*id));
                    }
                    assert_eq!(seen.flushes, 4 * at);
                    assert!(at != 0 || bytes == volume.bytes);

                    // Each other group alone. One that has recovered has no replay left.
                    let found = report(&volume.image).groups;
                    for id in before.iter().chain(after) {
                        let i = *id as usize - 1;
                        let left = match before.contains(id) {
                            true => 0,
                            false => waiting[i].transactions,
                        };
                        assert_eq!(found[i].transactions, left);
                        let one = Mounted::groups(&volume.image, &volume.pairs(&[*id]), &COUNTS);
                        volume.holds(&[*id]);
                        let log = one.finish();
                        assert!(log.contains(&format!(", {left} replayed with ")), "{log}");
                    }
                    let end = fs::read(&volume.image).unwrap();
                    assert!(end[volume.range(bad)] == volume.bytes[volume.range(bad)]);
                }
            }
        }
    }
}

/// As [`traffic`], for a server that is gone: every operation was the recovery's.
fn traffic_of_all(volume: &Volume, trace: &[Op]) -> Traffic {
    let mut trace = trace.to_vec();
    trace.push(Op::Flush);
    let mut seen = traffic(volume, &trace);
    seen.flushes -= 1;
    seen
}

/// Each write and each flush of three recoveries fails once, and each is once the place
/// of a power cut. No operation follows a failure. The groups before the failed one are
/// complete, those behind it are untouched, and the next mount recovers everything.
#[test]
#[ignore = "requires FUSE"]
fn a_recovery_can_stop_anywhere() {
    let mut rng = Rng::new(9);
    for mode in MODES {
        let volume = Volume::new(1_212, 512, mode, &[Files(3), Files(2), Files(3)]);
        let order = [3, 1, 2];
        let recorder = Recorder::start(&volume.image);
        Mounted::groups(&recorder.image(), &volume.pairs(&order), &QUIET).finish();
        // The group of each operation: the one whose blocks were used last.
        let mut current = 0;
        let mut steps = Vec::new();
        for op in recorder.trace() {
            if let Op::Read(block) | Op::Write(block) = op {
                let inside = |g: &GroupLayout| (g.start()..g.end()).contains(&(block as u64));
                if let Some(i) = volume.layouts.iter().position(inside) {
                    current = i as u32 + 1;
                }
            }
            if !matches!(op, Op::Read(_)) {
                steps.push((op, current));
            }
        }
        let log = recorder.stop();
        assert_eq!(log.events.len(), steps.len());
        for cut in 0..=steps.len() {
            log.cut(cut, cut % 5, &mut rng, &volume.image);
            again(&volume);
        }

        let mut kinds = BTreeMap::new();
        for (i, (op, id)) in steps.iter().enumerate() {
            let skip = steps[..i]
                .iter()
                .filter(|(o, _)| (*o == Op::Flush) == (*op == Op::Flush))
                .count();
            fs::write(&volume.image, &volume.bytes).unwrap();
            let recorder = Recorder::start(&volume.image);
            recorder.arm(match op {
                Op::Flush => Fault::Flush { skip },
                _ => Fault::Write { skip },
            });
            let said = volume.fails(&recorder.image(), &order, &QUIET);
            assert!(recorder.fired());
            let trace = recorder.trace();
            assert_eq!(trace.last(), Some(op));
            assert_eq!(
                trace.iter().filter(|o| !matches!(o, Op::Read(_))).count(),
                i + 1
            );

            let at = order.iter().position(|o| o == id).unwrap();
            let (before, after) = (&order[..at], &order[at + 1..]);
            let own = i - steps.iter().position(|s| s.1 == *id).unwrap();
            let flushes = steps[i - own..i]
                .iter()
                .filter(|s| s.0 == Op::Flush)
                .count();
            let step = match (*op == Op::Flush, flushes) {
                (true, 0) => "Fence",
                (false, 1) => "FloorRecord",
                (true, 1) => "FloorFlush",
                (false, 2) => "Homes",
                (true, 2) => "HomesFlush",
                (false, 3) => "Tail",
                (true, 3) => "TailFlush",
                other => panic!("{other:?}"),
            };
            *kinds.entry(step).or_insert(0) += 1;
            let state = match (step, at) {
                ("Fence", 0) => "Nothing was written.",
                ("Fence", _) => "Nothing was written to this group.",
                _ => "This group may have changed, and its next recovery starts over.",
            };
            let state =
                format!("{state} The I/O error stops the whole image until the next mount.");
            let start =
                format!("astrafs: group {id}: recovery failed: Io {{ step: {step}, error: ");
            let end = format!("}}. {}", outcome(&recorder.image(), &state, before, after));
            assert_eq!(said.len(), 1);
            assert!(
                said[0].starts_with(&start) && said[0].ends_with(&end),
                "{said:?}"
            );

            fs::copy(recorder.image(), &volume.image).unwrap();
            recorder.stop();
            let bytes = fs::read(&volume.image).unwrap();
            for id in after {
                assert!(bytes[volume.range(*id)] == volume.bytes[volume.range(*id)]);
            }
            let found = report(&volume.image).groups;
            for id in before {
                assert_eq!(found[*id as usize - 1].transactions, 0);
            }
            again(&volume);
        }
        println!("STOPPED,{mode:?},{} operations,{kinds:?}", steps.len());
        assert_eq!(kinds.len(), 7);
    }
}

/// The next mount of all groups has every file.
fn again(volume: &Volume) {
    let ids = [1, 2, 3];
    let mounted = Mounted::groups(&volume.image, &volume.pairs(&ids), &QUIET);
    volume.holds(&ids);
    mounted.finish();
    clean(&volume.image);
}

/// A read of the ring that fails is no refusal and writes nothing in its group.
#[test]
#[ignore = "requires FUSE"]
fn a_failed_scan_stops_the_image() {
    let volume = Volume::new(1_212, 512, PLAIN, &[Files(3), Files(3), Files(3)]);
    let recorder = Recorder::start(&volume.image);
    let block = volume.layouts[1].ring_address(500) as usize;
    recorder.arm(Fault::Read { block });
    let said = volume.fails(&recorder.image(), &[1, 2, 3], &QUIET);
    assert_eq!(recorder.trace().last(), Some(&Op::Read(block)));
    let state = "Nothing was written to this group. The I/O error stops the whole image until the \
                 next mount.";
    let end = format!("}}). {}", outcome(&recorder.image(), state, &[1], &[3]));
    let start = format!("astrafs: group 2: recovery failed: Scan(Read {{ block: {block}, error: ");
    assert!(
        said[0].starts_with(&start) && said[0].ends_with(&end),
        "{said:?}"
    );
    recorder.stop();
}

/// While the last group still recovers, the others have finished and are not there yet.
#[test]
#[ignore = "requires FUSE"]
fn no_group_is_there_before_the_last_has_recovered() {
    let volume = Volume::new(1_212, 512, PLAIN, &[Files(5), Files(5), Files(5)]);
    let recorder = Recorder::start(&volume.image);
    let block = volume.layouts[2].ring_address(400) as usize;
    recorder.arm(Fault::Hold { block, count: 1 });
    let ids = [1, 2, 3];
    // A look at a root could wait for a server that is not there. This list cannot.
    let mounts = || {
        let all = fs::read_to_string("/proc/self/mountinfo").unwrap();
        let roots = volume.roots.iter().map(|r| r.to_str().unwrap());
        roots.filter(|r| all.contains(&format!(" {r} "))).count()
    };
    assert_eq!(mounts(), 0);
    thread::scope(|scope| {
        let image = recorder.image();
        let (volume, recorder) = (&volume, &recorder);
        let mount = scope.spawn(move || {
            let mounted = Mounted::groups(&image, &volume.pairs(&ids), &QUIET);
            volume.holds(&ids);
            mounted.finish();
        });
        let start = Instant::now();
        // No failure in here before the read has its answer: the scope would wait for ever.
        let held = || recorder.trace().last() == Some(&Op::Read(block));
        while !held() && start.elapsed() < Duration::from_secs(20) {
            thread::sleep(Duration::from_millis(2));
        }
        // Two complete recoveries, and time for a server that would begin now.
        thread::sleep(Duration::from_millis(300));
        let (held, early) = (held(), mounts());
        let flushes = recorder.writes_and_flushes(0).1;
        recorder.release();
        let served = mount.join();
        assert_eq!(
            early, 0,
            "a group was mounted during the recovery of another"
        );
        assert_eq!((held, flushes), (true, 8));
        served.unwrap();
    });
    recorder.stop();
}

/// Losses are printed at the group that has them, once, with and without counts, and
/// also if a later group then refuses.
#[test]
#[ignore = "requires FUSE"]
fn losses_of_one_group_and_the_failure_of_another() {
    let mut volume = Volume::new(1_212, 512, PLAIN, &[Files(3), Files(3), Clean]);
    // The newest transaction of group 1 has a bad image.
    let found = report(&volume.image).groups[0];
    let group = volume.layouts[0];
    let used = found.transactions + found.images;
    let first = group.ring_index(found.tail.unwrap().next).unwrap();
    volume.block(group.ring_address(first + used - 1))[300] ^= 1;
    fs::write(&volume.image, &volume.bytes).unwrap();
    let discard = |line: &String| {
        line.starts_with(&format!(
            "astrafs: warning: group 1: recovery discards the newest transaction {}, ",
            found.newest
        ))
    };
    for options in [&QUIET[..], &COUNTS] {
        let recorder = Recorder::start(&volume.image);
        let mounted = Mounted::groups(&recorder.image(), &volume.pairs(&[3, 1, 2]), options);
        let said = lines(&mounted.finish());
        assert_eq!(said.iter().filter(|l| discard(l)).count(), 1, "{said:?}");
        assert_eq!(said.len(), if options.len() == 3 { 4 } else { 1 });
        recorder.stop();
    }
    Damage::Tails.apply(&mut volume, 2);
    for options in [&QUIET[..], &COUNTS] {
        let recorder = Recorder::start(&volume.image);
        let said = volume.fails(&recorder.image(), &[1, 2, 3], options);
        assert!(discard(&said[0]), "{said:?}");
        assert_eq!(said.len(), if options.len() == 3 { 3 } else { 2 });
        let end = outcome(
            &recorder.image(),
            "Nothing was written to this group.",
            &[1],
            &[3],
        );
        assert!(said.last().unwrap().ends_with(&end));
        // The refused group first: the other one is not examined and says nothing.
        recorder.stop();
        let recorder = Recorder::start(&volume.image);
        let said = volume.fails(&recorder.image(), &[2, 1], options);
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(recorder.writes_and_flushes(0), (0, 0));
        recorder.stop();
    }
}

/// The memory of the server for 1, 2, 4 and 8 groups, from the kernel. The images of the
/// recovery are there once. The first rows leave out what else a mount has, and the second
/// ones are the defaults: 16 MiB of cache for each group and four threads.
#[test]
#[ignore = "requires FUSE"]
fn recovery_memory_is_not_multiplied() {
    let empty = Volume::new(6_000, 4_096, PLAIN, &[Clean; 8]);
    let full = Volume::new(6_000, 4_096, PLAIN, &[Files(500); 8]);
    let images: Vec<_> = report(&full.image)
        .groups
        .iter()
        .map(|g| g.images)
        .collect();
    assert!(images.iter().all(|n| *n > 1_400), "{images:?}");
    let bare = ["--cache-mib", "0", "--threads", "1"];
    let rows = [("--cache-mib 0 --threads 1", &bare[..]), ("defaults", &[])];
    for (settings, more) in rows {
        for (journal, volume) in [("empty", &empty), ("pending", &full)] {
            let mut seen = Vec::new();
            for count in [1, 2, 4, 8] {
                fs::write(&volume.image, &volume.bytes).unwrap();
                let ids: Vec<_> = (1..=count).collect();
                let options = [&QUIET[..], more].concat();
                let mounted = Mounted::groups(&volume.image, &volume.pairs(&ids), &options);
                // An answer of every group: all of it has started.
                for root in &volume.roots[..ids.len()] {
                    fs::read_dir(root).unwrap();
                }
                let [peak, now, space] = ["VmHWM", "VmRSS", "VmSize"].map(|f| mounted.memory(f));
                println!(
                    "MEMORY,{settings},journals={journal},groups={count},peak={peak} KiB,\
                     mounted={now} KiB,address space={space} KiB"
                );
                seen.push((u64::from(count), peak, now));
                // The row has the settings of its name: 3 threads of a group and its workers,
                // and names that are only found on the disk without a cache.
                let workers = if more.is_empty() { 4 } else { 1 };
                assert_eq!(
                    mounted.memory("Threads"),
                    1 + u64::from(count) * (3 + workers)
                );
                if journal == "pending" {
                    let before = mounted.bytes_read();
                    for i in 0..500 {
                        fs::metadata(volume.roots[0].join(name(i))).unwrap();
                    }
                    let read = mounted.bytes_read() - before;
                    println!("LOOKUPS,{settings},groups={count},bytes read={read}");
                    assert_eq!(read < 2 << 20, more.is_empty(), "{settings}: {read}");
                    for root in &volume.roots[..ids.len()] {
                        fs::write(root.join("new"), vec![1; 700_000]).unwrap();
                        fs::rename(root.join("new"), root.join("other")).unwrap();
                        fs::remove_file(root.join("other")).unwrap();
                    }
                    let stacks = mounted.stacks();
                    let (most, sum) = (stacks.iter().max().unwrap(), stacks.iter().sum::<u64>());
                    println!(
                        "STACKS,{settings},groups={count},threads={},most={most} KiB,all={sum} KiB",
                        stacks.len()
                    );
                    assert_eq!(stacks.len() as u64 + 1, mounted.memory("Threads"));
                    // Far from the end of any.
                    assert!(*most < 512, "{stacks:?}");
                }
                mounted.finish();
            }
            let (_, peak, now) = seen[0];
            if journal == "pending" {
                // The images are gone after the recovery.
                assert!(now + images[0] * 4 / 2 < peak, "{seen:?}");
            }
            // From the second group on, the C library reuses a buffer of the FUSE library
            // and has to clear it. That makes its 16 MiB resident, once for all groups.
            let buffer = 16_384 + 4;
            let two = seen[1];
            for (count, more, after) in seen {
                // The tables and threads of a group take less than 2 MiB while nothing uses
                // its cache. The ring of 16 MiB that its recovery has read is not there.
                let tables = |others: u64| 2_048 * others + 2_048;
                let once = if count > 1 { buffer } else { 0 };
                assert!(more < peak + once + tables(count - 1), "{settings} {count}");
                assert!(
                    after < peak + once + tables(count - 1),
                    "{settings} {count}"
                );
                if count > 1 {
                    assert!(more < two.1 + tables(count - 2), "{settings} {count}");
                }
            }
        }
    }
}

/// How one mount under a limit has ended. Every trial has exactly one of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum End {
    /// An error before the first write.
    Refused(Cause),
    /// An error after all recoveries. No group is mounted, and none has done anything.
    NotStarted(Cause),
    /// Every file of all groups was right, and an unmount of each ended the server in order.
    Mounted,
    /// As far as the command says it was the same, but a file could not be read.
    Unread,
    /// A read that succeeded gave something else. Nothing excuses that.
    Wrong,
    /// A library ended the process.
    Aborted(Cause),
    Panicked,
    /// Some groups answered and others never did.
    Partial,
    /// Neither an end nor an answer in time.
    Hung,
    Unexpected,
}

/// What the server or a library has said about the memory or thread that it did not get.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Cause {
    /// A reservation of the mount. It is an error and never an abort.
    Reservation,
    /// The operating system gave no thread.
    Thread,
    /// The standard library found no room for the signal stack of a new thread.
    SignalStack,
    /// An allocation of exactly the size of the receive buffer of the FUSE library.
    ReceiveBuffer,
    /// Any other allocation. Nobody says whose it was.
    Other,
    /// No words that the test knows.
    Unnamed,
}

/// What one group has done for an application. This says nothing about the end of the
/// server, and the end nothing about this.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Service {
    /// No answer. Then nobody can tell whether the mount had been admitted.
    #[default]
    Silent,
    /// It has listed its directory, so the mount had been admitted. Not every read had an
    /// end before the server did.
    Listed,
    /// The same, and a read had an error.
    Failed,
    /// The same, and a read gave something else than the file.
    Wrong,
    /// Every byte of every file was read and is right.
    Verified,
}

/// Compare what was read, in the order of the files.
fn service(read: &[io::Result<Vec<u8>>], expected: &[Vec<u8>]) -> Service {
    let pairs = || read.iter().zip(expected);
    if pairs().any(|(got, want)| got.as_ref().is_ok_and(|got| got != want)) {
        Service::Wrong
    } else if read.iter().any(Result::is_err) {
        Service::Failed
    } else if read.len() == expected.len() {
        Service::Verified
    } else {
        Service::Listed
    }
}

/// What a trial has shown.
struct Trial<'t> {
    services: &'t [Service],
    /// None if the test had to stop the server.
    code: Option<Exit>,
    said: &'t str,
    /// Mounts that are in the table after the end.
    left: usize,
    is_unchanged: bool,
    /// Groups whose journal holds transactions.
    live: usize,
    /// The check of the image found nothing wrong.
    is_sound: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    Code(i32),
    Signal(i32),
}

const ABORT: Exit = Exit::Signal(6);
const ALL_RECOVERED: &str = "All groups have recovered, and none is mounted";

fn cause(said: &str) -> Cause {
    // 16 MiB and one page, `BUFFER_SIZE` of the library and its alignment.
    if said.contains("memory allocation of 16781312 bytes failed") {
        Cause::ReceiveBuffer
    } else if said.contains("memory allocation of") {
        Cause::Other
    } else if said.contains("alternative stack") {
        Cause::SignalStack
    } else if said.contains("not enough memory for the mount") {
        Cause::Reservation
    } else if said.contains("no thread for the mount") {
        Cause::Thread
    } else {
        Cause::Unnamed
    }
}

fn classify(trial: &Trial<'_>) -> End {
    let Trial { said, live, .. } = *trial;
    let groups = trial.services.len();
    let count = |wanted| trial.services.iter().filter(|s| **s == wanted).count();
    let answered = groups - count(Service::Silent);
    let cause = cause(said);
    // The standard library words the failure of a signal stack as a panic of its own.
    let own = said
        .matches("failed to allocate an alternative stack")
        .count();
    match trial.code {
        _ if count(Service::Wrong) != 0 => End::Wrong,
        _ if said.matches("panicked at").count() > own => End::Panicked,
        Some(ABORT) => End::Aborted(cause),
        _ if (1..groups).contains(&answered) => End::Partial,
        None => End::Hung,
        Some(Exit::Code(0)) if answered == groups && trial.left + live == 0 && trial.is_sound => {
            if count(Service::Verified) == groups {
                End::Mounted
            } else {
                End::Unread
            }
        }
        Some(Exit::Code(1)) if answered + trial.left == 0 => {
            if said.contains("Nothing was written.") && trial.is_unchanged {
                End::Refused(cause)
            } else if said.trim_end().ends_with(ALL_RECOVERED) && live == 0 {
                End::NotStarted(cause)
            } else {
                End::Unexpected
            }
        }
        _ => End::Unexpected,
    }
}

/// Whether the last `width` KiB of limits hold only mounts that worked. Anything else in
/// between, an abort too, starts the interval again behind it.
fn start_is_sure(ends: &[(u32, End)], width: u32) -> bool {
    let sound = ends
        .iter()
        .rev()
        .take_while(|(_, end)| *end == End::Mounted);
    match (sound.last(), ends.last()) {
        (Some((from, _)), Some((to, _))) => to - from >= width,
        _ => false,
    }
}

/// Every kind of end from its own evidence, and none from that of another.
#[test]
fn each_end_of_a_trial_has_its_own_name() {
    let refused = "astrafs: not enough memory for the mount: 1 bytes for x. Nothing was written. \
                   No group is mounted.";
    let threads = format!("astrafs: group 2: no thread for the mount: E. {ALL_RECOVERED}\n");
    let memory = format!("astrafs: not enough memory for the mount: 9 bytes. {ALL_RECOVERED}");
    let dead = "All groups have recovered, and none is served. A dead mount of group 1 is left.";
    let stack = "thread 'work-1' panicked at library/std/src/sys/pal/unix/stack_overflow.rs:236:13:\n\
                 failed to allocate an alternative stack: Cannot allocate memory (os error 12)";
    let both = format!("thread 'x' panicked at y\n{stack}");
    let buffer = "memory allocation of 16781312 bytes failed";
    let other = "memory allocation of 72 bytes failed";
    let (ok, error) = (Some(Exit::Code(0)), Some(Exit::Code(1)));
    // Groups with all files, status, text, mounts left, unchanged, groups with transactions.
    let cases = [
        (3, ok, "", 0, false, 0, End::Mounted),
        (3, ok, "", 1, false, 0, End::Unexpected),
        (3, ok, "", 0, false, 1, End::Unexpected),
        (0, ok, "", 0, false, 0, End::Unexpected),
        (
            0,
            error,
            refused,
            0,
            true,
            3,
            End::Refused(Cause::Reservation),
        ),
        // It says so, and the image says something else.
        (0, error, refused, 0, false, 3, End::Unexpected),
        (
            0,
            error,
            &threads,
            0,
            false,
            0,
            End::NotStarted(Cause::Thread),
        ),
        (
            0,
            error,
            &memory,
            0,
            false,
            0,
            End::NotStarted(Cause::Reservation),
        ),
        (0, error, &memory, 0, false, 1, End::Unexpected),
        (0, error, &memory, 1, false, 0, End::Unexpected),
        (0, error, dead, 1, false, 0, End::Unexpected),
        (0, error, "", 0, true, 0, End::Unexpected),
        (
            0,
            Some(ABORT),
            stack,
            3,
            false,
            0,
            End::Aborted(Cause::SignalStack),
        ),
        (
            0,
            Some(ABORT),
            buffer,
            3,
            false,
            0,
            End::Aborted(Cause::ReceiveBuffer),
        ),
        (
            0,
            Some(ABORT),
            other,
            0,
            true,
            3,
            End::Aborted(Cause::Other),
        ),
        (0, Some(ABORT), "", 0, true, 3, End::Aborted(Cause::Unnamed)),
        // An abort stays one after some or all groups have answered.
        (
            1,
            Some(ABORT),
            stack,
            3,
            false,
            0,
            End::Aborted(Cause::SignalStack),
        ),
        (
            3,
            Some(ABORT),
            stack,
            3,
            false,
            0,
            End::Aborted(Cause::SignalStack),
        ),
        (
            0,
            error,
            "thread 'x' panicked at y",
            0,
            false,
            0,
            End::Panicked,
        ),
        (
            0,
            Some(ABORT),
            "thread 'x' panicked at y",
            0,
            false,
            0,
            End::Panicked,
        ),
        (0, Some(ABORT), &both, 0, false, 0, End::Panicked),
        (1, error, &memory, 0, false, 0, End::Partial),
        (2, None, "", 2, false, 0, End::Partial),
        (0, None, "", 3, false, 0, End::Hung),
        (3, None, "", 0, false, 0, End::Hung),
        (0, Some(Exit::Signal(11)), "", 0, false, 0, End::Unexpected),
    ];
    for (answered, code, said, left, is_unchanged, live, end) in cases {
        let mut services = [Service::Silent; 3];
        services[..answered].fill(Service::Verified);
        let trial = Trial {
            services: &services,
            code,
            said,
            left,
            is_unchanged,
            live,
            is_sound: true,
        };
        assert_eq!(classify(&trial), end, "{answered} {code:?} {said} {left}");
    }
}

/// The reads of each group and the end of the server are two things. A mount only counts
/// if every byte was right, an abort stays one whatever was read, and wrong bytes are never
/// excused.
#[test]
fn a_read_that_fails_is_never_a_mount() {
    use Service::*;
    let files = [vec![1; 10], vec![2; 20]];
    let good = || files.iter().cloned().map(Ok).collect::<Vec<_>>();
    let error = || Err(io::Error::from_raw_os_error(107));
    let with = |at: usize, result: io::Result<Vec<u8>>| {
        let mut all = good();
        all[at] = result;
        service(&all, &files)
    };
    assert_eq!(service(&good(), &files), Verified);
    assert_eq!(service(&good()[..1], &files), Listed);
    assert_eq!(service(&[], &files), Listed);
    assert_eq!(service(&[], &[]), Verified);
    for (at, file) in files.iter().enumerate() {
        assert_eq!(with(at, error()), Failed);
        let short = file[1..].to_vec();
        assert_eq!(with(at, Ok(short)), Wrong);
        assert_eq!(with(at, Ok(Vec::new())), Wrong);
        let mut other = file.clone();
        other[3] ^= 1;
        assert_eq!(with(at, Ok(other)), Wrong);
    }
    // Wrong bytes count more than an error beside them.
    assert_eq!(service(&[Ok(vec![]), error()], &files), Wrong);

    let (ok, abort) = (Some(Exit::Code(0)), Some(ABORT));
    let stack = End::Aborted(Cause::Unnamed);
    let all = [
        // Services, status, mounts left, a sound image, the end.
        ([Verified; 3], ok, 0, true, End::Mounted),
        ([Verified, Failed, Verified], ok, 0, true, End::Unread),
        ([Verified, Verified, Listed], ok, 0, true, End::Unread),
        ([Verified, Wrong, Verified], ok, 0, true, End::Wrong),
        ([Verified, Verified, Silent], ok, 0, true, End::Partial),
        ([Verified; 3], ok, 0, false, End::Unexpected),
        // A dead mount after a good end, or a server that says that there is one.
        ([Verified; 3], ok, 1, true, End::Unexpected),
        ([Verified, Failed, Verified], ok, 1, true, End::Unexpected),
        (
            [Verified, Failed, Verified],
            Some(Exit::Code(1)),
            1,
            true,
            End::Unexpected,
        ),
        // An abort during the reads, after some groups and after all of them.
        ([Verified, Failed, Listed], abort, 3, true, stack),
        ([Verified, Silent, Silent], abort, 3, true, stack),
        ([Verified; 3], abort, 3, true, stack),
        ([Silent; 3], abort, 3, true, stack),
        ([Wrong, Failed, Silent], abort, 3, true, End::Wrong),
        // No end in time.
        ([Verified; 3], None, 3, true, End::Hung),
        ([Failed, Listed, Verified], None, 3, true, End::Hung),
        ([Verified, Silent, Verified], None, 3, true, End::Partial),
        ([Silent; 3], None, 3, true, End::Hung),
    ];
    for (services, code, left, is_sound, end) in all {
        let trial = Trial {
            services: &services,
            code,
            said: "",
            left,
            is_unchanged: false,
            live: 0,
            is_sound,
        };
        assert_eq!(classify(&trial), end, "{services:?} {code:?} {left}");
    }
}

/// Only limits without a gap count, and an abort is one.
#[test]
fn an_abort_ends_an_interval_of_mounts() {
    let run = |ends: &[End]| -> Vec<_> { (0..).step_by(10).zip(ends.iter().copied()).collect() };
    let (good, abort) = (End::Mounted, End::Aborted(Cause::SignalStack));
    assert!(!start_is_sure(&[], 0));
    assert!(!start_is_sure(&run(&[abort]), 0));
    assert!(start_is_sure(&run(&[good; 4]), 30));
    assert!(!start_is_sure(&run(&[good; 4]), 31));
    let others = [
        abort,
        End::Refused(Cause::Reservation),
        End::NotStarted(Cause::Thread),
        End::Panicked,
        End::Partial,
        End::Hung,
        End::Unread,
        End::Wrong,
        End::Unexpected,
    ];
    for other in others {
        // One abort between two mounts: before, the test left it out here.
        assert!(!start_is_sure(&run(&[good, good, other, good]), 30));
        assert!(!start_is_sure(&run(&[good, good, good, good, other]), 30));
        assert!(!start_is_sure(&run(&[good, other, good, good, good]), 30));
        assert!(start_is_sure(
            &run(&[good, other, good, good, good, good]),
            30
        ));
    }
}

fn is_mounted(root: &Path) -> bool {
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let place = |line: &str| Path::new(line.split(' ').nth(4).unwrap()) == root;
    table.lines().any(place)
}

/// Mount all groups with so many KiB of address space, read every file, and unmount.
fn try_with(volume: &Volume, limit: u32) -> (End, Vec<Service>, String) {
    const LIMIT: Duration = Duration::from_secs(20);
    fs::write(&volume.image, &volume.bytes).unwrap();
    let mut command = Command::new("sh");
    command
        .args(["-c", "ulimit -c 0; ulimit -v \"$0\"; exec \"$@\""])
        .arg(limit.to_string())
        .args([ASTRAFS, "mount"])
        .arg(&volume.image)
        .arg("--groups");
    let ids: Vec<_> = (1..).take(volume.roots.len()).collect();
    for (id, root) in volume.pairs(&ids) {
        command.arg(id.to_string()).arg(root);
    }
    command.arg(OPT_IN).env("MALLOC_ARENA_MAX", "1");
    let mut server = command.stderr(Stdio::piped()).spawn().unwrap();
    // One thread uses each group, because every request can wait. It ends with the mount.
    let start = Instant::now();
    let is_over = Arc::new(AtomicBool::new(false));
    let (send, results) = mpsc::channel();
    let users: Vec<_> = (0..)
        .zip(&volume.roots)
        .map(|(group, root)| {
            let (send, root, is_over) = (send.clone(), root.clone(), Arc::clone(&is_over));
            let files = volume.files[group];
            thread::spawn(move || {
                while !is_over.load(Relaxed) {
                    if is_mounted(&root) && fs::read_dir(&root).is_ok_and(|_| is_mounted(&root)) {
                        let _ = send.send((group, None));
                        for i in 0..files {
                            let _ = send.send((group, Some(fs::read(root.join(name(i))))));
                        }
                        return;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            })
        })
        .collect();
    drop(send);
    let mut read: Vec<Option<Vec<_>>> = ids.iter().map(|_| None).collect();
    let note = |read: &mut Vec<Option<Vec<_>>>, (group, result): (usize, Option<_>)| {
        read[group].get_or_insert_default().extend(result);
    };
    let is_done = |read: &[Option<Vec<_>>]| {
        let mut pairs = read.iter().zip(&volume.files);
        pairs.all(|(read, files)| read.as_ref().is_some_and(|read| read.len() == *files))
    };
    let mut status = None;
    while status.is_none() && !is_done(&read) && start.elapsed() < LIMIT {
        if let Ok(result) = results.recv_timeout(Duration::from_millis(2)) {
            note(&mut read, result);
        }
        status = server.try_wait().unwrap();
    }
    if status.is_none() && is_done(&read) {
        for root in &volume.roots {
            // Another test that starts a process at this moment gives it a copy of the open
            // file for an instant, and the mount is busy.
            while is_mounted(root) && start.elapsed() < 2 * LIMIT {
                let mut command = Command::new("fusermount3");
                let command = command.args(["-u", "-q"]).arg(root);
                if command.status().unwrap().success() {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
        while status.is_none() && start.elapsed() < 2 * LIMIT {
            status = server.try_wait().unwrap();
            thread::sleep(Duration::from_millis(1));
        }
    }
    is_over.store(true, Relaxed);
    let left: Vec<_> = volume.roots.iter().filter(|r| is_mounted(r)).collect();
    for root in &left {
        let mut command = Command::new("fusermount3");
        let _ = command.args(["-u", "-z", "-q"]).arg(root).status();
    }
    if status.is_none() {
        let _ = server.kill();
    }
    let out = server.wait_with_output().unwrap();
    for user in users {
        user.join().unwrap();
    }
    results
        .try_iter()
        .for_each(|result| note(&mut read, result));
    let services: Vec<_> = (0..)
        .zip(&read)
        .map(|(group, read)| {
            let expected: Vec<_> = (0..volume.files[group])
                .map(|i| content(group, i))
                .collect();
            let read = read.as_ref();
            read.map_or(Service::Silent, |read| service(read, &expected))
        })
        .collect();
    let said = String::from_utf8(out.stderr).unwrap();
    let checked = report(&volume.image);
    let is_unchanged = fs::read(&volume.image).unwrap() == volume.bytes;
    let end = classify(&Trial {
        services: &services,
        code: status.map(|s| match s.signal() {
            Some(signal) => Exit::Signal(signal),
            None => Exit::Code(s.code().unwrap()),
        }),
        said: &said,
        left: left.len(),
        is_unchanged,
        live: checked
            .groups
            .iter()
            .filter(|g| g.transactions != 0)
            .count(),
        is_sound: is_unchanged || checked.report.status() == Status::Clean,
    });
    (end, services, said)
}

/// More and more address space for the same mount of three groups: first it refuses before
/// anything is written, then after the recoveries, then it works. It never serves a part
/// of the groups, never waits for an unmount and leaves no mount.
///
/// Libraries can still end the process. That is counted like every other end, and it
/// starts the search for a sure limit again.
///
/// One arena, because the C library otherwise takes 64 MiB of address space for a thread
/// whenever it finds them. See the guide of the mount for the runs without this.
#[test]
#[ignore = "requires FUSE"]
fn an_address_space_limit_starts_all_or_nothing() {
    let volume = Volume::new(1_000, 512, PLAIN, &[Files(3); 3]);
    let mut ends = Vec::new();
    let mut cut_short = 0;
    for limit in (80_000..400_000).step_by(3_000) {
        let (end, services, said) = try_with(&volume, limit);
        println!("LIMIT,{limit} KiB,{end:?},{services:?}");
        let allowed = matches!(
            end,
            End::Refused(Cause::Reservation)
                | End::NotStarted(Cause::Reservation | Cause::Thread)
                | End::Mounted
                | End::Aborted(_)
        );
        assert!(allowed, "{limit}: {end:?}: {services:?}: {said}");
        if services.iter().any(|s| *s != Service::Silent) && matches!(end, End::Aborted(_)) {
            // An abort after the admission can come between any two answers. So a group
            // without one does not mean that only some had been admitted.
            cut_short += 1;
        }
        // What the server left is a sound image that needs no recovery, or the old one.
        let is_old = fs::read(&volume.image).unwrap() == volume.bytes;
        let checked = report(&volume.image);
        assert!(
            is_old || checked.report.status() == Status::Clean,
            "{limit}"
        );
        assert!(is_old || checked.groups.iter().all(|g| g.transactions == 0));
        ends.push((limit, end));
        if start_is_sure(&ends, 30_000) {
            break;
        }
    }
    let mut counts = BTreeMap::new();
    for (_, end) in &ends {
        *counts.entry(*end).or_insert(0) += 1;
    }
    println!(
        "LIMITS,{} trials,{counts:?},{cut_short} aborts after an answer",
        ends.len()
    );
    assert!(start_is_sure(&ends, 30_000), "{ends:?}");
    // Without the aborts: one change from each kind to the next.
    let kind = |end: &End| match end {
        End::Refused(_) => Some(0),
        End::NotStarted(_) => Some(1),
        End::Mounted => Some(2),
        _ => None,
    };
    let mut order: Vec<_> = ends.iter().filter_map(|(_, end)| kind(end)).collect();
    order.dedup();
    assert_eq!(order, [0, 1, 2], "{ends:?}");
}

/// The real allocator refuses, because this server may use only so much address space.
/// The image is untouched, and the same command works without the limit.
#[test]
#[ignore = "requires FUSE"]
fn a_server_without_memory_says_so() {
    let volume = Volume::new(66_300, 65_536, PLAIN, &[Files(5)]);
    let recorder = Recorder::over(&volume.image);
    let out = Command::new("sh")
        .args([
            "-c",
            "ulimit -v 200000; exec timeout 20 \"$@\"",
            "sh",
            ASTRAFS,
            "mount",
        ])
        .args([&recorder.image(), &volume.roots[0]])
        .args([OPT_IN, "--threads", "1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let end = outcome(&recorder.image(), "Nothing was written.", &[], &[1]);
    assert_eq!(
        lines(&String::from_utf8(out.stderr).unwrap()),
        [format!(
            "astrafs: not enough memory for the mount: 267345920 bytes for the images of a \
             recovery. {end}"
        )]
    );
    assert_eq!(recorder.writes_and_flushes(0), (0, 0));
    let seen = traffic_of_all(&volume, &recorder.trace());
    assert_eq!(seen.groups, [Group::default()]);
    let mounted = Mounted::groups(&recorder.image(), &volume.pairs(&[1]), &QUIET);
    volume.holds(&[1]);
    mounted.finish();
    recorder.stop();
    assert_eq!(clean(&volume.image).report.status(), Status::Clean);
}
