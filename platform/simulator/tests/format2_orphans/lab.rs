// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! A group with files, a table of open references and a worker. Every step of the
//! worker is compared with the raw blocks before and after it. Nothing here asks
//! the reclaimer what it should have done.

use crate::{
    bench::{Bench, Mode, Tools, id, started, step, survives, with, with_device},
    desk::Sheets,
    graft::{Ext, Shape, graft, stacked},
    model::{BLOCK, FileOp},
    rig::Heap,
    world::{Done, Op, State, apply},
};
use astrafs_core::{
    BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::{Plan, PlanError},
        files::Files,
        journal::storage::Pages,
        names::{InodeId, NameError},
        namespace::Namespace,
        opens::{Handle, OpenInode, Opens},
        query::{FileData, FileError, OpenFile},
        reclaim::{Reclaimed, Reclaimer},
        view::Counts,
    },
};
use astrafs_simulator::{Image, Simulator};
use std::collections::BTreeMap;

/// The places of a normal table.
pub const PLACES: usize = 160;

pub struct Lab<'x, 'b, 'w, 'a, 'l, 'o, D> {
    pub b: &'x mut Bench<'b, 'w, 'a, 'l, D>,
    pub opens: Opens<'o>,
    pub handles: BTreeMap<u64, Vec<Handle>>,
    pub worker: Reclaimer,
    /// Transactions of the worker.
    pub steps: usize,
}

pub fn table(places: usize) -> Vec<OpenInode> {
    (0..places).map(|_| OpenInode::default()).collect()
}

/// Use the files of an image, then lose power.
pub fn lab<R>(
    image: &Image,
    ctx: &Context,
    mode: Mode,
    f: impl FnOnce(&mut Lab<'_, '_, '_, '_, '_, '_, Simulator>) -> R,
) -> (R, Image) {
    lab_with(image, ctx, mode, PLACES, f)
}

pub fn lab_with<R>(
    image: &Image,
    ctx: &Context,
    mode: Mode,
    places: usize,
    f: impl FnOnce(&mut Lab<'_, '_, '_, '_, '_, '_, Simulator>) -> R,
) -> (R, Image) {
    let mut entries = table(places);
    with(image, ctx, mode, |b| {
        let opens = Opens::new(&*b.w.writer, &mut entries);
        f(&mut Lab::new(b, opens))
    })
}

pub fn lab_on<D: BlockDevice, R>(
    device: &mut D,
    ctx: &Context,
    mode: Mode,
    f: impl FnOnce(&mut Lab<'_, '_, '_, '_, '_, '_, D>) -> R,
) -> R
where
    D::Error: core::fmt::Debug + PartialEq,
{
    let mut entries = table(PLACES);
    with_device(device, ctx, mode, |b| {
        let opens = Opens::new(&*b.w.writer, &mut entries);
        f(&mut Lab::new(b, opens))
    })
}

/// A namespace operation that knows which inodes are in use.
pub fn name_with<D: ReadBlocks>(
    files: &mut crate::bench::Tools<'_, '_, '_, '_, D>,
    plan: &mut Plan<'_, Heap>,
    opens: &Opens<'_>,
    op: &Op,
    seconds: i64,
) -> Result<Done, NameError<D::Error>> {
    let is_open = |number| opens.is_open(number);
    apply(&mut names(files, &is_open), plan, op, seconds)
}

pub fn names<'n, 'a, 's, 'l, D, P: Pages + ?Sized, S: Pages + ?Sized>(
    files: &'n mut Files<'_, 'a, 's, 'l, '_, D, P, S>,
    is_open: &'n dyn Fn(u64) -> bool,
) -> Namespace<'n, 'a, 's, 'l, D, P> {
    Namespace {
        device: &mut *files.device,
        writer: files.writer,
        ledger: &mut *files.ledger,
        work: files.work.names(),
        is_open,
        counts: Counts::default(),
    }
}

type Failed<D> = FileError<<D as ReadBlocks>::Error>;

impl<'x, 'b, 'w, 'a, 'l, 'o, D: BlockDevice> Lab<'x, 'b, 'w, 'a, 'l, 'o, D>
where
    D::Error: core::fmt::Debug + PartialEq,
{
    pub fn new(b: &'x mut Bench<'b, 'w, 'a, 'l, D>, opens: Opens<'o>) -> Self {
        Self {
            b,
            opens,
            handles: BTreeMap::new(),
            worker: Reclaimer::new(),
            steps: 0,
        }
    }

    pub fn state(&mut self) -> State {
        self.b.w.state()
    }

    pub fn try_open(&mut self, number: u64) -> Result<(), NameError<D::Error>> {
        let mut page = [0; 4096];
        let mut view = self.b.w.view();
        let id = InodeId {
            group: view.context().group.id(),
            number,
        };
        let handle = self.opens.open(&mut view, id, &mut page)?;
        self.handles.entry(number).or_default().push(handle);
        Ok(())
    }

    pub fn open(&mut self, number: u64) {
        self.try_open(number).unwrap();
        self.b.models.entry(number).or_default();
    }

    /// Returns whether it was the last reference.
    pub fn close(&mut self, number: u64) -> bool {
        let all = self.handles.get_mut(&number).unwrap();
        let last = self.opens.close(all.pop().unwrap());
        assert_eq!(last, all.is_empty());
        if last {
            self.handles.remove(&number);
            self.worker.wake();
            self.forget();
        }
        last
    }

    /// No model for a file that waits for its removal.
    fn forget(&mut self) {
        let in_use = |n| self.handles.contains_key(n);
        if self.b.models.keys().all(in_use) {
            return;
        }
        let state = self.state();
        let handles = &self.handles;
        let known = |n: &u64| state.inodes.get(n).is_some_and(|r| r.links != 0);
        self.b
            .models
            .retain(|n, _| known(n) || handles.contains_key(n));
    }

    pub fn close_all(&mut self) {
        let numbers: Vec<_> = self.handles.keys().copied().collect();
        for number in numbers {
            while !self.close(number) {}
        }
    }

    /// A plan that lives as long as `f` runs, whatever its calls return. Nothing
    /// commits it but [`Self::commit`].
    pub fn alive<R>(&mut self, f: impl FnOnce(&mut Self, &mut Plan<'_, Heap>) -> R) -> R {
        let mut sheets = Sheets::new(250, 64);
        let w = &mut *self.b.w;
        let need = Default::default();
        let mut plan = w
            .ledger
            .begin(w.device, w.writer, sheets.storage(), &need)
            .unwrap();
        let result = f(self, &mut plan);
        self.b.w.ledger.abort(plan);
        self.opens.settle();
        result
    }

    /// One call in the plan of [`Self::alive`], without data of files.
    pub fn call<R>(
        &mut self,
        f: impl FnOnce(&mut Tools<'_, '_, '_, '_, D>, &mut Opens<'_>, &mut Reclaimer) -> R,
    ) -> R {
        let w = &mut *self.b.w;
        let mut files = Files {
            device: &mut *w.device,
            writer: &*w.writer,
            ledger: &mut *w.ledger,
            work: &mut *self.b.work,
            data: &mut FileData::new(&mut self.b.heap, &mut self.b.table),
            order: w.order,
            counts: Counts::default(),
        };
        f(&mut files, &mut self.opens, &mut self.worker)
    }

    pub fn commit(&mut self, plan: &mut Plan<'_, Heap>) -> Result<(), PlanError<D::Error>> {
        let w = &mut *self.b.w;
        let done = w.ledger.commit(w.device, w.writer, plan, &[], w.order);
        done.map(|_| ())
    }

    /// One operation on names in a plan of its own.
    pub fn name(&mut self, op: &Op) -> Result<Done, Failed<D>> {
        self.b.w.clock += 1;
        let clock = self.b.w.clock;
        let opens = &self.opens;
        let done = self
            .b
            .plan(|files, plan, _| Ok(name_with(files, plan, opens, op, clock)?));
        self.opens.settle();
        self.worker.wake();
        self.forget();
        done
    }

    /// The number of a new file, with a model.
    pub fn make(&mut self, name: &str) -> u64 {
        let done = self.name(&Op::Create(1, name.into())).unwrap();
        let Done::New(number) = done else {
            panic!("{done:?}")
        };
        self.b.models.insert(number, Default::default());
        number
    }

    /// One chunk through the last reference of an open file. Checks the blocks.
    pub fn chunk(&mut self, number: u64, op: &FileOp) -> Result<u64, Failed<D>> {
        let before = self.state();
        self.b.w.clock += 1;
        let clock = self.b.w.clock;
        let handle = self.handles[&number].last().unwrap();
        let opens = &mut self.opens;
        let result = self.b.plan(|files, plan, _| {
            let file = opens.file(handle).unwrap();
            Ok((step(files, plan, file, op, clock)?, plan.sequence()))
        });
        self.opens.settle();
        self.worker.wake();
        let (done, sequence) = result?;
        let model = self.b.models.get_mut(&number).unwrap();
        model.apply(op, done, sequence);
        self.b.check_state(&before);
        Ok(done)
    }

    pub fn run(&mut self, number: u64, op: &FileOp) {
        let mut left = op.clone();
        loop {
            let done = self.chunk(number, &left).unwrap();
            if done == left.length() {
                return;
            }
            left = left.after(done);
        }
    }

    /// Several operations in one plan.
    pub fn batch(&mut self, number: u64, ops: &[FileOp]) {
        for ops in ops.chunks(40) {
            let before = self.state();
            let handle = self.handles[&number].last().unwrap();
            let opens = &mut self.opens;
            let sequence = self.b.plan(|files, plan, _| {
                let file = opens.file(handle).unwrap();
                for op in ops {
                    assert_eq!(step(files, plan, file, op, 9)?, op.length());
                }
                Ok(plan.sequence())
            });
            let sequence = sequence.unwrap();
            self.opens.settle();
            let model = self.b.models.get_mut(&number).unwrap();
            ops.iter()
                .for_each(|op| model.apply(op, op.length(), sequence));
            self.b.check_state(&before);
        }
    }

    /// Bytes through reference `which` of an inode.
    pub fn read(
        &mut self,
        number: u64,
        which: usize,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>, Failed<D>> {
        let mut out = vec![0; length];
        let file = &*self.opens.file(&self.handles[&number][which]).unwrap();
        let done = self
            .b
            .look(|files, _| files.read(None::<&Plan<'_, Heap>>, file, offset, &mut out))?;
        out.truncate(done);
        Ok(out)
    }

    /// Hold everything against the models: the raw blocks, all bytes of the open
    /// files, and that nothing else reaches a file without a name.
    pub fn check(&mut self, before: &State) -> State {
        let state = self.b.check_state(before);
        for (number, handles) in &self.handles {
            assert_eq!(
                state.inodes[number].generation,
                handles[0].generation(),
                "inode {number} is in use"
            );
        }
        let files: Vec<_> = self.b.models.keys().copied().collect();
        for number in files {
            let model = self.b.models[&number].clone();
            let linked = state.inodes[&number].links != 0;
            let mut fresh = OpenFile::new(id(number));
            let mut out = [0; 9];
            let stranger = self
                .b
                .look(|files, _| files.read(None::<&Plan<'_, Heap>>, &fresh, 0, &mut out));
            assert_eq!(stranger.is_ok(), linked);
            if !linked {
                let not_found = || FileError::Inode(NameError::NotFound);
                assert_eq!(stranger, Err(not_found()));
                let write = self.b.plan(|files, plan, _| {
                    step(files, plan, &mut fresh, &FileOp::Write(0, vec![1]), 1)
                });
                assert_eq!(write, Err(not_found()));
            }
            if !self.handles.contains_key(&number) {
                continue;
            }
            let mut at: Vec<_> = model.slots.keys().map(|b| b * BLOCK).collect();
            at.extend([0, model.size.saturating_sub(5_000)]);
            at.dedup_by_key(|a| *a / 40_000);
            for offset in at {
                let bytes = self.read(number, 0, offset, 40_000).unwrap();
                assert!(bytes == model.bytes(offset, 40_000), "{number} at {offset}");
            }
        }
        state
    }

    /// One call of the worker in a plan of its own.
    pub fn reclaim(&mut self) -> Result<Reclaimed, Failed<D>> {
        let (opens, worker) = (&mut self.opens, &mut self.worker);
        let result = self
            .b
            .plan(|files, plan, _| files.reclaim(plan, opens, worker));
        self.opens.settle();
        if let Ok(Reclaimed::Removed { inode, .. }) = result {
            self.b.models.remove(&inode);
        }
        self.steps += usize::from(!matches!(
            result,
            Ok(Reclaimed::Idle | Reclaimed::Passed) | Err(_)
        ));
        result
    }

    /// The same, with every rule of a step.
    pub fn checked(&mut self) -> Reclaimed {
        let before = self.state();
        let done = self.reclaim().unwrap();
        let after = self.state();
        moved_on(&before, &after, done);
        assert!(self.b.last.images <= 195);
        self.b.check_state(&before);
        done
    }

    /// Call until there is nothing left to do. Returns the transactions.
    pub fn finish(&mut self) -> usize {
        let steps = self.steps;
        while self.reclaim().unwrap() != Reclaimed::Idle {}
        self.steps - steps
    }

    pub fn finish_checked(&mut self) -> usize {
        let steps = self.steps;
        while self.checked() != Reclaimed::Idle {}
        self.steps - steps
    }
}

/// What a step of the worker may change, from the raw blocks alone.
pub fn moved_on(before: &State, after: &State, done: Reclaimed) {
    assert!(after.used.is_subset(&before.used), "a step takes no block");
    // A directory without a name has no entries, and may go.
    let mut names = before.names.clone();
    names.retain(|n, list| {
        assert!(before.inodes[n].links != 0 || list.is_empty());
        after.inodes.contains_key(n)
    });
    assert_eq!(names, after.names);
    assert_eq!(before.next_inode, after.next_inode);
    let (number, blocks) = match done {
        Reclaimed::Idle | Reclaimed::Passed => {
            assert!(before == after);
            return;
        }
        Reclaimed::Part { inode, blocks }
        | Reclaimed::Truncated { inode, blocks }
        | Reclaimed::Removed { inode, blocks } => (inode, blocks),
    };
    for (n, record) in before.inodes.iter().filter(|(n, _)| **n != number) {
        assert_eq!(Some(record), after.inodes.get(n), "a step for {number}");
        assert!(before.files.get(n) == after.files.get(n));
        assert_eq!(before.orphans.get(n), after.orphans.get(n));
    }
    let old = &before.inodes[&number];
    let (kind, cursor) = before.orphans[&number];
    let trees = |s: &State| s.orphan_blocks.0 + s.inode_blocks as u64;
    let freed = (before.used.len() - after.used.len()) as u64;
    assert_eq!(freed, blocks + trees(before) - trees(after), "{done:?}");
    let Some(new) = after.inodes.get(&number) else {
        assert!(matches!(done, Reclaimed::Removed { .. }));
        assert!(old.links == 0 && kind != 2);
        assert_eq!(blocks, old.blocks);
        assert!(!after.orphans.contains_key(&number));
        return;
    };
    assert_eq!(old.blocks - new.blocks, blocks);
    assert_eq!((old.links, old.times), (new.links, new.times));
    let (was, is) = (&before.files[&number].cells, &after.files[&number].cells);
    assert!(is.iter().all(|(at, cell)| was.get(at) == Some(cell)));
    match done {
        Reclaimed::Truncated { .. } => {
            assert_eq!((kind == 3, old.size), (old.links == 0, new.size));
            let left = (kind == 3).then_some(&(1, 0));
            assert_eq!(after.orphans.get(&number), left);
            assert!(is.keys().all(|at| *at < new.size.div_ceil(BLOCK)));
        }
        _ => {
            assert!(blocks > 0 && is.len() < was.len(), "no progress");
            let (now, next) = after.orphans[&number];
            assert!(new.size == old.size || (new.size == 0 && now == 3));
            assert!(next > cursor || new.size < old.size || kind == 1);
        }
    }
    // What is in the file stays.
    let cut = new.size.div_ceil(BLOCK);
    assert!(was.range(..cut).all(|(at, _)| is.contains_key(at)));
}

/// Recover from the bytes alone and let a new worker finish. Nothing is in use after a
/// restart. `check` sees the group before and after that. Returns the transactions
/// and the image.
pub fn restart_and_finish(image: &Image, ctx: &Context, mode: Mode) -> (State, usize, Image) {
    let ((state, steps), image) = lab(image, ctx, mode, |l| {
        let steps = l.finish_checked();
        let state = l.state();
        assert!(state.orphans.is_empty() && state.orphan_root == (0, 0));
        (state, steps)
    });
    (state.clone(), steps, survives(&image, ctx, &state))
}

pub fn unlink(name: &str) -> Op {
    Op::Unlink(1, name.into())
}

/// `leaves` leaves with `items` blocks each, every second one a hole or unwritten.
pub fn fragments(ctx: &Context, leaves: u64, items: u64) -> Shape {
    let first = ctx.group.data_start() + 60;
    let leaf = |i: u64| {
        let own = (0..items).map(|j| -> Ext {
            let n = i * items + j;
            (
                2 * n,
                first + n * 3 % (leaves * items),
                1,
                !n.is_multiple_of(5),
            )
        });
        Shape::Leaf(2 * i * items, own.collect())
    };
    assert!(!(leaves * items).is_multiple_of(3));
    stacked((0..leaves).map(leaf).collect(), 40)
}

/// A file with [`fragments`], as inode 2.
pub fn fragmented(mode: Mode, leaves: u64, items: u64) -> (Image, Context) {
    let (image, ctx) = started(leaves * (items + 1) + 700, mode, 1);
    let size = 2 * leaves * items * BLOCK;
    let shape = fragments(&ctx, leaves, items);
    let image = graft(&image, &ctx, 2, size, &shape, ctx.group.end() - 1);
    (image, ctx)
}
