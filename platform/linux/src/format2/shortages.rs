// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Refused allocations at each point where a mount asks for memory, and the real size of
//! what it reserves. No test here needs FUSE or takes memory away from the machine: a
//! request is refused before it reaches the allocator.

use super::{
    RecoveryCause, RecoveryFailure, Shortage,
    engine::Engine,
    memory::{GROWTH, GroupMemory, MountLimits, One, Pool, RecoveryMemory},
    mount::{Format2, Ready, format, recover},
};
use crate::{
    Image,
    image::tests::{Call, calls, watch},
};
use astrafs_core::{
    BLOCK_SIZE,
    format2::{
        Context,
        fsck::{Options, Status},
        journal::{
            recover::RecoverError,
            scan::ScanError,
            storage::{Exhausted, Limits, Pages, Reservation, Resource},
        },
        layout::GroupLayout,
        mkfs::{Integrity, open_writable},
    },
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    fs, io,
    ops::Range,
    path::Path,
};
use tempfile::tempdir;

std::thread_local! {
    /// The request that is refused, counted from now, and every request so far.
    static REFUSE: Cell<Option<usize>> = const { Cell::new(None) };
    /// Whether every request after that one is refused too, and how many were.
    static STAYS: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<usize> = const { Cell::new(0) };
    static ASKED: RefCell<Vec<(&'static str, u64)>> = const { RefCell::new(Vec::new()) };
    static OBSERVED: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// Called at each request for memory.
pub(super) fn refuses(what: &'static str, bytes: u64) -> bool {
    ASKED.with_borrow_mut(|all| all.push((what, bytes)));
    match REFUSE.get() {
        Some(0) => {
            if !STAYS.get() {
                REFUSE.set(None);
            }
            COUNT.set(COUNT.get() + 1);
            true
        }
        more => {
            REFUSE.set(more.map(|n| n - 1));
            false
        }
    }
}

/// Refuse the request after `skip` others.
pub(super) fn refuse(skip: usize) {
    REFUSE.set(Some(skip));
}

/// Refuse that request and all behind it, until [`refusals`].
pub(super) fn refuse_from(skip: usize) {
    COUNT.set(0);
    STAYS.set(true);
    REFUSE.set(Some(skip));
}

/// End of the shortage of [`refuse_from`]: how many requests were refused.
pub(super) fn refusals() -> usize {
    STAYS.set(false);
    REFUSE.set(None);
    COUNT.take()
}

/// Whether a refusal still waits for its request. None waits afterwards.
pub(super) fn still_waiting() -> bool {
    REFUSE.take().is_some()
}

/// The requests since the last question.
pub(super) fn asked() -> Vec<(&'static str, u64)> {
    ASKED.take()
}

/// Called when a recovery shows its evidence.
pub(super) fn observed(group: u32) {
    OBSERVED.with_borrow_mut(|all| all.push(group));
}

pub(super) const LIMITS: MountLimits = MountLimits {
    cache_bytes: 1 << 20,
    open_files: 8,
    inode_state: 8,
    pinned_blocks: None,
    held_extents: 0,
    threads: 2,
    idle_checkpoint: std::time::Duration::ZERO,
    report: false,
};

/// Open the image and recover these groups. `then` runs instead of a server.
pub(super) fn mounted<R>(
    path: &Path,
    ids: &[u32],
    then: impl FnOnce(&mut Vec<Ready<'_>>) -> R,
) -> io::Result<R> {
    mounted_with(path, ids, &LIMITS, then)
}

pub(super) fn mounted_with<R>(
    path: &Path,
    ids: &[u32],
    limits: &MountLimits,
    then: impl FnOnce(&mut Vec<Ready<'_>>) -> R,
) -> io::Result<R> {
    let mut image = Image::open(path)?;
    let choice = open_writable(&mut image).unwrap();
    let contexts: Vec<_> = ids
        .iter()
        .map(|id| Context::new(choice.decoded(), *id).unwrap())
        .collect();
    watch();
    OBSERVED.take();
    ASKED.take();
    let mut memory = Vec::new();
    let mut ready = recover(path, &image, &contexts, limits, &mut memory)?;
    Ok(then(&mut ready))
}

/// Make a volume whose groups all have live transactions, as after a kill: from so many
/// new files each.
pub(super) fn pending(path: &Path, journal: u32, files: &[usize], integrity: Integrity) {
    pending_in(path, journal, 200, files, integrity);
}

/// The same with so many blocks for each group beside its journal.
pub(super) fn pending_in(
    path: &Path,
    journal: u32,
    more: u64,
    files: &[usize],
    integrity: Integrity,
) {
    let groups = files.len() as u32;
    let blocks = 2 + u64::from(groups) * (u64::from(journal) + more);
    let options = Format2 {
        groups,
        journal,
        integrity,
    };
    format(path, blocks, &options).unwrap();
    let ids: Vec<_> = (1..=groups).collect();
    mounted(path, &ids, |ready| {
        for (group, files) in ready.iter().zip(files) {
            for i in 0..*files {
                let engine: &Engine<'_> = &group.engine;
                let (attr, fh) = engine.file(1, format!("f{i}").as_bytes()).unwrap();
                let bytes = [group.engine.group as u8; 100];
                engine.write(attr.ino.0, fh, 0, &bytes).unwrap();
                engine.release(fh).unwrap();
            }
        }
    })
    .unwrap();
}

/// The transactions that each group still has to replay.
pub(super) fn live(path: &Path) -> Vec<u64> {
    let checked = super::check(path, Options::default()).unwrap().unwrap();
    let status = checked.report.status();
    assert!(
        matches!(status, Status::Clean | Status::ReplayRequired),
        "{status:?} {:?}",
        checked.findings
    );
    checked.groups.iter().map(|g| g.transactions).collect()
}

fn failure(error: &io::Error) -> &RecoveryFailure {
    error.get_ref().unwrap().downcast_ref().unwrap()
}

fn layouts(path: &Path) -> Vec<GroupLayout> {
    let choice = open_writable(&mut Image::open(path).unwrap()).unwrap();
    let layout = choice.decoded().layout;
    (0..layout.groups())
        .map(|i| layout.group(i).unwrap())
        .collect()
}

fn bytes_of(group: &GroupLayout) -> Range<usize> {
    group.start() as usize * BLOCK_SIZE..group.end() as usize * BLOCK_SIZE
}

/// What reached one group below the mount.
#[derive(Debug, Default)]
struct Traffic {
    reads: usize,
    flushes: usize,
    /// The number of flushes before each write, and whether the write went to a tail.
    writes: Vec<(usize, bool)>,
}

impl Traffic {
    /// The fence, one floor record, the homes, the new tail, each with its flush.
    fn phases_of_a_recovery(&self) -> bool {
        let count = |phase, tail| self.writes.iter().filter(|w| **w == (phase, tail)).count();
        self.flushes == 4
            && count(1, true) != 0
            && count(2, false) != 0
            && count(3, true) != 0
            && count(1, true) + count(2, false) + count(3, true) == self.writes.len()
    }
}

/// Sort the calls by the group that they went to. A flush has no address. It belongs to
/// the group of the transfer before it.
fn traffic(path: &Path, calls: &[(Call, u64)]) -> Vec<Traffic> {
    let layouts = layouts(path);
    let mut all: Vec<_> = layouts.iter().map(|_| Traffic::default()).collect();
    let mut last = None;
    for (call, block) in calls {
        if *call != Call::EnterSync {
            last = layouts.iter().position(|g| g.contains(*block));
        }
        let at = last.expect("a call outside every group");
        match call {
            Call::Read => all[at].reads += 1,
            Call::Write => {
                let phase = (all[at].flushes, layouts[at].is_tail(*block));
                all[at].writes.push(phase);
            }
            Call::EnterSync | Call::Sync => all[at].flushes += 1,
        }
    }
    all
}

/// Refuse each request of a mount of three groups in turn.
#[test]
fn every_request_for_memory_can_be_refused() {
    let dir = tempdir().unwrap();
    let (first, path) = (dir.path().join("first"), dir.path().join("image"));
    let data_check = Integrity::Experimental { data_check: true };
    // Each group in the order of the mount needs more pages than the one before.
    let files = [2, 1, 3];
    pending(&first, 512, &files, data_check);
    let before = fs::read(&first).unwrap();
    let waiting = live(&first);
    assert!(waiting.iter().all(|n| *n >= 2), "{waiting:?}");
    // Not in the order of the numbers.
    let ids = [2, 1, 3];

    fs::copy(&first, &path).unwrap();
    mounted(&path, &ids, |_| ()).unwrap();
    for (n, group) in traffic(&path, &calls()).into_iter().enumerate() {
        println!("RECOVERED,group={},{group:?}", n + 1);
        assert!(
            group.reads != 0 && group.phases_of_a_recovery(),
            "{group:?}"
        );
    }
    // Every group as its recovery leaves it.
    let recovered = fs::read(&path).unwrap();
    let asked: Vec<_> = ASKED.take().into_iter().map(|(what, _)| what).collect();
    assert_eq!(OBSERVED.take(), ids);
    let start = asked.iter().position(|w| *w == GROWTH).unwrap();
    // Everything is there before the first scan, and a scan allocates nothing.
    assert!(asked[start..].iter().all(|w| *w == GROWTH), "{asked:?}");
    // What the recovery needs comes once, the rest for each of the three groups.
    let mut requests = BTreeMap::new();
    for what in &asked[..start] {
        *requests.entry(*what).or_insert(0) += 1;
    }
    let once = [
        "the images of a recovery",
        "recovery records",
        "damage records",
        "recovery buffers",
    ];
    let each = [
        ("writer records", 1),
        ("writer buffers", 1),
        ("held extents", 1),
        ("ledger buffers", 1),
        ("the ledger", 1),
        ("open files", 1),
        ("open references", 1),
        ("removed inodes", 2),
        ("a plan", 5),
        ("file work", 2),
        ("the metadata cache", 33),
        ("the threads", 1 + 3 * LIMITS.threads),
        ("a FUSE session", 1),
    ];
    let expected = once.map(|what| (what, 1)).into_iter();
    let expected = expected.chain(each.map(|(what, n)| (what, 3 * n)));
    let expected: BTreeMap<_, _> = expected.chain([("the groups", 2)]).collect();
    assert_eq!(requests, expected);
    println!(
        "REQUESTS,{} of the allocator,{} of a scan in memory that it has",
        start,
        asked.len() - start
    );

    let mut seen = BTreeMap::new();
    for (n, what) in asked.iter().enumerate() {
        fs::copy(&first, &path).unwrap();
        REFUSE.set(Some(n));
        let error = mounted(&path, &ids, |_| panic!("{what} was not missed")).unwrap_err();
        assert_eq!(REFUSE.take(), None);
        let calls = calls();
        let after = fs::read(&path).unwrap();
        let failure = failure(&error);
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        let done = failure.done;
        assert_eq!(OBSERVED.take(), ids[..done], "{what}");
        assert_eq!(failure.completed(), &ids[..done]);
        assert!(!failure.may_have_written());
        let left = live(&path);
        for (at, id) in ids.iter().enumerate() {
            let group = *id as usize - 1;
            assert_eq!(left[group], if at < done { 0 } else { waiting[group] });
        }
        if *what == GROWTH {
            let RecoveryCause::Recovery(RecoverError::Scan(ScanError::Resource(e))) = failure.cause
            else {
                panic!("{failure:?}");
            };
            assert_eq!(e.resource, Resource::Pages);
            // The scan of this group had begun, and it is the only one of its phases that
            // asks for memory.
            assert_eq!(failure.failed(), Some(ids[done]));
            assert_eq!(failure.untouched(), &ids[done + 1..]);
        } else {
            let RecoveryCause::Memory(Shortage {
                what: missed,
                bytes,
            }) = failure.cause
            else {
                panic!("{failure:?}");
            };
            assert!(missed == *what && bytes != 0);
            assert_eq!((failure.failed(), failure.untouched()), (None, &ids[..]));
            assert_eq!(calls, [], "{what}");
            assert!(error.to_string().ends_with(&format!(
                "{missed}. Nothing was written. Not examined: groups 2, 1, 3. No group is \
                 mounted. Run `astrafs check {}` for a report.",
                path.display()
            )));
        }
        // Each group by itself, from the calls below the mount and from the bytes.
        let layouts = layouts(&path);
        let seen_below = traffic(&path, &calls);
        for (at, id) in ids.iter().enumerate() {
            let (group, below) = (*id as usize - 1, &seen_below[*id as usize - 1]);
            let range = bytes_of(&layouts[group]);
            if at < done {
                assert!(below.phases_of_a_recovery(), "{what}: {below:?}");
                assert!(after[range.clone()] == recovered[range], "{what} {id}");
                continue;
            }
            assert_eq!(
                (&below.writes[..], below.flushes),
                (&[][..], 0),
                "{what} {id}"
            );
            assert_eq!(
                below.reads != 0,
                *what == GROWTH && at == done,
                "{what} {id}"
            );
            assert!(after[range.clone()] == before[range], "{what} {id}");
        }
        let header = ..layouts[0].start() as usize * BLOCK_SIZE;
        assert!(after[header] == before[header]);
        if done == 0 {
            assert!(after == before);
        }
        *seen.entry((*what, done)).or_insert(0) += 1;

        // The memory is back, and so is the mount.
        mounted(&path, &ids, |ready| {
            for group in ready {
                let memory = super::engine::ReaderMemory::new().unwrap();
                let mut reader = group.engine.reader(memory);
                for i in 0..files[group.engine.group as usize - 1] {
                    let name = format!("f{i}");
                    let attr = group
                        .engine
                        .lookup(&mut reader, 1, name.as_bytes())
                        .unwrap()
                        .attr;
                    assert_eq!(attr.size, 100);
                    let id = group.engine.group;
                    let fh = group.engine.open(attr.ino.0).unwrap();
                    let bytes = group.engine.read(&mut reader, attr.ino.0, fh, 0, 200);
                    assert_eq!(bytes.unwrap(), [id as u8; 100]);
                    group.engine.release(fh).unwrap();
                }
            }
        })
        .unwrap();
    }
    println!("REFUSED,{} requests,{seen:?}", asked.len());
    for done in 0..3 {
        assert!(seen[&(GROWTH, done)] >= 2);
    }
}

/// A growing store that stops half way keeps what it has, and goes on later.
#[test]
fn a_partial_pool_is_a_pool() {
    let mut pool = Pool::default();
    pool.reserve(3).unwrap();
    pool.page_mut(2).unwrap().fill(7);
    for refused in 0..4 {
        let had = (0..).take_while(|i| pool.page(*i).is_some()).count();
        REFUSE.set(Some(refused));
        assert_eq!(pool.reserve(had + 5), Err(Exhausted));
        assert!(pool.page(had + refused).is_none());
        assert_eq!(pool.page(2).unwrap(), &[7; BLOCK_SIZE]);
    }
    pool.reserve(30).unwrap();
    assert!(pool.page(29).is_some() && pool.page(30).is_none());
    ASKED.take();
    pool.reserve(10).unwrap();
    assert_eq!(ASKED.take().len(), 0);

    REFUSE.set(Some(0));
    let missed = One::new("one", || [0u8; 10]).err();
    let what = "one";
    assert_eq!(missed, Some(Shortage { what, bytes: 10 }));
}

/// The real capacities. Recovery needs the same for 1 group and for 64, and a group
/// keeps nothing of it.
#[test]
fn recovery_memory_follows_the_largest_group() {
    let dir = tempdir().unwrap();
    let cases = [
        (512, 1, 2_113_424, 2_113_568),
        (512, 64, 2_113_424, 2_113_568),
        (1_024, 1, 4_222_864, 4_223_104),
        (1_024, 64, 4_222_864, 4_223_104),
        (65_536, 1, 269_991_824, 270_004_400),
    ];
    for (journal, groups, fixed, bound) in cases {
        let path = dir.path().join(format!("{journal}-{groups}"));
        let options = Format2 {
            groups,
            journal,
            ..Format2::default()
        };
        let blocks = 2 + u64::from(groups) * (u64::from(journal) + 200);
        format(&path, blocks, &options).unwrap();
        let choice = open_writable(&mut Image::open(&path).unwrap()).unwrap();
        let contexts: Vec<_> = (1..=groups)
            .map(|id| Context::new(choice.decoded(), id).unwrap())
            .collect();
        let memory = RecoveryMemory::new(&contexts).unwrap();
        let parts = memory.capacities();
        assert_eq!(parts.iter().sum::<usize>(), fixed, "{parts:?}");
        assert_eq!(memory.used(), 0);
        assert_eq!(Reservation::for_group(&contexts[0]).bytes(), fixed as u64);
        assert_eq!(Limits::for_group(&contexts[0]).bytes, bound);

        ASKED.take();
        let group = GroupMemory::new(&contexts[0], &MountLimits::default()).unwrap();
        let mut asked = BTreeMap::new();
        for (what, bytes) in ASKED.take() {
            *asked.entry(what).or_insert(0) += bytes;
        }
        println!("MEMORY,J={journal},asked for one group={asked:?}");
        let own = group.writer_capacities();
        println!("MEMORY,J={journal},N={groups},recovery={parts:?},writer of one group={own:?}");
        assert_eq!(own[0], 16 * (journal as usize - 4));
        assert_eq!((own[1], own[4]), (24_576, 0));
    }
}

/// After the recovery of full rings each writer begins without a page.
#[test]
fn a_writer_keeps_no_image_of_the_recovery() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("image");
    pending(&path, 512, &[25; 3], Integrity::Off);
    let mut image = Image::open(&path).unwrap();
    let choice = open_writable(&mut image).unwrap();
    let contexts = [1, 2, 3].map(|id| Context::new(choice.decoded(), id).unwrap());
    let mut memory = Vec::new();
    recover(&path, &image, &contexts, &LIMITS, &mut memory).unwrap();
    for group in &memory {
        assert_eq!(group.writer_capacities()[4], 0);
        // The rest has moved into the running group and gone with it.
        assert!(group.parts.is_none());
    }
}
