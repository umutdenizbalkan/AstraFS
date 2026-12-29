// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a sink sees of a check that ends early. The other tests throw a report away when
//! the check fails. A caller of the core can keep it, so the calls themselves are judged
//! here: a group that was not read to its end is never announced as finished.

use crate::{
    cases::{golden, image_of},
    rig::{Do, config, peek, poke, run},
    world::check::{Desk, still},
};
use astrafs_core::format2::{
    Context,
    fsck::{self, Code, Contents, Finding, GroupReport, Options, ReadError, Report, Sink, Status},
    journal::writer::CommitOrder,
    layout::{GroupLayout, TailSlot},
    mkfs::{self, Integrity},
};
use astrafs_simulator::{Edge, Fault, Image, Operation, SimError, Simulator};
use std::collections::{BTreeMap, BTreeSet};

/// One call of the core.
#[derive(Debug, Clone, PartialEq)]
enum Event {
    Finding(Finding),
    Group(Box<GroupReport>),
}

/// Keeps every call in its order, whatever the check returns.
#[derive(Default)]
struct Recording(Vec<Event>);

impl Sink for Recording {
    fn finding(&mut self, finding: &Finding) {
        self.0.push(Event::Finding(*finding));
    }
    fn group(&mut self, report: &GroupReport) {
        self.0.push(Event::Group(Box::new(*report)));
    }
}

struct Seen {
    result: Result<Report, ReadError<SimError>>,
    events: Vec<Event>,
    trace: Vec<Operation>,
}

impl Seen {
    fn groups(&self) -> Vec<&GroupReport> {
        let mut all = Vec::new();
        for event in &self.events {
            if let Event::Group(report) = event {
                all.push(&**report);
            }
        }
        all
    }
}

/// Check `sim` from the first read behind the header.
fn watch(sim: &mut Simulator, data: bool) -> Seen {
    let choice = mkfs::open(sim).unwrap();
    let from = sim.trace().len();
    let mut desk = Desk::new(&choice);
    let mut sink = Recording::default();
    let options = Options {
        data,
        ..Options::default()
    };
    let result = fsck::check(sim, &choice, &mut desk.memory(), options, &mut sink);
    Seen {
        result,
        events: sink.0,
        trace: sim.trace()[from..].to_vec(),
    }
}

fn healthy(image: &Image, data: bool) -> Seen {
    let seen = watch(&mut Simulator::reopen(image.clone()), data);
    assert!(seen.result.is_ok());
    seen
}

fn contexts(image: &Image) -> Vec<Context> {
    let choice = mkfs::open(&mut still(image)).unwrap();
    let decoded = choice.decoded();
    let groups = 1..=decoded.header.groups;
    groups
        .map(|id| Context::new(decoded, id).unwrap())
        .collect()
}

fn is_data(image: &Image, group: &GroupLayout, block: u64) -> bool {
    group.is_dynamic(block) && !peek(image, block).starts_with(b"AFS2")
}

/// Where a check is at each read of the healthy run. `quiet` are the reads without the
/// contents, in which only the scan of a journal reads file data.
fn stages(
    image: &Image,
    groups: &[Context],
    quiet: &[Operation],
    trace: &[Operation],
) -> Vec<(u32, &'static str)> {
    let place = |o: &Operation| {
        let Operation::Read(block) = *o else {
            panic!("{o:?}");
        };
        let inside = |c: &&Context| (c.group.start()..c.group.end()).contains(&block);
        (groups.iter().find(inside).unwrap().group, block)
    };
    let mut scanned = BTreeMap::new();
    for (group, block) in quiet.iter().map(place) {
        *scanned.entry(group.id()).or_insert(0) += usize::from(is_data(image, &group, block));
    }
    let mut tails = BTreeSet::new();
    let mut compared = BTreeSet::new();
    let stage = |o: &Operation| {
        let (group, block) = place(o);
        let id = group.id();
        let left = scanned.get_mut(&id).unwrap();
        let what = if TailSlot::ALL
            .iter()
            .any(|s| group.tail_address(*s) == block)
        {
            if tails.insert(id) {
                "first tail"
            } else {
                "tail"
            }
        } else if group.ring_index(block).is_some() {
            "ring"
        } else if block == group.start() {
            "anchor"
        } else if is_data(image, &group, block) && *left != 0 {
            *left -= 1;
            "journal data"
        } else if is_data(image, &group, block) {
            compared.insert(id);
            "file data"
        } else if peek(image, block).starts_with(b"AFS2EXTT") && compared.contains(&id) {
            "mapping after data"
        } else {
            "metadata"
        };
        (id, what)
    };
    trace.iter().map(stage).collect()
}

/// Two groups at rest with one file each.
fn pair() -> Image {
    use crate::fixture::{Op, Volume};
    let blocks = 2 + 2 * 700;
    let integrity = Integrity::Experimental { data_check: false };
    let mut sim = Simulator::new(blocks).unwrap();
    let decoded = mkfs::format(&mut sim, &config(blocks, 2, 512, integrity)).unwrap();
    (1..=2).fold(sim.into_durable(), |image, id| {
        let ctx = Context::new(&decoded, id).unwrap();
        let mut volume = Volume::formatted(ctx, CommitOrder::TwoFlush);
        let ops = [Op::Create("x"), Op::Write("x", 0, vec![5, 6, 7])];
        let plan = [Do::Commit(volume.apply(&ops)), Do::Checkpoint];
        run(&image, &ctx, &plan).finished
    })
}

/// Each read of a check fails once, one after another, and of the ring each 23rd. The sink gets the calls of the
/// healthy run up to there, so the report of each earlier group and none of this one. The
/// error names the block. Nothing is written, and a second try is as good as the first.
#[test]
fn a_failed_group_is_never_announced() {
    let mut places = BTreeMap::new();
    let names = [
        "filled-plain",
        "filled-digests",
        "pending-digests",
        "pending-data-check",
        "groups",
        "symlinks",
    ];
    let mut images: Vec<_> = names.map(|n| (n, image_of(&golden(n)))).into();
    images.push(("pair", pair()));
    for (name, image) in images {
        let groups = contexts(&image);
        for data in [false, true] {
            let good = healthy(&image, data);
            let whole = good.groups();
            assert_eq!(whole.len(), groups.len());
            let quiet = healthy(&image, false).trace;
            let stages = stages(&image, &groups, &quiet, &good.trace);
            for (i, (id, stage)) in stages.into_iter().enumerate() {
                // Many alike. The others are all tried.
                if stage == "ring" && i % 23 != 0 {
                    continue;
                }
                let mut sim = Simulator::reopen(image.clone());
                mkfs::open(&mut sim).unwrap();
                sim.inject_at(2 * sim.trace().len() + i, Fault::Io(Edge::Before))
                    .unwrap();
                let bad = watch(&mut sim, data);
                let what = format!("{name} {data} {id} {stage}");

                // What the sink was told. Then what the caller gets.
                let done = &whole[..id as usize - 1];
                assert_eq!(bad.groups(), done, "{what}");
                assert!(good.events.starts_with(&bad.events), "{what}");
                let Operation::Read(block) = good.trace[i] else {
                    unreachable!();
                };
                let error = ReadError {
                    group: id,
                    block,
                    error: SimError::InjectedIo,
                };
                assert_eq!(bad.result, Err(error), "{what}");
                assert_eq!(bad.trace, good.trace[..=i], "{what}: reads only");

                // The fault is gone.
                let again = watch(&mut sim, data);
                assert_eq!(again.result, good.result, "{what}");
                assert_eq!(again.events, good.events, "{what}");
                assert_eq!(again.trace, good.trace, "{what}");
                *places.entry((name, data, id, stage)).or_insert(0) += 1;
            }
        }
    }
    println!("EVENTS,{places:?}");
    let tried = |name, data, id, stage| places.contains_key(&(name, data, id, stage));
    assert!(tried("filled-digests", true, 1, "mapping after data"));
    assert!(tried("pending-data-check", false, 1, "journal data"));
    // The second group fails after the first one is through, with contents compared.
    for (id, stage) in (1..=2).flat_map(|id| {
        let all = ["first tail", "ring", "anchor", "file data"];
        all.map(|stage| (id, stage))
    }) {
        assert!(tried("pair", true, id, stage), "{id} {stage}");
    }
}

/// The two ways to have nothing left to compare are announced: a group without a file, and
/// one whose blocks were all compared, although some are wrong.
#[test]
fn finished_groups_are_announced() {
    let image = image_of(&golden("groups"));
    let seen = healthy(&image, true);
    let empty = *seen.groups()[2];
    assert_eq!((empty.written, empty.digests), (0, 0));
    assert_eq!((empty.files, empty.status()), (0, Status::Clean));
    assert!(empty.compared_all());
    assert_eq!(seen.result.unwrap().contents, Contents::Complete);

    let image = image_of(&golden("filled-digests"));
    let groups = contexts(&image);
    let good = healthy(&image, true);
    let quiet = healthy(&image, false).trace;
    let stages = stages(&image, &groups, &quiet, &good.trace);
    let read = good.trace.iter().zip(stages);
    let data = read.filter(|(_, (_, stage))| *stage == "file data");
    let blocks: Vec<_> = data
        .map(|(o, _)| match o {
            Operation::Read(block) => *block,
            _ => unreachable!(),
        })
        .collect();
    let image = [blocks[0], *blocks.last().unwrap()]
        .iter()
        .fold(image, |image, at| poke(&image, *at, |b| b[3] ^= 1));
    let seen = healthy(&image, true);
    let [group] = seen.groups()[..] else {
        panic!("one group");
    };
    assert!(group.compared_all());
    assert_eq!(group.digests, blocks.len() as u64);
    assert_eq!(group.counts.of(Code::Digest), 2);
    assert_eq!(group.status(), Status::Corrupt);
    let report = seen.result.unwrap();
    assert_eq!(report.contents, Contents::Complete);
    assert_eq!(report.counts.of(Code::Digest), 2);
}
