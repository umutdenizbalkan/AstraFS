// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Elapsed time of single operations in the simulator, for a comparison of two builds. The
//! clock is `Instant`, so whatever else the machine does in the meantime counts, too. It is
//! not CPU time, it is no gate, and it says nothing about a mount.
//!
//! ```sh
//! cargo test --locked --release -p astrafs-simulator --test format2_names \
//!   times:: -- --ignored --nocapture --test-threads=1
//! ```

use crate::{
    before::{Act, act},
    deep::{full_paths, two_chains},
    desk::Sheets,
    world::{ORDERS, Op, name, on},
};
use astrafs_core::format2::{Context, alloc::Need, namespace::Namespace};
use astrafs_simulator::Image;
use std::time::{Duration, Instant};

const RUNS: u32 = 4_000;

/// A plan, the call and its end without a commit, `RUNS` times. The plan is outside the time.
fn time(what: &str, image: &Image, ctx: &Context, call: &Act) {
    on(image, ctx, ORDERS[0], |w| {
        let mut sheets = Sheets::new(250, 64);
        let mut all: Vec<Duration> = Vec::new();
        let mut counts = Default::default();
        for _ in 0..RUNS {
            let (writer, need) = (&*w.writer, Need::images(20));
            let begun = w.ledger.begin(w.device, writer, sheets.storage(), &need);
            let mut plan = begun.unwrap();
            let mut ns = Namespace {
                device: &mut *w.device,
                writer,
                ledger: &mut *w.ledger,
                work: &mut *w.work,
                is_open: &|_| false,
                counts: Default::default(),
            };
            let start = Instant::now();
            act(&mut ns, &mut plan, call).unwrap();
            all.push(start.elapsed());
            counts = ns.counts;
            w.ledger.abort(plan);
        }
        all.sort();
        let at = |part: usize| all[all.len() * part / 100].as_nanos();
        println!(
            "TIME,{what},p10={},p50={},p90={},{counts:?}",
            at(10),
            at(50),
            at(90)
        );
    });
}

#[test]
#[ignore = "timing"]
fn times_of_operations() {
    let (image, ctx) = crate::world::fresh(4_000, ORDERS[0]);
    let n = |i| name(i, 24);
    let ((), image) = on(&image, &ctx, ORDERS[0], |w| {
        for i in 0..1_000 {
            w.run(&Op::Create(1, n(i))).unwrap();
        }
        w.checkpoint();
    });
    for (what, call) in [
        ("lookup", Act::Look(1, n(500))),
        ("missing name", Act::Look(1, n(2_000))),
        ("create", Act::Name(Op::Create(1, n(2_000)))),
        ("unlink", Act::Name(Op::Unlink(1, n(500)))),
        (
            "rename",
            Act::Name(Op::Rename(1, n(500), 1, n(2_000), false)),
        ),
        ("replace", Act::Name(Op::Rename(1, n(500), 1, n(9), true))),
        ("attributes", Act::Attributes(500)),
    ] {
        time(&format!("1000 names {what}"), &image, &ctx, &call);
    }
    let (image, ctx, next) = full_paths(6);
    time("full paths look", &image, &ctx, &Act::Look(1, next.clone()));
    let call = Act::Name(Op::Create(1, next));
    time("full paths create", &image, &ctx, &call);
    let (image, ctx, [low, high]) = two_chains(7);
    let call = Act::Name(Op::Rename(1, low, 1, high.clone(), true));
    time("two chains replace", &image, &ctx, &call);
    let call = Act::Name(Op::Unlink(1, high));
    time("two chains unlink", &image, &ctx, &call);
}
