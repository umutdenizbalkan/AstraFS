// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Calls that make the compiler produce code for the generic operations of the core
//! (AFS-KCORE1a). `run.py` builds it with the flags of a kernel tree. It is no module,
//! has no binding to the kernel and is never linked or run.
#![no_std]
#![allow(missing_docs, unreachable_pub)]
#![forbid(unsafe_code)]
use astrafs_core::{
    Block, BlockDevice, ReadBlocks,
    format2::{
        Context,
        alloc::*,
        inode::Timestamp,
        journal::{recover::*, storage::*, writer::*},
        namespace::*,
        tree::{resume::*, *},
        view::View,
    },
};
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
pub fn p_lookup(
    d: &mut Dev<'_>,
    w: &W<'_, '_>,
    root: &Root<Inodes>,
    k: u64,
    page: &mut Block,
) -> u64 {
    match lookup(&mut View::new(d, w), root, k, page) {
        Ok(f) => f.item.map_or(0, |i| i.size),
        Err(_) => 1,
    }
}
pub fn p_start<'p>(
    op: &mut PendingLookup<Inodes>,
    d: &Dev<'_>,
    w: &W<'_, '_>,
    page: &'p mut Block,
    out: &mut Option<resume::Request<&'p mut Block>>,
) -> u64 {
    match op.start::<_, i32>(Now::new(d, w), page) {
        Ok(Ok(Progress::Read(q))) => {
            *out = Some(q);
            0
        }
        Ok(Ok(Progress::Done(f))) => f.item().map_or(1, |i| i.size),
        _ => 2,
    }
}
pub fn p_resume<'p>(
    op: &mut PendingLookup<Inodes>,
    d: &Dev<'_>,
    w: &W<'_, '_>,
    c: Completion<&'p mut Block, i32>,
    out: &mut Option<resume::Request<&'p mut Block>>,
) -> u64 {
    match op.resume(Now::new(d, w), c) {
        Ok(Ok(Progress::Read(q))) => {
            *out = Some(q);
            0
        }
        Ok(Ok(Progress::Done(f))) => f.item().map_or(1, |i| i.size),
        _ => 2,
    }
}
pub fn p_commit(
    d: &mut Dev<'_>,
    w: &mut W<'_, '_>,
    a: &mut Allocator<'_>,
    p: &mut Plan<'_, dyn Pages>,
    data: &[(u64, &Block)],
) -> bool {
    a.commit(d, w, p, data, CommitOrder::TwoFlush).is_ok()
}
pub fn p_checkpoint(d: &mut Dev<'_>, w: &mut W<'_, '_>) -> bool {
    w.checkpoint(d, Clean::Never).is_ok()
}
pub fn p_recover<'s>(d: &mut Dev<'_>, c: &Context, s: &mut Storage<'_, dyn Pages + 's>) -> bool {
    recover(d, c, s).is_ok()
}
pub fn p_create<'n, 'a, 's>(
    ns: &mut Namespace<'n, 'a, 's, '_, Dev<'_>, dyn Pages + 's>,
    p: &mut Plan<'_, dyn Pages>,
    dir: astrafs_core::format2::names::InodeId,
    n: &[u8],
    at: &Attributes,
    t: Timestamp,
) -> bool {
    ns.create(p, dir, n, NewInode::File, at, t).is_ok()
}
