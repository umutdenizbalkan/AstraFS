// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! What the operations on names did with the code of `cfe1637`, before AFS-KCORE1d changed
//! how they keep their paths and records.
//!
//! The files in `before/` have a line for each group of runs with sums that a person can read and a hash
//! of every detail: the result with its whole error, the addresses read in order, the counts of
//! the walks and of the ledger, what the plan holds, promises and releases, whether the group
//! has stopped, each block written with its bytes, and the flushes. `scenes.txt` also has the state
//! after a restart of a group that gave each call a plan of its own.
//!
//! `recovery.txt` is what a restart finds after the runs themselves, where all calls have one plan:
//! from the durable bytes right after the commit, and again after the checkpoint. The old core
//! wrote it in the correction pass of KCORE1d.
//!
//! To see the details, or to write the file of another base:
//!
//! ```sh
//! ASTRAFS_NAMES=DIR ASTRAFS_NAME_DETAILS=ANOTHER_DIR \
//!   cargo test --release -p astrafs-simulator --test format2_names before::
//! ```

use crate::{
    crash::cases,
    deep::{full_paths, two_chains},
    desk::{Sheets, volume},
    grove::seal,
    rig::{Heap, peek, store},
    world::{
        Done, Op, PURPOSES, State, World, apply, at, attributes, name, on, open, recovered,
        state_of,
    },
};
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::{Need, Plan},
        anchor::Anchor,
        attributes::AttributeUpdate,
        inode::InodeRecord,
        journal::writer::CommitOrder,
        mkfs::Integrity,
        names::{InodeId, NameError, NamedInode, lookup_name},
        namespace::Namespace,
        opens::Unnamed,
    },
};
use astrafs_simulator::{Image, SimError, Simulator};
use std::fmt::Write;

/// The three configurations, and the order in which each commits.
pub const CONFIGURATIONS: [(&str, Integrity, CommitOrder); 3] = [
    ("plain", Integrity::Off, CommitOrder::TwoFlush),
    (
        "digests",
        Integrity::Experimental { data_check: false },
        CommitOrder::TwoFlush,
    ),
    (
        "data check",
        Integrity::Experimental { data_check: true },
        CommitOrder::DataCheck,
    ),
];

fn fnv(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3)
    })
}
const SEED: u64 = 0xcbf2_9ce4_8422_2325;

/// A device that writes down what it is asked, and can fail one read.
pub struct Tape {
    pub sim: Simulator,
    pub reads: Vec<u64>,
    /// The read with this number fails.
    pub fail: Option<usize>,
    /// Block and hash of each write, `None` for a flush.
    pub writes: Vec<Option<(u64, u64)>>,
}

impl Tape {
    pub fn new(image: &Image) -> Self {
        Self {
            sim: Simulator::reopen(image.clone()),
            reads: Vec::new(),
            fail: None,
            writes: Vec::new(),
        }
    }
    fn clear(&mut self) {
        self.reads.clear();
        self.writes.clear();
        self.fail = None;
    }
}

impl ReadBlocks for Tape {
    type Error = SimError;
    fn capacity(&mut self) -> Result<u64, SimError> {
        self.sim.capacity()
    }
    fn read(&mut self, block: u64, out: &mut Block) -> Result<(), SimError> {
        self.reads.push(block);
        if self.fail == Some(self.reads.len() - 1) {
            // Whatever was in the page is no answer.
            out.fill(0xa5);
            return Err(SimError::InjectedIo);
        }
        self.sim.read(block, out)
    }
}

impl BlockDevice for Tape {
    fn write(&mut self, block: u64, data: &Block) -> Result<(), SimError> {
        self.writes.push(Some((block, fnv(SEED, data))));
        self.sim.write(block, data)
    }
    fn flush(&mut self) -> Result<(), SimError> {
        self.writes.push(None);
        self.sim.flush()
    }
}

/// One call on an open plan.
#[derive(Clone, Debug)]
pub enum Act {
    Name(Op),
    /// The same while these inodes are in use.
    Open(Op, Vec<u64>),
    Unnamed,
    Attributes(u64),
    /// Directory and name, in the plan's view.
    Look(u64, Vec<u8>),
}

/// What a call returned, by value as the core gives it.
#[derive(Debug)]
#[allow(dead_code)]
pub enum Told {
    Done(Done),
    Unnamed(Unnamed),
    Record(InodeRecord),
    Name(Option<NamedInode>),
}

/// It takes little stack of its own, because `stacks.rs` measures the calls through it.
pub fn act<D: ReadBlocks>(
    ns: &mut Namespace<'_, '_, '_, '_, D, Heap>,
    plan: &mut Plan<'_, Heap>,
    act: &Act,
) -> Result<Told, NameError<D::Error>> {
    match act {
        Act::Name(op) => apply(ns, plan, op, 7).map(Told::Done),
        Act::Open(op, open) => in_use(ns, plan, op, open),
        Act::Unnamed => unnamed(ns, plan),
        Act::Attributes(number) => attribute(ns, plan, *number),
        Act::Look(dir, name) => look(ns, plan, *dir, name),
    }
}

#[inline(never)]
fn in_use<D: ReadBlocks>(
    ns: &mut Namespace<'_, '_, '_, '_, D, Heap>,
    plan: &mut Plan<'_, Heap>,
    op: &Op,
    open: &[u64],
) -> Result<Told, NameError<D::Error>> {
    let is_open = |n: u64| open.contains(&n);
    let mut busy = Namespace {
        device: &mut *ns.device,
        writer: ns.writer,
        ledger: &mut *ns.ledger,
        work: &mut *ns.work,
        is_open: &is_open,
        counts: ns.counts,
    };
    let result = apply(&mut busy, plan, op, 7);
    ns.counts = busy.counts;
    result.map(Told::Done)
}

#[inline(never)]
fn unnamed<D: ReadBlocks>(
    ns: &mut Namespace<'_, '_, '_, '_, D, Heap>,
    plan: &mut Plan<'_, Heap>,
) -> Result<Told, NameError<D::Error>> {
    ns.create_unnamed(plan, &attributes(7), at(7))
        .map(Told::Unnamed)
}

#[inline(never)]
fn attribute<D: ReadBlocks>(
    ns: &mut Namespace<'_, '_, '_, '_, D, Heap>,
    plan: &mut Plan<'_, Heap>,
    number: u64,
) -> Result<Told, NameError<D::Error>> {
    let update = AttributeUpdate {
        permissions: Some(0o7),
        mtime: Some(at(1)),
        ..Default::default()
    };
    ns.set_attributes(plan, InodeId { group: 1, number }, &update, at(7))
        .map(Told::Record)
}

#[inline(never)]
fn look<D: ReadBlocks>(
    ns: &mut Namespace<'_, '_, '_, '_, D, Heap>,
    plan: &Plan<'_, Heap>,
    dir: u64,
    name: &[u8],
) -> Result<Told, NameError<D::Error>> {
    let mut view = plan.view(ns.device, ns.writer)?;
    let found = lookup_name(&mut view, dir, name, ns.work);
    ns.counts = view.counts;
    found.map(Told::Name)
}

/// The calls of one plan. The commit follows if the plan can still have one.
struct Run<'r> {
    image: &'r Image,
    ctx: &'r Context,
    order: CommitOrder,
    acts: &'r [Act],
    /// Which read of the last call fails. Then the call comes once more.
    fail: Option<usize>,
}

/// What a run has left on the device, as copies that no recovery has touched.
struct Kept {
    /// The newest transaction before the run.
    from: u64,
    /// The transaction of the run, and the durable bytes when its commit returned.
    committed: Option<(u64, Image)>,
    /// The durable bytes at the end. That is after a checkpoint, unless the group has stopped.
    end: Image,
}

/// What a restart finds in such bytes, and nothing else tells it.
#[derive(Debug, PartialEq)]
struct Found {
    newest: u64,
    anchor: Anchor,
    state: State,
}

fn restart(image: &Image, ctx: &Context) -> Found {
    let (found, rested) = on(image, ctx, CommitOrder::TwoFlush, |w| Found {
        newest: w.writer.newest(),
        anchor: w.view().anchor(&mut [0; 4096]).unwrap(),
        state: w.state(),
    });
    // The homes after the recovery say the same, and so do the checker and its counts.
    assert_eq!(state_of(&rested, ctx), found.state);
    let directories = found.state.inodes.values().filter(|r| r.is_dir()).count();
    assert_eq!(found.anchor.inodes, found.state.inodes.len() as u64);
    assert_eq!(found.anchor.directories, directories as u64);
    found
}

/// The recoveries of a group of runs.
#[derive(Default)]
struct Restarts {
    text: String,
    runs: u64,
    committed: u64,
    recoveries: u64,
}

impl Restarts {
    /// Recover what the run has left, each copy alone.
    fn recover(&mut self, what: &str, run: &Run<'_>, kept: &Kept) {
        let end = restart(&kept.end, run.ctx);
        self.runs += 1;
        self.recoveries += 1;
        let newest = kept.committed.as_ref().map_or(kept.from, |c| c.0);
        if let Some((sequence, image)) = &kept.committed {
            // However many calls it had, a plan is one transaction, and a checkpoint is none.
            assert_eq!(*sequence, kept.from + 1, "{what}");
            assert!(*image != kept.end, "{what}: the checkpoint has written");
            assert_eq!(restart(image, run.ctx), end, "{what}");
            self.committed += 1;
            self.recoveries += 1;
        }
        assert_eq!(end.newest, newest, "{what}");
        writeln!(
            self.text,
            "RUN {what}, {} calls, fail {:?}, {} to {newest}\n{end:?}",
            run.acts.len(),
            run.fail,
            kept.from
        )
        .unwrap();
    }

    /// A run and its recovery. Returns the reads of the last call.
    fn run(&mut self, page: &mut Page, what: &str, run: &Run<'_>) -> usize {
        let reads = page.run(what, run);
        self.recover(what, run, page.kept.as_ref().unwrap());
        reads
    }

    fn line(&self, book: &mut Book, what: &str) {
        writeln!(
            book.lines,
            "{what},runs={},committed={},recoveries={},hash={:016x}",
            self.runs,
            self.committed,
            self.recoveries,
            fnv(SEED, self.text.as_bytes()),
        )
        .unwrap();
        writeln!(book.details, "PAGE {what}\n{}", self.text).unwrap();
    }
}

#[derive(Default)]
struct Page {
    text: String,
    runs: u64,
    done: u64,
    stopped: u64,
    reads: u64,
    writes: u64,
    flushes: u64,
    /// Of the last run, if it had a plan.
    kept: Option<Kept>,
}

impl Page {
    /// Returns the number of reads of the last call.
    fn run(&mut self, what: &str, run: &Run<'_>) -> usize {
        let mut device = Tape::new(run.image);
        let text = &mut self.text;
        let mut last = 0;
        let (mut from, mut committed) = (None, None);
        writeln!(text, "RUN {what}, fail {:?}", run.fail).unwrap();
        open(&mut device, run.ctx, run.order, |w| {
            w.device.clear();
            let mut sheets = Sheets::new(250, 128);
            let writer = &*w.writer;
            let begun = w
                .ledger
                .begin(w.device, writer, sheets.storage(), &Need::default());
            let mut plan = match begun {
                Ok(plan) => plan,
                Err(error) => {
                    writeln!(text, "no plan {error:?}, stopped {}", writer.is_stopped()).unwrap();
                    self.stopped += u64::from(writer.is_stopped());
                    return;
                }
            };
            from = Some(writer.newest());
            let mut calls: Vec<_> = run.acts.iter().map(|a| (a, None)).collect();
            if let (Some(n), Some(again)) = (run.fail, run.acts.last()) {
                calls.last_mut().unwrap().1 = Some(n);
                calls.push((again, None));
            }
            let mut all_done = true;
            for (call, fail) in calls {
                w.device.reads.clear();
                w.device.fail = fail;
                let before = w.ledger.stats;
                let mut ns = Namespace {
                    device: &mut *w.device,
                    writer,
                    ledger: &mut *w.ledger,
                    work: &mut *w.work,
                    is_open: &|_| false,
                    counts: Default::default(),
                };
                let result = act(&mut ns, &mut plan, call);
                let counts = ns.counts;
                all_done = result.is_ok();
                self.done += u64::from(all_done);
                last = w.device.reads.len();
                self.reads += last as u64;
                w.device.fail = None;
                writeln!(
                    text,
                    "{call:?}\n -> {result:?}\n reads {:?}\n {counts:?}\n {before:?}\n {:?}\n \
                     images {}/{} drawn {:?} promised {:?} released {:?}\n anchor {:?}\n stopped {}",
                    w.device.reads,
                    w.ledger.stats,
                    plan.images(),
                    plan.limit(),
                    PURPOSES.map(|p| plan.drawn(p)),
                    PURPOSES.map(|p| w.ledger.promised(p)),
                    plan.released(),
                    plan.anchor(),
                    writer.is_stopped(),
                )
                .unwrap();
            }
            self.stopped += u64::from(writer.is_stopped());
            if all_done && plan.images() != 0 {
                let done = w
                    .ledger
                    .commit(w.device, w.writer, &mut plan, &[], run.order);
                writeln!(text, "commit {done:?}").unwrap();
                if done.is_ok() {
                    committed = Some((w.writer.newest(), w.device.sim.durable().clone()));
                }
            }
            w.ledger.abort(plan);
            if !w.writer.is_stopped() {
                w.checkpoint();
            }
        });
        for write in &device.writes {
            writeln!(text, "{write:x?}").unwrap();
        }
        let flushes = device.writes.iter().filter(|w| w.is_none()).count() as u64;
        self.flushes += flushes;
        self.writes += device.writes.len() as u64 - flushes;
        self.runs += 1;
        self.kept = from.map(|from| Kept {
            from,
            committed,
            end: device.sim.into_durable(),
        });
        last
    }

    /// The same, and what a restart finds when each call had a plan and a commit of its own.
    /// That is another history than the one of the run, which [`Restarts`] recovers.
    fn whole(&mut self, what: &str, run: &Run<'_>) {
        self.run(what, run);
        let mut device = Tape::new(run.image);
        open(&mut device, run.ctx, run.order, |w| {
            for a in run.acts {
                let _ = w.plan(|ns, plan| act(ns, plan, a));
            }
        });
        let (state, _) = recovered(&device.sim.into_durable(), run.ctx);
        writeln!(self.text, "{state:?}").unwrap();
    }
}

#[derive(Default)]
struct Book {
    lines: String,
    details: String,
}

impl Book {
    fn page(&mut self, what: &str, page: &Page) {
        writeln!(
            self.lines,
            "{what},runs={},done={},stopped={},reads={},writes={},flushes={},hash={:016x}",
            page.runs,
            page.done,
            page.stopped,
            page.reads,
            page.writes,
            page.flushes,
            fnv(SEED, page.text.as_bytes()),
        )
        .unwrap();
        writeln!(self.details, "PAGE {what}\n{}", page.text).unwrap();
    }

    fn close(&self, saved: &str, name: &str) {
        for (variable, text) in [
            ("ASTRAFS_NAMES", &self.lines),
            ("ASTRAFS_NAME_DETAILS", &self.details),
        ] {
            if let Ok(path) = std::env::var(variable) {
                std::fs::write(format!("{path}/{name}"), text).unwrap();
            }
        }
        assert_eq!(self.lines.lines().count(), saved.lines().count());
        for (now, before) in self.lines.lines().zip(saved.lines()) {
            assert_eq!(now, before);
        }
    }
}

fn b(s: &str) -> Vec<u8> {
    s.as_bytes().to_vec()
}

/// A group, what happens in it before, and the calls of the plan.
pub struct Scene {
    pub what: String,
    pub before: Vec<Op>,
    pub acts: Vec<Act>,
}

pub fn scenes() -> Vec<Scene> {
    let mut all: Vec<_> = cases()
        .into_iter()
        .map(|c| Scene {
            what: c.what.into(),
            before: c.before,
            acts: vec![Act::Name(c.op)],
        })
        .collect();
    let mut add = |what: &str, before: &[Op], acts: Vec<Act>| {
        all.push(Scene {
            what: what.into(),
            before: before.to_vec(),
            acts,
        })
    };
    let tree = [
        Op::Mkdir(1, b("a")),
        Op::Mkdir(1, b("c")),
        Op::Create(2, b("one")),
        Op::Create(3, b("two")),
        Op::Link(4, 3, b("twin")),
        Op::Mkdir(2, b("sub")),
        Op::Mkdir(3, b("empty")),
    ];
    let mv =
        |from, old: &str, to, new: &str, replace| Op::Rename(from, b(old), to, b(new), replace);
    // The victim's orphan record waits on one side while the new name is made on the other.
    add(
        "replacing move over a file in use",
        &tree,
        vec![Act::Open(mv(2, "one", 3, "two", true), vec![5])],
    );
    add(
        "replacing move over a directory in use",
        &tree,
        vec![Act::Open(mv(2, "sub", 3, "empty", true), vec![7])],
    );
    add(
        "unlink of a file in use, then of one with two names",
        &tree,
        vec![
            Act::Open(Op::Unlink(3, b("two")), vec![5]),
            Act::Name(Op::Unlink(3, b("twin"))),
            Act::Name(Op::Unlink(2, b("one"))),
        ],
    );
    add(
        "rmdir of a directory in use",
        &tree,
        vec![Act::Open(Op::Rmdir(3, b("empty")), vec![7])],
    );
    add(
        "rename between two names of one inode",
        &tree,
        vec![
            Act::Name(mv(2, "one", 3, "twin", true)),
            Act::Name(mv(2, "one", 2, "one", true)),
        ],
    );
    add(
        "files without names and attributes",
        &tree,
        vec![
            Act::Unnamed,
            Act::Unnamed,
            Act::Attributes(4),
            Act::Attributes(1),
        ],
    );
    add(
        "many operations in one plan",
        &tree,
        vec![
            Act::Name(Op::Create(1, name(3, 255))),
            Act::Look(1, name(3, 255)),
            Act::Name(Op::Mkdir(6, b("deeper"))),
            Act::Name(mv(6, "deeper", 1, "up", false)),
            Act::Look(1, b("up")),
            Act::Name(Op::Rmdir(1, b("up"))),
            Act::Name(Op::Unlink(1, name(3, 255))),
            Act::Look(1, b("up")),
        ],
    );
    add(
        "refusals",
        &tree,
        vec![
            Act::Name(Op::Create(1, b("a"))),
            Act::Name(Op::Create(4, b("x"))),
            Act::Name(Op::Create(99, b("x"))),
            Act::Name(Op::Rmdir(1, b("a"))),
            Act::Name(Op::Unlink(1, b("a"))),
            Act::Name(Op::Rmdir(2, b("one"))),
            Act::Name(mv(1, "a", 6, "x", false)),
            Act::Name(mv(2, "one", 1, "a", true)),
            Act::Name(mv(2, "one", 3, "two", false)),
            Act::Name(Op::Link(2, 1, b("x"))),
            Act::Attributes(77),
            Act::Look(1, b("none")),
            Act::Look(4, b("none")),
        ],
    );
    all
}

pub fn ready(scene: &Scene, integrity: Integrity, order: CommitOrder) -> (Image, Context) {
    let (image, ctx) = volume(2 + 515 + 300, integrity);
    let ((), image) = on(
        &image,
        &ctx,
        order,
        |w: &mut World<'_, '_, '_, Simulator>| {
            for op in &scene.before {
                w.run(op).unwrap();
            }
            w.checkpoint();
        },
    );
    (image, ctx)
}

/// Every scene in all configurations: once as it is, then with each read of each call
/// failing once and the same call again. The calls after it are left out.
#[test]
fn operations_do_what_they_did_before() {
    let (mut book, mut rests) = (Book::default(), Book::default());
    for (what, integrity, order) in CONFIGURATIONS {
        for scene in scenes() {
            let (image, ctx) = ready(&scene, integrity, order);
            let (mut page, mut rest) = (Page::default(), Restarts::default());
            let mut run = Run {
                image: &image,
                ctx: &ctx,
                order,
                acts: &scene.acts,
                fail: None,
            };
            page.whole(&scene.what, &run);
            rest.recover(&scene.what, &run, page.kept.as_ref().unwrap());
            for calls in 1..=scene.acts.len() {
                (run.acts, run.fail) = (&scene.acts[..calls], None);
                for n in 0..rest.run(&mut page, &scene.what, &run) {
                    run.fail = Some(n);
                    rest.run(&mut page, &scene.what, &run);
                }
            }
            let what = format!("{},{what}", scene.what);
            book.page(&what, &page);
            rest.line(&mut rests, &what);
        }
    }
    book.close(include_str!("before/scenes.txt"), "scenes.txt");
    rests.close(include_str!("before/recovery.txt"), "recovery.txt");
}

/// The recovery of a run is one of its own transaction. The same calls with a plan for each
/// leave the same names, and are another history: that cannot stand in for it.
#[test]
fn separate_plans_leave_another_history() {
    let mut seen = 0;
    for (what, integrity, order) in CONFIGURATIONS {
        for scene in scenes() {
            // The calls that change something, of all calls.
            let changes = match &*scene.what {
                "many operations in one plan" => 5,
                "files without names and attributes" => 4,
                _ => continue,
            };
            let (image, ctx) = ready(&scene, integrity, order);
            let run = Run {
                image: &image,
                ctx: &ctx,
                order,
                acts: &scene.acts,
                fail: None,
            };
            let mut page = Page::default();
            page.run(&scene.what, &run);
            let kept = page.kept.unwrap();
            let (sequence, committed) = kept.committed.unwrap();
            let one = restart(&committed, &ctx);
            assert_eq!(one, restart(&kept.end, &ctx));
            assert_eq!((one.newest, sequence), (kept.from + 1, kept.from + 1));

            let mut newest = Vec::new();
            let ((), image) = on(&image, &ctx, order, |w| {
                for a in &scene.acts {
                    w.plan(|ns, plan| act(ns, plan, a)).unwrap();
                    newest.push(w.writer.newest() - kept.from);
                }
            });
            let apart = restart(&image, &ctx);
            assert_eq!(apart.newest, kept.from + changes, "{what}: {newest:?}");
            let names = |found: &Found| {
                let all = found.state.names.iter();
                all.flat_map(|(dir, names)| names.values().map(|n| (*dir, n.name.clone(), n.inode)))
                    .collect::<Vec<_>>()
            };
            assert_eq!(names(&one), names(&apart), "{what}, {}", scene.what);
            assert_eq!(one.anchor.inodes, apart.anchor.inodes);
            // Whatever the first scene makes it also removes, so there only the number of the
            // transaction tells them apart. The new inodes of the other have it.
            assert_ne!(one, apart, "{what}, {}", scene.what);
            assert_eq!(one.state == apart.state, changes == 5, "{what}");
            seen += 1;
        }
    }
    assert_eq!(seen, 6);
}

/// A way to damage a tree block. All but the first keep its checksum right.
const HARMS: u64 = 6;
fn harm(page: &Block, how: u64) -> Block {
    let mut bad = *page;
    match how {
        0 => bad[4000] ^= 1,
        // Newer than all, another owner, another level.
        1 => bad[48..56].copy_from_slice(&u64::MAX.to_le_bytes()),
        2 => bad[40] ^= 1,
        3 => bad[36] ^= 1,
        // The first key, and an entry of the bitmap or a child.
        4 => bad[64..72].copy_from_slice(&(1u64 << 62).to_le_bytes()),
        _ => bad[72] ^= 0x11,
    }
    if how > 0 {
        seal(&mut bad);
    }
    bad
}

/// Damage in each block that a call reads: first in the committed state alone, and then under
/// a plan that has changed something else, so that the committed state is asked again.
#[test]
fn damage_is_blamed_as_before() {
    let mut book = Book::default();
    let (_, integrity, order) = CONFIGURATIONS[1];
    let other = [
        None,
        Some(Act::Attributes(1)),
        Some(Act::Name(Op::Create(1, b("unrelated")))),
    ];
    for scene in scenes() {
        let (image, ctx) = ready(&scene, integrity, order);
        let last = scene.acts.last().unwrap();
        for (n, first) in other.iter().enumerate() {
            let mut page = Page::default();
            let acts: Vec<_> = first.iter().chain([last]).cloned().collect();
            let mut homes = Vec::new();
            for only in &acts {
                let mut device = Tape::new(&image);
                open(&mut device, &ctx, order, |w| {
                    w.device.clear();
                    let _ = w.plan(|ns, plan| {
                        let _ = act(ns, plan, only);
                        // Nothing of it stays.
                        Err::<(), _>(NameError::NotFound)
                    });
                });
                homes.extend(device.reads);
            }
            homes.sort_unstable();
            homes.dedup();
            // The header is not read again, and the ring belongs to the recovery.
            homes.retain(|h| *h >= ctx.group.start());
            for home in homes {
                for how in 0..HARMS {
                    let bad = store(&image, &[(home, harm(&peek(&image, home), how))]);
                    let run = Run {
                        image: &bad,
                        ctx: &ctx,
                        order,
                        acts: &acts,
                        fail: None,
                    };
                    page.run(&format!("{},{home},{how}", scene.what), &run);
                }
            }
            book.page(&format!("{},damaged,{n}", scene.what), &page);
        }
    }
    book.close(include_str!("before/damage.txt"), "damage.txt");
}

/// The tallest paths: splits of every block, the refusal of a ninth level, and collapses.
#[test]
fn deep_operations_do_what_they_did_before() {
    let (mut book, mut rests) = (Book::default(), Book::default());
    let order = CONFIGURATIONS[1].2;
    for level in 0..8 {
        let (image, ctx, next) = full_paths(level);
        let (mut page, mut rest) = (Page::default(), Restarts::default());
        let first = |n: u64| Op::Link(n, 1, next.clone());
        for acts in [
            vec![Act::Name(Op::Create(1, next.clone()))],
            vec![Act::Name(Op::Mkdir(1, next.clone()))],
            vec![Act::Name(first(2))],
            vec![Act::Unnamed, Act::Name(first(3))],
            vec![Act::Attributes(2), Act::Look(1, next.clone())],
        ] {
            let mut run = Run {
                image: &image,
                ctx: &ctx,
                order,
                acts: &acts,
                fail: None,
            };
            let reads = rest.run(&mut page, "deep", &run);
            for n in 0..reads {
                run.fail = Some(n);
                rest.run(&mut page, "deep", &run);
            }
        }
        let what = format!("full paths,level={level}");
        book.page(&what, &page);
        rest.line(&mut rests, &what);
    }
    for level in 1..=7 {
        let (image, ctx, names) = two_chains(level);
        let (mut page, mut rest) = (Page::default(), Restarts::default());
        let [low, high] = names;
        for acts in [
            vec![Act::Name(Op::Unlink(1, high.clone()))],
            vec![Act::Name(Op::Unlink(1, low.clone()))],
            vec![Act::Open(Op::Unlink(1, high.clone()), vec![3])],
            vec![Act::Name(Op::Rename(1, low.clone(), 1, high.clone(), true))],
            vec![Act::Name(Op::Rename(1, high.clone(), 1, b("new"), true))],
        ] {
            let mut run = Run {
                image: &image,
                ctx: &ctx,
                order,
                acts: &acts,
                fail: None,
            };
            let reads = rest.run(&mut page, "tall", &run);
            for n in 0..reads {
                run.fail = Some(n);
                rest.run(&mut page, "tall", &run);
            }
        }
        let what = format!("collapse,level={level}");
        book.page(&what, &page);
        rest.line(&mut rests, &what);
    }
    book.close(include_str!("before/deep.txt"), "deep.txt");
    rests.close(
        include_str!("before/deep_recovery.txt"),
        "deep_recovery.txt",
    );
}
