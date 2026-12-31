// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The second probe (AFS-KCORE1d): names, walks and the operations on names. `run.py
//! --namespace` builds it in the place of `probe.rs`, which stays as it is. Like that one it
//! is no module, has no binding to the kernel and is never linked or run.
//!
//! Each function is one call of a host on a plan that is open. The plan, the working pages
//! and all results that are large belong to the caller of the function.
#![no_std]
#![allow(missing_docs, unreachable_pub)]
#![forbid(unsafe_code)]
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        alloc::{Buffers as LedgerBuffers, *},
        attributes::AttributeUpdate,
        files::{FileWork, Files},
        inode::{InodeRecord, Timestamp},
        journal::{
            storage::{Buffers as JournalBuffers, Pages},
            writer::*,
        },
        mutate::Workspace,
        names::{self, InodeId, NamedInode},
        namespace::*,
        tree::*,
        view::View,
    },
};
use core::{borrow::Borrow, mem::MaybeUninit};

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

type W<'a, 's> = GroupWriter<'a, 's, dyn Pages + 's>;
type N<'n, 'a, 's, 'l, 'd> = Namespace<'n, 'a, 's, 'l, Dev<'d>, dyn Pages + 's>;
type F<'n, 'a, 's, 'l, 'f, 'd> = Files<'n, 'a, 's, 'l, 'f, Dev<'d>, dyn Pages + 's, dyn Pages>;
type P<'p> = Plan<'p, dyn Pages>;

/// The record of an inode, without the path to it.
pub fn p_inode(
    d: &mut Dev<'_>,
    w: &W<'_, '_>,
    number: u64,
    page: &mut Block,
    out: &mut Option<InodeRecord>,
) -> bool {
    match names::inode(&mut View::new(d, w), number, page) {
        Ok(found) => {
            *out = found;
            true
        }
        Err(_) => false,
    }
}

/// The same lookup for a caller that uses all claims.
pub fn p_claims(
    d: &mut Dev<'_>,
    w: &W<'_, '_>,
    root: &Root<Inodes>,
    key: u64,
    page: &mut Block,
    out: &mut [Option<BlockClaim>; MAX_HEIGHT],
) -> bool {
    match &lookup(&mut View::new(d, w), root, key, page) {
        Ok(found) => {
            for (to, claim) in out.iter_mut().zip(found.path()) {
                // A claim or a reference to one, so that the same source fits both cores.
                *to = Some(*Borrow::<BlockClaim>::borrow(&claim));
            }
            found.item.is_some()
        }
        Err(_) => false,
    }
}

/// The last mapping item at or before a key.
pub fn p_floor(
    d: &mut Dev<'_>,
    w: &W<'_, '_>,
    root: &Root<Extents>,
    key: u64,
    page: &mut Block,
) -> u64 {
    match lookup_floor(&mut View::new(d, w), root, key, page) {
        Ok(found) => found.map_or(0, |i| i.item().physical),
        Err(_) => 1,
    }
}

/// A name in the plan's view, which can ask the committed state about a failed check.
pub fn p_name(
    d: &mut Dev<'_>,
    w: &W<'_, '_>,
    p: &P<'_>,
    dir: u64,
    name: &[u8],
    work: &mut Workspace,
    out: &mut Option<NamedInode>,
) -> bool {
    let Ok(mut view) = p.view(d, w) else {
        return false;
    };
    match names::lookup_name(&mut view, dir, name, work) {
        Ok(found) => {
            *out = found;
            true
        }
        Err(_) => false,
    }
}

pub fn p_list(
    d: &mut Dev<'_>,
    w: &W<'_, '_>,
    dir: u64,
    cookie: u64,
    work: &mut Workspace,
    visit: &mut dyn FnMut(&names::Listed<'_>) -> bool,
) -> Option<u64> {
    names::read_directory(&mut View::new(d, w), dir, cookie, work, visit).unwrap_or(None)
}

pub fn p_file(
    ns: &mut N<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    dir: InodeId,
    n: &[u8],
    at: &Attributes,
    t: Timestamp,
    out: &mut InodeRecord,
) -> bool {
    let made = ns.create(p, dir, n, NewInode::File, at, t);
    made.map(|r| *out = r).is_ok()
}

pub fn p_mkdir(
    ns: &mut N<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    dir: InodeId,
    n: &[u8],
    at: &Attributes,
    t: Timestamp,
    out: &mut InodeRecord,
) -> bool {
    let made = ns.create(p, dir, n, NewInode::Directory, at, t);
    made.map(|r| *out = r).is_ok()
}

pub fn p_link(
    ns: &mut N<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    file: InodeId,
    dir: InodeId,
    n: &[u8],
    t: Timestamp,
    out: &mut InodeRecord,
) -> bool {
    ns.link(p, file, dir, n, t).map(|r| *out = r).is_ok()
}

pub fn p_unlink(
    ns: &mut N<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    dir: InodeId,
    n: &[u8],
    t: Timestamp,
) -> bool {
    ns.unlink(p, dir, n, t).is_ok()
}

pub fn p_rmdir(
    ns: &mut N<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    dir: InodeId,
    n: &[u8],
    t: Timestamp,
) -> bool {
    ns.rmdir(p, dir, n, t).is_ok()
}

/// With and without a victim: `replace` is not known to the compiler.
pub fn p_rename(
    ns: &mut N<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    from: (InodeId, &[u8]),
    to: (InodeId, &[u8]),
    replace: bool,
    t: Timestamp,
) -> bool {
    ns.rename(p, from.0, from.1, to.0, to.1, replace, t).is_ok()
}

pub fn p_unnamed(
    ns: &mut N<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    at: &Attributes,
    t: Timestamp,
    out: &mut Option<astrafs_core::format2::opens::Unnamed>,
) -> bool {
    ns.create_unnamed(p, at, t).map(|u| *out = Some(u)).is_ok()
}

pub fn p_attributes(
    ns: &mut N<'_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    id: InodeId,
    update: &AttributeUpdate,
    t: Timestamp,
    out: &mut InodeRecord,
) -> bool {
    let told = ns.set_attributes(p, id, update, t);
    told.map(|r| *out = r).is_ok()
}

/// Short and long: the length is not known to the compiler.
pub fn p_symlink(
    f: &mut F<'_, '_, '_, '_, '_, '_>,
    p: &mut P<'_>,
    dir: InodeId,
    n: &[u8],
    target: &[u8],
    at: (&Attributes, Timestamp),
    out: &mut InodeRecord,
) -> bool {
    let made = f.symlink(p, dir, n, target, at.0, at.1);
    made.map(|r| *out = r).is_ok()
}

/// A plan for one of the operations above, into the place of the host.
pub fn p_plan<'p>(
    d: &mut Dev<'_>,
    w: &W<'_, '_>,
    ledger: &mut Allocator<'_>,
    storage: PlanStorage<'p, dyn Pages>,
    need: &Need,
    out: &mut Option<P<'p>>,
) -> bool {
    *out = ledger.begin(d, w, storage, need).ok();
    out.is_some()
}

/// The working memory and the buffers of a writer and an allocator, made where the host has
/// room for them. The compiler has to be told that this function shall exist.
#[inline(never)]
pub fn p_memory(
    names: &mut MaybeUninit<Workspace>,
    files: &mut MaybeUninit<FileWork>,
    ledger: &mut MaybeUninit<LedgerBuffers>,
    journal: &mut MaybeUninit<JournalBuffers>,
) {
    names.write(Workspace::default());
    files.write(FileWork::default());
    ledger.write(LedgerBuffers::default());
    journal.write(JournalBuffers::default());
}
