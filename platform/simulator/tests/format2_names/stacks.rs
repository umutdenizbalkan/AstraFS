// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The stack of the namespace operations in bytes (AFS-KCORE1a). `costs::stack_use` has a
//! limit for the same cases in whole KiB, from a harness that stays as it is. Both measure
//! one operation on an open plan. The commit is not part of it:
//! `format2_resume/stacks.rs` has that.

use crate::{
    crash::{cases, prepared},
    desk::Sheets,
    stack,
    world::{ORDERS, apply, on},
};
use astrafs_core::format2::{alloc::Need, namespace::Namespace};

#[test]
fn stack_use_in_bytes() {
    let used = stack::measure("stacks::child");
    // 15,741 with Rust 1.97 and 15,786 with 1.101, before KCORE1a changed anything. The 15
    // KiB of the other harness are the difference of two rounded numbers.
    stack::assert_within(used, 15_840);
}

#[test]
fn child() {
    if !stack::is_child() {
        return;
    }
    for case in cases() {
        let (image, ctx) = prepared(&case, ORDERS[0]);
        on(&image, &ctx, ORDERS[0], |w| {
            let mut sheets = Sheets::new(250, 64);
            let writer = &*w.writer;
            let need = Need::default();
            let mut plan = w
                .ledger
                .begin(w.device, writer, sheets.storage(), &need)
                .unwrap();
            let (device, ledger, work) = (&mut *w.device, &mut *w.ledger, &mut *w.work);
            stack::on_thread(|| {
                let mut ns = Namespace {
                    device: &mut *device,
                    writer,
                    ledger: &mut *ledger,
                    work: &mut *work,
                    is_open: &|_| false,
                    counts: Default::default(),
                };
                apply(&mut ns, &mut plan, &case.op, 5).unwrap();
            });
            w.ledger.abort(plan);
        });
    }
}
