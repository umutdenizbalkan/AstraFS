// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Operations on names in pages that the host supplies (AFS-KCORE1d). One such memory, dirty
//! at the start and never cleaned, has to give what a new `Workspace` for each call gives:
//! the same result, addresses read, counts, plan, writes and state.

use crate::{
    before::{Act, CONFIGURATIONS, Tape, Told, ready, scenes},
    deep::{full_paths, two_chains},
    desk::Sheets,
    rig::Heap,
    stack,
    world::{Done, Op, PURPOSES, World, at, attributes, on, open, recovered},
};
use astrafs_core::{
    Block, ReadBlocks,
    format2::{
        Context,
        alloc::{Need, Plan},
        attributes::AttributeUpdate,
        files::{FileNotes, FileWork},
        journal::{storage::Resource, writer::CommitOrder},
        mutate::{Memory, Notes, WORK_PAGES, Work, Workspace},
        names::{InodeId, NameError, lookup_name},
        namespace::{Namespace, NewInode, Renamed},
    },
};
use astrafs_simulator::{Image, Simulator};
use std::fmt::Write;

/// Pages of a host with their notes.
struct Host {
    pages: Vec<Block>,
    notes: Notes,
}

impl Host {
    fn dirty() -> Self {
        Self {
            pages: vec![[0xa5; 4096]; WORK_PAGES],
            notes: Notes::new(),
        }
    }
    fn work(&mut self) -> Work<'_> {
        Work::new(&mut self.pages, &mut self.notes).unwrap()
    }
}

/// [`crate::before::act`] in any memory.
fn act<D: ReadBlocks, W: Memory>(
    ns: &mut Namespace<'_, '_, '_, '_, D, Heap, W>,
    plan: &mut Plan<'_, Heap>,
    act: &Act,
) -> Result<Told, NameError<D::Error>> {
    let id = |number| InodeId { group: 1, number };
    let (attributes, now) = (attributes(7), at(7));
    let op = match act {
        Act::Name(op) => op,
        Act::Open(op, open) => {
            let is_open = |n: u64| open.contains(&n);
            let mut busy = Namespace {
                device: &mut *ns.device,
                writer: ns.writer,
                ledger: &mut *ns.ledger,
                work: &mut *ns.work,
                is_open: &is_open,
                counts: ns.counts,
            };
            let result = self::act(&mut busy, plan, &Act::Name(op.clone()));
            ns.counts = busy.counts;
            return result;
        }
        Act::Unnamed => return ns.create_unnamed(plan, &attributes, now).map(Told::Unnamed),
        Act::Attributes(number) => {
            let update = AttributeUpdate {
                permissions: Some(0o7),
                mtime: Some(at(1)),
                ..Default::default()
            };
            let record = ns.set_attributes(plan, id(*number), &update, now);
            return record.map(Told::Record);
        }
        Act::Look(dir, name) => {
            let mut view = plan.view(ns.device, ns.writer)?;
            let found = lookup_name(&mut view, *dir, name, ns.work);
            ns.counts = view.counts;
            return found.map(Told::Name);
        }
    };
    let mut create = |dir: &u64, name: &[u8], new| {
        let made = ns.create(plan, id(*dir), name, new, &attributes, now);
        made.map(|record| Done::New(record.number))
    };
    let done = match op {
        Op::Create(dir, name) => create(dir, name, NewInode::File),
        Op::Mkdir(dir, name) => create(dir, name, NewInode::Directory),
        Op::Link(file, dir, name) => ns
            .link(plan, id(*file), id(*dir), name, now)
            .map(|_| Done::Changed),
        Op::Unlink(dir, name) => ns.unlink(plan, id(*dir), name, now).map(|()| Done::Changed),
        Op::Rmdir(dir, name) => ns.rmdir(plan, id(*dir), name, now).map(|()| Done::Changed),
        Op::Rename(from, old, to, new, replace) => ns
            .rename(plan, id(*from), old, id(*to), new, *replace, now)
            .map(|done| match done {
                Renamed::Moved => Done::Changed,
                Renamed::Unchanged => Done::Unchanged,
            }),
    };
    done.map(Told::Done)
}

/// Do `call` in a world, and write down all that can be seen of it.
fn seen<W: Memory>(
    w: &mut World<'_, '_, '_, Tape>,
    plan: &mut Plan<'_, Heap>,
    work: &mut W,
    call: &Act,
    text: &mut String,
) -> bool {
    let (writer, before) = (&*w.writer, w.ledger.stats);
    w.device.reads.clear();
    let mut ns = Namespace {
        device: &mut *w.device,
        writer,
        ledger: &mut *w.ledger,
        work,
        is_open: &|_| false,
        counts: Default::default(),
    };
    let result = act(&mut ns, plan, call);
    let counts = ns.counts;
    let drawn = PURPOSES.map(|p| (plan.drawn(p), w.ledger.promised(p)));
    let (stats, stopped) = (w.ledger.stats, writer.is_stopped());
    writeln!(
        text,
        "{call:?} {result:?} {:?} {counts:?} {before:?} {stats:?} {drawn:?} {} {:?} {:?} {stopped}",
        w.device.reads,
        plan.images(),
        plan.released(),
        plan.anchor(),
    )
    .unwrap();
    result.is_ok()
}

/// One plan with these calls. Read `fail` of the last one fails, and it comes again. Then the
/// commit, if there can be one. `None` uses a new `Workspace` for each call. Also returns the
/// reads of the last call.
fn told(
    (image, ctx, order): (&Image, &Context, CommitOrder),
    acts: &[Act],
    fail: Option<usize>,
    mut host: Option<&mut Host>,
) -> (String, usize) {
    let mut device = Tape::new(image);
    let (mut text, mut last) = (String::new(), 0);
    open(&mut device, ctx, order, |w| {
        let mut sheets = Sheets::new(250, 128);
        let begun = w
            .ledger
            .begin(w.device, w.writer, sheets.storage(), &Need::default());
        let mut plan = begun.unwrap();
        let mut calls: Vec<_> = acts.iter().map(|a| (a, None)).collect();
        if let (Some(_), Some(again)) = (fail, acts.last()) {
            calls.last_mut().unwrap().1 = fail;
            calls.push((again, None));
        }
        let mut done = true;
        for (call, fail) in calls {
            w.device.fail = fail;
            done = match &mut host {
                Some(host) => seen(w, &mut plan, &mut host.work(), call, &mut text),
                None => seen(
                    w,
                    &mut plan,
                    &mut *Box::<Workspace>::default(),
                    call,
                    &mut text,
                ),
            };
            last = w.device.reads.len();
            w.device.fail = None;
        }
        if done && plan.images() != 0 {
            let done = w.ledger.commit(w.device, w.writer, &mut plan, &[], w.order);
            writeln!(text, "{done:?}").unwrap();
        }
        w.ledger.abort(plan);
        if !w.writer.is_stopped() {
            w.checkpoint();
        }
    });
    writeln!(text, "{:x?}", device.writes).unwrap();
    let (state, _) = recovered(&device.sim.into_durable(), ctx);
    writeln!(text, "{state:?}").unwrap();
    (text, last)
}

/// The same in `host` as in new memory, as it is and with failed reads.
fn agree(what: &str, at: (&Image, &Context, CommitOrder), acts: &[Act], host: &mut Host) -> u64 {
    let (mut fail, mut runs) = (None, 0);
    let all = told(at, acts, None, None).1;
    loop {
        let (new, reads) = told(at, acts, fail, None);
        let (used, _) = told(at, acts, fail, Some(host));
        assert!(new == used, "{what}, fail {fail:?}\n{new}\n{used}");
        runs += 1;
        // The last reads are the interesting ones: the paths are full then.
        let next = fail.map_or(0, |n: usize| n + 1 + reads / 8);
        if next >= all {
            return runs;
        }
        fail = Some(next);
    }
}

/// Every scene, and paths of all heights in an order that puts short ones after long ones.
#[test]
fn one_memory_serves_all_operations() {
    let mut host = Host::dirty();
    let mut runs = 0;
    for (what, integrity, order) in CONFIGURATIONS {
        for scene in scenes() {
            let (image, ctx) = ready(&scene, integrity, order);
            let what = format!("{}, {what}", scene.what);
            runs += agree(&what, (&image, &ctx, order), &scene.acts, &mut host);
        }
    }
    let order = CONFIGURATIONS[1].2;
    for level in [7, 1, 6, 2, 5, 3, 4] {
        let (image, ctx, next) = full_paths(level);
        let acts = [
            Act::Attributes(2),
            Act::Name(Op::Create(1, next.clone())),
            Act::Look(1, next),
        ];
        let what = format!("full paths, {level}");
        runs += agree(&what, (&image, &ctx, order), &acts, &mut host);
        let (image, ctx, [low, high]) = two_chains(level);
        for act in [
            Act::Name(Op::Unlink(1, high.clone())),
            Act::Name(Op::Rename(1, low, 1, high, true)),
        ] {
            let what = format!("two chains, {level}, {act:?}");
            runs += agree(&what, (&image, &ctx, order), &[act], &mut host);
        }
    }
    println!("RUNS,{runs}");
}

/// Two workers at a time, each with its own group and memory.
#[test]
fn two_memories_are_independent() {
    let work = |odd: usize| {
        let (_, integrity, order) = CONFIGURATIONS[1];
        let mut host = Host::dirty();
        for scene in scenes().into_iter().skip(odd).step_by(2) {
            let (image, ctx) = ready(&scene, integrity, order);
            agree(&scene.what, (&image, &ctx, order), &scene.acts, &mut host);
        }
    };
    std::thread::scope(|s| {
        s.spawn(|| work(0));
        s.spawn(|| work(1));
    });
}

/// Look names up from pins, then from homes, then after a restart, in the pages that the
/// changes before them have used.
#[test]
fn pins_homes_and_a_restart_in_one_memory() {
    let (_, integrity, order) = CONFIGURATIONS[1];
    let mut host = Host::dirty();
    let (image, ctx) = crate::desk::volume(2 + 515 + 300, integrity);
    let n = |i: u64| crate::world::name(i, 200);
    let look = |w: &mut World<'_, '_, '_, Simulator>, host: &mut Host| {
        let mut seen = Vec::new();
        for i in 0..70 {
            let new = lookup_name(&mut w.view(), 1, &n(i), &mut *Box::<Workspace>::default());
            let used = lookup_name(&mut w.view(), 1, &n(i), &mut host.work());
            assert_eq!(new, used, "{i}");
            assert_eq!(used.as_ref().unwrap().is_some(), i % 3 != 0, "{i}");
            seen.push(format!("{used:?}"));
        }
        let mut view = w.view();
        lookup_name(&mut view, 1, &n(1), &mut host.work()).unwrap();
        (seen, view.counts.pin_hits, view.counts.reads)
    };
    let ((pins, homes), image) = on(&image, &ctx, order, |w| {
        for i in 0..70 {
            let call = Act::Name(Op::Create(1, n(i)));
            change(w, &mut host, &call);
        }
        for i in (0..70).step_by(3) {
            change(w, &mut host, &Act::Name(Op::Unlink(1, n(i))));
        }
        let pins = look(w, &mut host);
        w.checkpoint();
        (pins, look(w, &mut host))
    });
    let (restart, _) = on(&image, &ctx, order, |w| look(w, &mut host));
    assert!(pins.1 != 0 && pins.2 == 0, "{pins:?}");
    for from_homes in [homes, restart] {
        assert!(from_homes.1 == 0 && from_homes.2 != 0, "{from_homes:?}");
        assert_eq!(pins.0, from_homes.0);
    }
}

/// A plan and a commit of its own for `call`.
fn change(w: &mut World<'_, '_, '_, Simulator>, host: &mut Host, call: &Act) {
    if w.writer.checkpoint_due().is_some() {
        w.checkpoint();
    }
    let storage = w.sheets.storage();
    let mut plan = w
        .ledger
        .begin(w.device, w.writer, storage, &Need::default())
        .unwrap();
    let mut ns = Namespace {
        device: &mut *w.device,
        writer: &*w.writer,
        ledger: &mut *w.ledger,
        work: &mut host.work(),
        is_open: &|_| false,
        counts: Default::default(),
    };
    act(&mut ns, &mut plan, call).unwrap();
    w.ledger
        .commit(w.device, w.writer, &mut plan, &[], w.order)
        .unwrap();
    w.ledger.abort(plan);
}

/// Too few pages are refused before there is an operation, and the pages stay as they are.
#[test]
fn too_few_pages_are_refused() {
    let (mut pages, mut notes) = (vec![[0xa5; 4096]; WORK_PAGES], Notes::new());
    for few in [0, 1, WORK_PAGES - 1] {
        let error = Work::new(&mut pages[..few], &mut notes).unwrap_err();
        assert_eq!(error.resource, Resource::Pages);
        assert_eq!((error.limit, error.needed), (few as u64, WORK_PAGES as u64));
    }
    assert!(pages.iter().flatten().all(|b| *b == 0xa5));
    assert!(Work::new(&mut pages, &mut notes).is_ok());
}

/// A host makes each kind of working memory on the heap without its pages on the stack.
#[test]
fn stack_use_of_new_memory() {
    let used = stack::measure("memory::new_memory_child");
    if !cfg!(debug_assertions) {
        stack::assert_within(used, 340);
    }
}

#[test]
fn new_memory_child() {
    if stack::is_child() {
        stack::on_thread(|| {
            std::hint::black_box(Box::<Workspace>::default());
            std::hint::black_box(Box::<FileWork>::default());
            std::hint::black_box(Box::<Notes>::default());
            std::hint::black_box(Box::<FileNotes>::default());
        });
    }
}
