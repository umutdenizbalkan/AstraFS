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
    fs,
    ops::Range,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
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
    recorder.arm(Fault::Hold { block });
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

/// More and more address space for the same mount of three groups: first it refuses before
/// anything is written, then after the recoveries, then it works. It never serves a part
/// of the groups, never waits for an unmount and leaves no mount.
///
/// One arena, because the C library otherwise takes 64 MiB of address space for a thread
/// whenever it finds them. See the guide of the mount for the runs without this.
#[test]
#[ignore = "requires FUSE"]
fn an_address_space_limit_starts_all_or_nothing() {
    let volume = Volume::new(1_000, 512, PLAIN, &[Files(3); 3]);
    let mut ends = Vec::new();
    for limit in (80_000..400_000).step_by(3_000) {
        fs::write(&volume.image, &volume.bytes).unwrap();
        let mut command = Command::new("sh");
        command
            .args(["-c", "ulimit -c 0; ulimit -v \"$0\"; exec \"$@\""])
            .arg(limit.to_string())
            .args([ASTRAFS, "mount"])
            .arg(&volume.image)
            .arg("--groups");
        for (id, root) in volume.pairs(&[1, 2, 3]) {
            command.arg(id.to_string()).arg(root);
        }
        command.arg(OPT_IN).env("MALLOC_ARENA_MAX", "1");
        let mut server = command.stderr(Stdio::piped()).spawn().unwrap();
        let there = |root: &PathBuf| {
            let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
            let place = |line: &str| Path::new(line.split(' ').nth(4).unwrap()) == root;
            table.lines().any(place)
        };
        let start = Instant::now();
        let status = loop {
            if let Some(status) = server.try_wait().unwrap() {
                break Some(status);
            }
            // The last mount can still be on its way back, and then this fails at once.
            if volume.roots.iter().all(there)
                && volume.roots.iter().all(|root| fs::read_dir(root).is_ok())
            {
                break None;
            }
            if start.elapsed() > Duration::from_secs(20) {
                for root in &volume.roots {
                    let mut command = Command::new("fusermount3");
                    let _ = command.args(["-u", "-z", "-q"]).arg(root).status();
                }
                let _ = server.kill();
                panic!("{limit}: neither an end nor a mount");
            }
            thread::sleep(Duration::from_millis(2));
        };
        if status.is_none() {
            for (group, root) in volume.roots.iter().enumerate() {
                for i in 0..3 {
                    assert_eq!(fs::read(root.join(name(i))).unwrap(), content(group, i));
                }
                crate::unmount(root);
            }
        }
        let out = server.wait_with_output().unwrap();
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(!volume.roots.iter().any(there), "{limit}: {said}");
        let live = report(&volume.image)
            .groups
            .iter()
            .filter(|g| g.transactions != 0)
            .count();
        let end = if status.is_none() {
            assert_eq!(out.status.code(), Some(0), "{limit}: {said}");
            assert_eq!(live, 0);
            "mounted"
        } else if said.contains("Nothing was written.") {
            assert_eq!(out.status.code(), Some(1));
            assert!(fs::read(&volume.image).unwrap() == volume.bytes);
            "refused"
        } else if said.contains("alternative stack") {
            // The standard library ends the process if a new thread finds no room for its
            // signal stack. No request has run then.
            assert_eq!(live, 0, "{limit}: {said}");
            continue;
        } else {
            assert_eq!(out.status.code(), Some(1), "{limit}: {said}");
            let all = "All groups have recovered, and none is mounted";
            assert!(said.trim_end().ends_with(all), "{limit}: {said}");
            assert_eq!(live, 0, "{limit}: {said}");
            "not started"
        };
        if ends.last().is_none_or(|(_, last)| *last != end) {
            ends.push((limit, end));
        }
        if start_is_sure(&ends, limit) {
            break;
        }
    }
    println!("LIMITS,KiB of address space,{ends:?}");
    let order: Vec<_> = ends.iter().map(|(_, end)| *end).collect();
    assert_eq!(order, ["refused", "not started", "mounted"], "{ends:?}");
}

/// Whether the mount has worked over the last 30 MB of limits.
fn start_is_sure(ends: &[(u32, &str)], limit: u32) -> bool {
    matches!(ends.last(), Some((from, "mounted")) if limit - from >= 30_000)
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
