// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The third probe (AFS-KCORE1d): operations in pages that the host has already. `run.py
//! --supplied` builds it in the place of `probe.rs`. The core before KCORE1d has no such
//! interface, so this source does not compile with it. The entries of `namespace.rs` compare
//! the two cores.
//!
//! `p_notes`, `p_work` and `p_space` are the setup alone. Every other entry is a whole call of
//! a host: it makes the `Work` or `FileSpace` and the `Namespace` or `Files` in its own frame,
//! where they stay until the operation is over. The pages, the notes, the plan and all
//! results that are large belong to the caller of the entry.
#![no_std]
#![allow(missing_docs, unreachable_pub)]
#![forbid(unsafe_code)]
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        alloc::*,
        attributes::AttributeUpdate,
        files::{FileNotes, FileSpace, Files},
        inode::{InodeRecord, Timestamp},
        journal::{storage::Pages, writer::*},
        mutate::{Notes, Work},
        names::{self, InodeId, NamedInode},
        namespace::*,
        opens::Unnamed,
        query::FileData,
    },
};
use core::mem::MaybeUninit;

pub trait Io {
    fn read(&mut self, b: u64, p: &mut Block) -> i32;
    fn write(&mut self, b: u64, p: &Block) -> i32;
    fn flush(&mut self) -> i32;
    fn bad(&self) -> bool;
}
pub struct Dev<'a>(&'a mut dyn Io);
fn r(e: i32) -> Result<(), i32> {
    if e == 0 { Ok(()) } else { Err(e) }
}
impl ReadBlocks for Dev<'_> {
    type Error = i32;
    fn requires_reopen(&self) -> bool {
        self.0.bad()
    }
    fn capacity(&mut self) -> Result<u64, i32> {
        Ok(1 << 30)
    }
    fn read(&mut self, b: u64, p: &mut Block) -> Result<(), i32> {
        r(self.0.read(b, p))
    }
}
impl BlockDevice for Dev<'_> {
    fn write(&mut self, b: u64, p: &Block) -> Result<(), i32> {
        r(self.0.write(b, p))
    }
    fn flush(&mut self) -> Result<(), i32> {
        r(self.0.flush())
    }
}

type P<'p> = Plan<'p, dyn Pages>;

/// What a host keeps for one group and gives to each call.
pub struct Host<'h, 'a, 's, 'l, 'd> {
    device: &'h mut Dev<'d>,
    writer: &'h GroupWriter<'a, 's, dyn Pages + 's>,
    ledger: &'h mut Allocator<'l>,
    is_open: &'h dyn Fn(u64) -> bool,
    pages: &'h mut [Block],
    notes: &'h mut Notes,
    file_notes: &'h mut FileNotes,
}

/// The notes of both kinds, made where the host has room for them.
#[inline(never)]
pub fn p_notes(names: &mut MaybeUninit<Notes>, files: &mut MaybeUninit<FileNotes>) {
    names.write(Notes::new());
    files.write(FileNotes::new());
}

#[inline(never)]
pub fn p_work<'w>(
    pages: &'w mut [Block],
    notes: &'w mut Notes,
    out: &mut Option<Work<'w>>,
) -> bool {
    *out = Work::new(pages, notes).ok();
    out.is_some()
}

#[inline(never)]
pub fn p_space<'w>(
    pages: &'w mut [Block],
    notes: &'w mut FileNotes,
    out: &mut Option<FileSpace<'w>>,
) -> bool {
    *out = FileSpace::new(pages, notes).ok();
    out.is_some()
}

/// A `Work` over the pages of the host and the `Namespace` that uses it, both in the frame of
/// the entry.
macro_rules! names {
    ($host:ident, $ns:ident, $call:expr) => {{
        let Ok(mut work) = Work::new($host.pages, $host.notes) else {
            return false;
        };
        let mut $ns = Namespace {
            device: &mut *$host.device,
            writer: $host.writer,
            ledger: &mut *$host.ledger,
            work: &mut work,
            is_open: $host.is_open,
            counts: Default::default(),
        };
        $call
    }};
}

/// A name in the plan's view.
pub fn p_name(
    h: &mut Host<'_, '_, '_, '_, '_>,
    p: &P<'_>,
    dir: u64,
    name: &[u8],
    out: &mut Option<NamedInode>,
) -> bool {
    let Ok(mut work) = Work::new(h.pages, h.notes) else {
        return false;
    };
    let Ok(mut view) = p.view(h.device, h.writer) else {
        return false;
    };
    match names::lookup_name(&mut view, dir, name, &mut work) {
        Ok(found) => {
            *out = found;
            true
        }
        Err(_) => false,
    }
}

/// A file or a directory: which one is not known to the compiler.
pub fn p_create(
    h: &mut Host<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    (dir, n, new): (InodeId, &[u8], NewInode),
    (at, t): (&Attributes, Timestamp),
    out: &mut InodeRecord,
) -> bool {
    names!(h, ns, {
        let made = ns.create(p, dir, n, new, at, t);
        made.map(|r| *out = r).is_ok()
    })
}

pub fn p_link(
    h: &mut Host<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    (file, dir, n): (InodeId, InodeId, &[u8]),
    t: Timestamp,
    out: &mut InodeRecord,
) -> bool {
    names!(h, ns, ns.link(p, file, dir, n, t).map(|r| *out = r).is_ok())
}

pub fn p_unlink(
    h: &mut Host<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    (dir, n): (InodeId, &[u8]),
    t: Timestamp,
) -> bool {
    names!(h, ns, ns.unlink(p, dir, n, t).is_ok())
}

pub fn p_rmdir(
    h: &mut Host<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    (dir, n): (InodeId, &[u8]),
    t: Timestamp,
) -> bool {
    names!(h, ns, ns.rmdir(p, dir, n, t).is_ok())
}

/// With and without a victim, which can be in use.
pub fn p_rename(
    h: &mut Host<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    from: (InodeId, &[u8]),
    to: (InodeId, &[u8]),
    replace: bool,
    t: Timestamp,
) -> bool {
    names!(
        h,
        ns,
        ns.rename(p, from.0, from.1, to.0, to.1, replace, t).is_ok()
    )
}

pub fn p_unnamed(
    h: &mut Host<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    (at, t): (&Attributes, Timestamp),
    out: &mut Option<Unnamed>,
) -> bool {
    names!(
        h,
        ns,
        ns.create_unnamed(p, at, t).map(|u| *out = Some(u)).is_ok()
    )
}

pub fn p_attributes(
    h: &mut Host<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    id: InodeId,
    (update, t): (&AttributeUpdate, Timestamp),
    out: &mut InodeRecord,
) -> bool {
    names!(h, ns, {
        let told = ns.set_attributes(p, id, update, t);
        told.map(|r| *out = r).is_ok()
    })
}

/// Short and long, in a `FileSpace`. The one operation on files that is part of KCORE1d.
pub fn p_symlink(
    h: &mut Host<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    data: &mut FileData<'_, dyn Pages>,
    (dir, n, target): (InodeId, &[u8], &[u8]),
    (at, t, order): (&Attributes, Timestamp, CommitOrder),
    out: &mut InodeRecord,
) -> bool {
    let Ok(mut space) = FileSpace::new(h.pages, h.file_notes) else {
        return false;
    };
    let mut files = Files {
        device: &mut *h.device,
        writer: h.writer,
        ledger: &mut *h.ledger,
        work: &mut space,
        data,
        order,
        counts: Default::default(),
    };
    let made = files.symlink(p, dir, n, target, at, t);
    made.map(|r| *out = r).is_ok()
}
