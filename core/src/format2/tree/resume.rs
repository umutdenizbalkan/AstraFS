// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! An exact lookup that returns to its host for every device read (AFS-KCORE1a).
//!
//! [`PendingLookup`] visits the same blocks as [`lookup`](super::lookup) and uses the
//! same code to check them and to choose the next one. It never touches a device. When
//! it needs a home, it hands out a [`Request`] and returns. The host keeps the lookup
//! wherever it likes, reads the block when it likes, and goes on with a [`Completion`].
//! No borrow, no lock and no stack frame of the core lives in between.
//!
//! | State | Who has the page | What the host can do |
//! | --- | --- | --- |
//! | new | the host | [`start`](PendingLookup::start), which takes the page |
//! | waiting | the request, then its completion | [`resume`](PendingLookup::resume), [`cancel`](PendingLookup::cancel), or drop the lookup |
//! | finished | the result or, after a cancellation, still the request | read the result, take the page back |
//!
//! The page is a value of the host's type `B` that moves from one owner to the next. So
//! nobody can use it for something else while a backend still has the request, and a
//! late completion gives it back without a result.
//!
//! A request carries a ticket that no other request of this program has. A completion of
//! another lookup, of an earlier request or of one that was completed before cannot match,
//! even for the same block. It comes back unused.
//!
//! The lookup belongs to one committed state: to one writer, by its instance and not by
//! what its blocks say, and to one newest sequence. It looks at both before it reads a
//! returned byte. After a commit or a new recovery it ends as [`TreeError::Stale`],
//! and the new group is not blamed for anything. A checkpoint changes neither, and
//! needs no new lookup: it only writes the homes that had a pin, and the summaries. A home
//! that was requested had no pin, so its bytes are the same before and after.
//!
//! # What the compiler excludes
//!
//! A completion is used once:
//!
//! ```compile_fail,E0382
//! # use astrafs_core::{Block, format2::tree::{Inodes, resume::*}};
//! fn twice(op: &mut PendingLookup<Inodes>, now: Now<'_>, done: Completion<Box<Block>, ()>) {
//!     let _ = op.resume(now, done);
//!     let _ = op.resume(now, done);
//! }
//! ```
//!
//! The page is not there for anyone else while a request has it, and the request is gone
//! once it is complete:
//!
//! ```compile_fail,E0499
//! # use astrafs_core::{Block, format2::tree::resume::*};
//! fn reuse<'p>(page: &'p mut Block, start: impl Fn(&'p mut Block) -> Request<&'p mut Block>) {
//!     let request = start(page);
//!     page.fill(0);
//!     let _: Completion<_, ()> = request.filled(1, 4096);
//! }
//! ```
//!
//! ```compile_fail,E0382
//! # use astrafs_core::{Block, format2::tree::resume::*};
//! fn late(mut request: Request<Box<Block>>) {
//!     let _: Completion<_, ()> = request.filled(1, 4096);
//!     request.page_mut().fill(0);
//! }
//! ```
//!
//! The present is not kept across a read by a host with exclusive access to its device:
//!
//! ```compile_fail,E0502
//! # use astrafs_core::{Block, ReadBlocks, format2::{journal::{storage::Pages, writer::*}, tree::resume::*}};
//! fn kept<D: ReadBlocks, P: Pages>(device: &mut D, writer: &GroupWriter<P>, page: &mut Block) {
//!     let now = Now::new(&*device, writer);
//!     let _ = device.read(1, page);
//!     let _ = now;
//! }
//! ```
//!
//! A waiting lookup has no copy, and its base can change while it waits:
//!
//! ```compile_fail,E0308
//! # use astrafs_core::format2::tree::{Inodes, resume::PendingLookup};
//! fn copy(op: &PendingLookup<Inodes>) -> PendingLookup<Inodes> {
//!     op.clone()
//! }
//! ```
//!
//! ```
//! # use astrafs_core::{BlockDevice, format2::{journal::{storage::Pages, writer::*}, tree::*}};
//! # use astrafs_core::format2::{tree::resume::*, view::View};
//! fn between<D: BlockDevice, P: Pages>(device: &mut D, writer: &mut GroupWriter<P>, root: &Root<Inodes>) {
//!     let op = PendingLookup::new(&View::new(device, writer), root, 1);
//!     let _ = writer.checkpoint(device, Clean::Never);
//!     drop(op);
//! }
//! ```

use super::{
    BlockClaim, Context, Envelope, Generation, MAX_HEIGHT, Owner, Root, Step, Trail, Tree,
    TreeError, Turn, View, ViewError, ViewStamp,
};
use crate::{
    BLOCK_SIZE, Block, ReadBlocks,
    format2::view::{Committed, Counts, Stamp, copy_pinned, unique},
};
use core::{borrow::BorrowMut, fmt};

/// The one question that a lookup has for a device.
trait Health {
    fn failed(&self) -> bool;
}

impl<D: ReadBlocks> Health for D {
    fn failed(&self) -> bool {
        self.requires_reopen()
    }
}

/// Where a lookup looks at the present each time it runs. It borrows the base and the
/// device and remembers nothing about them. So a host that keeps one hears of a failure of
/// a shared device as well, and one with exclusive access has to drop it before it reads.
#[derive(Clone, Copy)]
pub struct Now<'b> {
    base: &'b dyn Committed,
    device: &'b dyn Health,
}

impl<'b> Now<'b> {
    /// `device` is the one that the host reads `base` from. A lookup only asks
    /// [`requires_reopen`](ReadBlocks::requires_reopen): when a completion arrives, and
    /// before each block that it takes from a pin or requests.
    pub fn new<D: ReadBlocks>(device: &'b D, base: &'b dyn Committed) -> Self {
        Self { base, device }
    }

    /// Whether the group can still be read, now.
    fn stopped(&self) -> bool {
        self.base.stopped() || self.device.failed()
    }
}

/// One request of one lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ticket {
    lookup: u64,
    request: u32,
}

/// One home to read into the page. Belongs to the backend until it completes.
#[derive(Debug)]
#[must_use = "the lookup waits for it"]
pub struct Request<B> {
    ticket: Ticket,
    block: u64,
    page: B,
}

impl<B> Request<B> {
    pub const fn block(&self) -> u64 {
        self.block
    }
    pub fn page_mut(&mut self) -> &mut B {
        &mut self.page
    }
    /// The backend says that it has put `bytes` bytes of `block` into the page. Both are
    /// what it did, not what it was asked for.
    pub fn filled<E>(self, block: u64, bytes: usize) -> Completion<B, E> {
        self.complete(Ok((block, bytes)))
    }
    pub fn failed<E>(self, error: E) -> Completion<B, E> {
        self.complete(Err(error))
    }
    fn complete<E>(self, result: Result<(u64, usize), E>) -> Completion<B, E> {
        Completion {
            ticket: self.ticket,
            result,
            page: self.page,
        }
    }
    /// For a request that never went to a device. Its lookup still waits.
    pub fn into_page(self) -> B {
        self.page
    }
}

/// The end of a request. It can be used once, by the lookup that made the request.
#[derive(Debug)]
#[must_use = "it has the page"]
pub struct Completion<B, E> {
    ticket: Ticket,
    result: Result<(u64, usize), E>,
    page: B,
}

impl<B, E> Completion<B, E> {
    /// For a completion that nobody waits for any more.
    pub fn into_page(self) -> B {
        self.page
    }
}

/// Why a lookup has ended without an answer. Only [`ViewError::Structure`] says something
/// about the group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingError<E> {
    /// The same errors as those of [`lookup`](super::lookup), and [`TreeError::Stale`]:
    /// the state that the lookup belongs to is not the present one. Start again from the
    /// current root.
    Tree(TreeError<E>),
    /// The backend did not fill the page with the block that was asked for. Its bytes
    /// were not looked at.
    Completion {
        expected: u64,
        block: u64,
        bytes: usize,
    },
}

/// Where a lookup stands after it has run.
#[must_use = "it has the page"]
pub enum Progress<'l, K: Tree, B> {
    /// Read this block and [`resume`](PendingLookup::resume).
    Read(Request<B>),
    Done(Found<'l, K, B>),
}

/// The end of a lookup by an error, with the page.
#[derive(Debug)]
pub struct Failed<B, E> {
    pub error: PendingError<E>,
    pub page: B,
}

/// What came of one run of a lookup.
pub type Ran<'l, K, B, E> = Result<Progress<'l, K, B>, Failed<B, E>>;

/// The answer, with the page that its item borrows from.
pub struct Found<'l, K: Tree, B> {
    lookup: &'l PendingLookup<K>,
    /// The last block of the path and the index of the item in it.
    item: Option<(Envelope, usize)>,
    page: B,
}

impl<K: Tree, B: BorrowMut<Block>> Found<'_, K, B> {
    pub fn item(&self) -> Option<K::Item<'_>> {
        let (envelope, index) = self.item.as_ref()?;
        K::item(self.page.borrow(), envelope, *index, &self.lookup.context)
    }
    /// See [`Lookup::path`](super::Lookup::path).
    pub fn path(&self) -> impl Iterator<Item = BlockClaim> + '_ {
        self.lookup.path()
    }
    pub fn into_page(self) -> B {
        self.page
    }
}

/// What a [`BlockClaim`] has that does not follow from the lookup and the depth.
#[derive(Clone, Copy)]
struct Mark {
    address: u64,
    generation: u64,
    key: u64,
    count: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    New,
    Waiting(Ticket),
    Finished,
}

/// An exact lookup between two of its steps. It has no page and no borrow. It is no
/// `Clone`, because two copies would accept the same completion.
pub struct PendingLookup<K> {
    context: Context,
    stamp: Stamp,
    instance: u64,
    root: Root<K>,
    key: u64,
    /// The block to visit next, or the one that the request asks for.
    step: Step,
    marks: [Mark; MAX_HEIGHT],
    depth: usize,
    /// The ticket of the next request. The lookup gets its number with the first one.
    next: Ticket,
    state: State,
    /// As a [`View`] counts them. A request counts as a read when it is handed out.
    pub counts: Counts,
}

impl<K> fmt::Debug for PendingLookup<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingLookup")
            .field("stamp", &self.stamp)
            .field("key", &self.key)
            .field("depth", &self.depth)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl<K: Tree> PendingLookup<K> {
    /// A lookup of `key` in the committed state that `view` shows. `root` comes from the
    /// same view. Reads nothing. `None` for a view of a running plan and for an
    /// [`Admission`](crate::format2::journal::recover::Admission): both need [`lookup`].
    ///
    /// [`lookup`]: super::lookup
    pub fn new<D: ReadBlocks>(view: &View<'_, D>, root: &Root<K>, key: u64) -> Option<Self> {
        let base = view.settled()?;
        let (stamp, instance) = (Stamp::of(base), base.instance()?);
        Some(Self::at(*base.context(), stamp, instance, root, key))
    }

    /// A lookup in the same state, for a `root` that this one has found: the tree of an
    /// inode. The state can have ended since. Then the new lookup is stale.
    pub fn follow<J: Tree>(&self, root: &Root<J>, key: u64) -> PendingLookup<J> {
        PendingLookup::at(self.context, self.stamp, self.instance, root, key)
    }

    fn at(context: Context, stamp: Stamp, instance: u64, root: &Root<K>, key: u64) -> Self {
        let none = Mark {
            address: 0,
            generation: 0,
            key: 0,
            count: 0,
        };
        Self {
            context,
            stamp,
            instance,
            root: Root {
                moved: root.moved,
                ..Root::new(root.address, root.level, root.owner)
            },
            key,
            step: Step::root(root),
            marks: [none; MAX_HEIGHT],
            depth: 0,
            next: Ticket {
                lookup: 0,
                request: 0,
            },
            state: State::New,
            counts: Counts::default(),
        }
    }

    /// Run until the first read or the end. A lookup starts once. `Err` gives the page
    /// back if it has started before, and changes nothing.
    pub fn start<B: BorrowMut<Block>, E>(
        &mut self,
        now: Now<'_>,
        page: B,
    ) -> Result<Ran<'_, K, B, E>, B> {
        if self.state != State::New {
            return Err(page);
        }
        self.state = State::Finished;
        Ok(self.run(now, page, None))
    }

    /// Go on with the block that the lookup waits for. `Err` gives a completion back that
    /// is not the one: of another lookup, or of a request that this one does not wait for
    /// any more. That changes nothing, and the lookup still waits if it did.
    pub fn resume<B: BorrowMut<Block>, E>(
        &mut self,
        now: Now<'_>,
        completion: Completion<B, E>,
    ) -> Result<Ran<'_, K, B, E>, Completion<B, E>> {
        if self.state != State::Waiting(completion.ticket) {
            return Err(completion);
        }
        self.state = State::Finished;
        let Completion { result, page, .. } = completion;
        Ok(self.run(now, page, Some(result)))
    }

    /// Give up. `true` if a read is outstanding. Its request keeps the page until it
    /// completes, and [`resume`](Self::resume) then gives it back. To drop the lookup does
    /// the same.
    pub fn cancel(&mut self) -> bool {
        let waited = self.is_waiting();
        self.state = State::Finished;
        waited
    }

    /// Whether a request is outstanding.
    pub const fn is_waiting(&self) -> bool {
        matches!(self.state, State::Waiting(_))
    }

    /// The state is final unless a request goes out. `read` is what came of the last one.
    fn run<B: BorrowMut<Block>, E>(
        &mut self,
        now: Now<'_>,
        mut page: B,
        read: Option<Result<(u64, usize), E>>,
    ) -> Ran<'_, K, B, E> {
        match self.walk(now, page.borrow_mut(), read) {
            Ok(Walk::Wait(ticket)) => {
                self.state = State::Waiting(ticket);
                Ok(Progress::Read(Request {
                    ticket,
                    block: self.step.address,
                    page,
                }))
            }
            Ok(Walk::End(item)) => Ok(Progress::Done(Found {
                lookup: self,
                item,
                page,
            })),
            Err(error) => Err(Failed { error, page }),
        }
    }

    fn walk<E>(
        &mut self,
        now: Now<'_>,
        page: &mut Block,
        read: Option<Result<(u64, usize), E>>,
    ) -> Result<Walk, PendingError<E>> {
        let view = |e| PendingError::Tree(TreeError::View(e));
        let expected = self.step.address;
        // A failed read says nothing about the group, whichever group is there now.
        let read = read.transpose().map_err(|error| {
            view(ViewError::Read {
                block: expected,
                error,
            })
        })?;
        // From here on only the group of this lookup can be stopped, and only for its
        // present state.
        let base = now.base;
        if base.instance() != Some(self.instance) {
            return Err(PendingError::Tree(TreeError::Stale));
        }
        if read.is_some() && now.stopped() {
            return Err(view(ViewError::Stopped));
        }
        if Stamp::of(base) != self.stamp {
            return Err(PendingError::Tree(TreeError::Stale));
        }
        let mut arrived = match read {
            None => false,
            Some((block, bytes)) if block == expected && bytes == BLOCK_SIZE => true,
            Some((block, bytes)) => {
                return Err(PendingError::Completion {
                    expected,
                    block,
                    bytes,
                });
            }
        };
        // The level bounds the loop: it drops by one each time.
        while let Some(mark) = self.marks.get_mut(self.depth) {
            let step = self.step;
            if !arrived {
                let inside = step.inside(&self.context);
                inside.map_err(|e| view(ViewError::Structure(e)))?;
                if now.stopped() {
                    return Err(view(ViewError::Stopped));
                }
                if !copy_pinned(base, step.address, page, &mut self.counts) {
                    self.counts.reads += 1;
                    if self.next.request == 0 {
                        self.next.lookup = unique();
                    }
                    self.next.request += 1;
                    return Ok(Walk::Wait(self.next));
                }
            }
            arrived = false;
            self.counts.visits += 1;
            let generation = Generation::AtMost(base.newest());
            let envelope = step
                .judge(&self.root, generation, page, &self.context)
                .map_err(|error| {
                    base.fault();
                    view(ViewError::Structure(error))
                })?;
            *mark = Mark {
                address: envelope.address,
                generation: envelope.generation,
                key: step.trail(&self.root, page, envelope.count).key,
                count: envelope.count,
            };
            self.depth += 1;
            let count = usize::from(envelope.count);
            match step.turn::<K>(self.key, page, count, &mut self.counts.steps) {
                Turn::Down(next) => self.step = next,
                Turn::End(index) => return Ok(Walk::End(index.map(|i| (envelope, i)))),
            }
        }
        Ok(Walk::End(None))
    }

    /// The blocks visited so far, root first.
    fn path(&self) -> impl Iterator<Item = BlockClaim> + '_ {
        let marks = self.marks.iter().take(self.depth);
        marks.zip((0..=self.root.level).rev()).map(|(mark, level)| {
            // The checks have found all of this in the block.
            let (owner, owner_generation) = match self.root.owner {
                Owner::Inode { number, generation } => (number, generation),
                _ => (0, 0),
            };
            BlockClaim {
                stamp: ViewStamp {
                    base: self.stamp,
                    plan: None,
                },
                trail: Trail {
                    root: (self.root.address, self.root.level),
                    moved: self.root.moved,
                    owner: self.root.owner,
                    key: mark.key,
                    staged: false,
                },
                envelope: Envelope {
                    magic: K::MAGIC,
                    address: mark.address,
                    volume_id: self.context.volume_id,
                    group: self.context.group.id(),
                    level,
                    count: mark.count,
                    owner,
                    generation: mark.generation,
                    owner_generation,
                },
            }
        })
    }
}

/// How a walk ends without an error.
enum Walk {
    Wait(Ticket),
    End(Option<(Envelope, usize)>),
}

/// The host stores a lookup and moves it between threads.
const _: () = {
    const fn sent<T: Send + Sync + 'static>() {}
    sent::<PendingLookup<super::Extents>>();
    assert!(size_of::<PendingLookup<super::Extents>>() <= 640);
};
