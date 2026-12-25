// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What a check does when memory, reads or the image let it down.

use crate::{
    cases::{Edit, golden, image_of},
    gallery::GALLERY,
    hostile::{edit, judge, metadata},
    rig::{Rng, peek, poke, store},
    stack,
    world::{
        check::{Desk, Findings, check, check_on, still},
        recovered,
    },
};
use astrafs_core::format2::{
    fsck::{self, Code, Detail, Options, Part, Shortage, Status},
    mkfs,
};
use astrafs_simulator::{Edge, Fault, Image, SimError, Simulator};

/// Check with less memory.
fn starved(image: &Image, change: impl FnOnce(&mut Desk)) -> (Status, Findings) {
    let mut device = still(image);
    let choice = mkfs::open(&mut device).unwrap();
    let mut desk = Desk::new(&choice);
    change(&mut desk);
    let mut found = Findings::default();
    let memory = &mut desk.memory();
    let report = fsck::check(&mut device, &choice, memory, Options::default(), &mut found);
    (report.unwrap().status(), found)
}

fn shortage(found: &Findings) -> Vec<Shortage> {
    let all = found.all.iter().filter(|f| f.code == Code::Resource);
    all.map(|f| match f.detail {
        Detail::Shortage(s) => s,
        other => panic!("{other:?}"),
    })
    .collect()
}

#[test]
fn too_little_memory_is_never_clean() {
    for piece in &GALLERY {
        let image = image_of(&golden(piece.name));
        let good = check(&image).0.status();
        let (_, all) = starved(&image, |_| ());
        let most = all.groups.iter().map(|g| g.inodes).max().unwrap() as usize;

        // Each number of slots for inodes. The need is the count of the group.
        for cap in 0..=most {
            let (status, found) = starved(&image, |d| d.inodes.cap = cap);
            if cap == most {
                assert_eq!(status, good);
                continue;
            }
            assert_eq!(status, Status::ResourceLimit, "{} {cap}", piece.name);
            for s in shortage(&found) {
                assert!(matches!(s, Shortage::Inodes { needed } if needed > cap as u64));
            }
        }
        // One word less than the largest group needs.
        let (status, found) = starved(&image, |d| d.owned.cap -= 1);
        assert_eq!(status, Status::ResourceLimit);
        assert!(matches!(shortage(&found)[0], Shortage::Owned { .. }));
        // The journal: images, records and the limit on recovery.
        let images = all.groups.iter().map(|g| g.images).max().unwrap();
        for cap in 0..images as usize {
            let (status, found) = starved(&image, |d| d.heap.cap = Some(cap));
            assert_eq!(status, Status::ResourceLimit, "{} {cap}", piece.name);
            assert!(matches!(shortage(&found)[0], Shortage::Journal(_)));
        }
        if images > 0 {
            let (status, _) = starved(&image, |d| d.records.clear());
            assert_eq!(status, Status::ResourceLimit);
        }
    }
}

/// The memory of `doc/format2-fsck.md`.
#[test]
fn memory_as_documented() {
    assert_eq!(size_of::<fsck::InodeSlot>(), 32);
    assert_eq!(size_of::<fsck::Buffers>(), 27 * 4096);
    let choice = mkfs::open(&mut still(&image_of(&golden("groups")))).unwrap();
    let (journal, words) = fsck::needs(&choice);
    // 700 blocks, of which the anchor, the journal, the bitmap and the summary are fixed.
    assert_eq!(words, (700u64 - 1 - 512 - 2).div_ceil(64));
    println!("journal reservation: {journal:?}");
}

/// A shortage in one group leaves the others checked.
#[test]
fn groups_are_independent() {
    let mut edit = Edit::new("groups");
    let (_, good) = check(&edit.image);
    let of = |group: usize| good.groups[group - 1].group;
    let third = of(3).start();
    edit.image = poke(&edit.image, of(1).start(), |b| b[80] ^= 1);
    edit.image = poke(&edit.image, third, |b| b[80] ^= 1);
    let (report, found) = check(&edit.image);
    let by: Vec<_> = found
        .all
        .iter()
        .map(|f| (f.group.unwrap(), f.code))
        .collect();
    let lost = |g| [(g, Code::Anchor), (g, Code::Unchecked)];
    assert_eq!(by, [lost(1), lost(3)].concat());
    assert_eq!(found.groups[1], good.groups[1]);
    assert_eq!(found.groups[1].status(), Status::ReplayRequired);
    assert_eq!((report.groups, report.pending), (3, 1));
    assert_eq!(report.status(), Status::Corrupt);
}

/// More findings of one code than are shown.
#[test]
fn omitted_findings_are_counted() {
    let mut edit = Edit::new("filled-plain");
    for number in 8..=20 {
        edit.inode(number, |r| r[20] = 9);
    }
    let run = |shown| {
        let options = Options { data: false, shown };
        check_on(&mut still(&edit.image), options).unwrap()
    };
    for (shown, left) in [(0, 13), (1, 12), (8, 5), (12, 1), (13, 0), (100, 0)] {
        let (report, found) = run(shown);
        // The advisory free count of this image lags behind, which is one more.
        assert_eq!(report.counts.of(Code::FreeCount), 1);
        assert_eq!(report.omitted, left + u64::from(shown == 0));
        assert_eq!(found.codes(), vec![Code::LinkCount; 13 - left as usize]);
        assert_eq!(report.counts.of(Code::LinkCount), 13);
        assert_eq!(report.status(), Status::Corrupt);
    }
    assert_eq!(Options::default().shown, 8);
}

/// A failed read ends the check without a report, wherever it is.
#[test]
fn every_failed_read_is_an_error() {
    for name in [
        "filled-digests",
        "pending-data-check",
        "orphans",
        "sparse-trees",
    ] {
        let image = image_of(&golden(name));
        let options = Options {
            data: true,
            ..Options::default()
        };
        let mut device = still(&image);
        let choice = mkfs::open(&mut device).unwrap();
        let before = device.reads;
        check_on(&mut device, options).unwrap();
        let reads = device.reads - 2 * before;
        println!("READS,{name},{reads}");
        for i in 0..reads as usize {
            let mut sim = Simulator::reopen(image.clone());
            sim.inject_at(i, Fault::Io(Edge::Before)).unwrap();
            let mut desk = Desk::new(&choice);
            let mut found = Findings::default();
            let memory = &mut desk.memory();
            let error = fsck::check(&mut sim, &choice, memory, options, &mut found).unwrap_err();
            assert_eq!((error.group, error.error), (1, SimError::InjectedIo));
            assert!(found.codes().is_empty(), "{:?}", found.all);
            use astrafs_simulator::Operation::Read;
            assert_eq!(sim.trace()[i..], [Read(error.block)]);
        }
    }
}

/// The parts of a check that other findings leave out are named.
#[test]
fn parts_that_were_not_checked_are_named() {
    // An unreadable inode leaf and an unreadable leaf of a directory. The first one
    // leaves out the links too.
    let mut edit = Edit::new("filled-plain");
    let leaf = edit.inode(31, |_| ());
    edit.image = poke(&edit.image, leaf, |b| b[70] ^= 1);
    let leaf = edit.names(7, |_| ());
    edit.image = poke(&edit.image, leaf, |b| b[70] ^= 1);
    let (_, found) = check(&edit.image);
    let parts: Vec<_> = found
        .all
        .iter()
        .filter_map(|f| match f.detail {
            Detail::Part(part) => Some(part),
            _ => None,
        })
        .collect();
    assert_eq!(parts, [Part::Inodes, Part::Leaks]);
}

/// Random edits with good seals, one seed for each golden image. Fewer in a debug build.
fn random_damage(names: &[&str]) {
    let rounds = if cfg!(debug_assertions) { 40 } else { 400 };
    let mut seen = std::collections::BTreeMap::new();
    for name in names {
        let index = GALLERY.iter().position(|p| p.name == *name).unwrap();
        let mut rng = Rng(0x5eed + index as u64);
        let image = image_of(&golden(name));
        let blocks = metadata(&image);
        for _ in 0..rounds {
            let mut bad = image.clone();
            for _ in 0..=rng.next() % 2 {
                bad = edit(&bad, &blocks, &mut || rng.next());
            }
            *seen.entry(format!("{:?}", judge(&bad))).or_insert(0) += 1;
        }
    }
    println!("RANDOM,{names:?},{seen:?}");
}

#[test]
fn random_damage_plain() {
    random_damage(&["fresh", "filled-plain", "pending-plain"]);
}

#[test]
fn random_damage_integrity() {
    random_damage(&["filled-digests", "pending-digests", "filled-data-check"]);
}

#[test]
fn random_damage_others() {
    random_damage(&["pending-data-check", "orphans", "groups", "sparse-trees"]);
}

/// Each home of a checkpoint in its older, valid state, as after a lost write. Where a
/// check finds nothing, the raw-block reader accepts the volume too, so no rule of the
/// format sees it. The counts are in `doc/format2-fsck.md`.
#[test]
fn stale_homes() {
    let mut seen = std::collections::BTreeMap::new();
    for name in ["pending-plain", "pending-digests", "pending-data-check"] {
        let old = image_of(&golden(name));
        let ctx = Edit::new(name).ctx;
        let g = ctx.group;
        let new = recovered(&old, &ctx).1;
        let homes = std::iter::once(g.start()).chain(g.bitmap_start()..g.end());
        for home in homes.filter(|b| peek(&old, *b) != peek(&new, *b)) {
            let kind = match peek(&new, home) {
                page if page.starts_with(b"AFS2") => {
                    String::from_utf8_lossy(&page[..8]).into_owned()
                }
                _ => continue,
            };
            let before = peek(&old, home) == [0; 4096];
            let status = judge(&store(&new, &[(home, peek(&old, home))])).unwrap();
            if before {
                assert_eq!(status, Status::Corrupt, "{kind} was never written");
            }
            *seen
                .entry((kind, before, format!("{status:?}")))
                .or_insert(0) += 1;
        }
    }
    println!("STALE,{seen:#?}");
    let of = |status: Status| {
        let status = format!("{status:?}");
        let all = seen.iter().filter(|((.., s), _)| *s == status);
        all.map(|(_, n)| *n).sum::<u32>()
    };
    assert!(of(Status::Corrupt) > 0);
}

#[test]
fn stack_use() {
    let used = stack::measure("bounds::stack_child");
    stack::assert_within(used, 13, 12);
}

/// A check with data of all golden images and a repair, on a thread with some of its
/// stack taken. Runs only as a child of [`stack_use`].
#[test]
fn stack_child() {
    if !stack::is_child() {
        return;
    }
    let mut images: Vec<_> = GALLERY.iter().map(|p| image_of(&golden(p.name))).collect();
    let mut edit = Edit::new("filled-plain");
    let home = edit.ctx.group.summary_start();
    edit.image = poke(&edit.image, home, |b| b[70] ^= 1);
    images.push(edit.image);
    let options = Options {
        data: true,
        ..Options::default()
    };
    for image in images {
        let mut sim = Simulator::reopen(image);
        let choice = mkfs::open(&mut sim).unwrap();
        let mut desk = Desk::new(&choice);
        let mut found = Findings::default();
        stack::on_thread(|| {
            let memory = &mut desk.memory();
            let result = fsck::check(&mut sim, &choice, memory, options, &mut found);
            if result.unwrap().status() == Status::Degraded {
                let planned = &mut |_, _| ();
                let sink = &mut found;
                fsck::repair_summaries(&mut sim, &choice, memory, true, sink, planned).unwrap();
            }
        });
    }
}
