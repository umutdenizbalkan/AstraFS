// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Replay of a damaged group. The base images come from the real formatter,
//! writer and checkpoint; the input edits their live blocks, resealed or not.

#![no_main]
#![forbid(unsafe_code)]

#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2/fixture.rs"]
mod fixture;
#[allow(dead_code)]
#[path = "../../platform/simulator/tests/format2/rig.rs"]
mod rig;

use astrafs_core::format2::{
    Context,
    journal::{
        Step,
        recover::{RecoverError, recover},
        scan::{Retention, ScanError},
        writer::CommitOrder,
    },
    layout::TailSlot,
};
use astrafs_properties::format2::Fields;
use astrafs_simulator::{Image, Operation, Simulator};
use fixture::Op;
use libfuzzer_sys::fuzz_target;
use rig::{Do, Memory};
use std::sync::OnceLock;

struct Base {
    image: Image,
    ctx: Context,
    /// The blocks worth damaging.
    live: Vec<u64>,
}

/// Both orders, with one and two bitmap blocks, each before and after the
/// floor record of a checkpoint. A rebuild reads the second bitmap block.
fn bases() -> &'static [Base] {
    static BASES: OnceLock<Vec<Base>> = OnceLock::new();
    BASES.get_or_init(|| {
        let mut out = Vec::new();
        for (order, dynamic) in [
            (CommitOrder::TwoFlush, 64),
            (CommitOrder::DataCheck, 64),
            (CommitOrder::TwoFlush, 32_224 + 100),
            (CommitOrder::DataCheck, 32_224 + 100),
        ] {
            let (image, ctx, mut v) = rig::formatted(order, dynamic);
            let setup = v.apply(&[Op::Create("a"), Op::Create("b"), Op::Reserve("b", 0, 3)]);
            let mut plan = vec![Do::Commit(setup), Do::Checkpoint];
            let g = ctx.group;
            let mut live = vec![
                g.start(),
                g.bitmap_start(),
                g.summary_start() - 1,
                g.summary_start(),
            ];
            live.extend(TailSlot::ALL.map(|slot| g.tail_address(slot)));
            live.extend(g.ring_start()..g.ring_start() + 24);
            for ops in [
                vec![Op::Write("a", 0, vec![1]), Op::Write("b", 1, vec![2])],
                vec![
                    Op::Write("a", 2, vec![3]),
                    Op::Write("a", 4, vec![4]),
                    Op::Write("a", 0, vec![5]),
                ],
                vec![Op::Mkdir("d"), Op::Write("b", 0, vec![6])],
            ] {
                let txn = v.apply(&ops);
                live.extend(txn.data.iter().map(|d| d.0));
                live.extend(txn.images.iter().map(|i| i.0));
                plan.push(Do::Commit(txn));
            }
            plan.push(Do::Checkpoint);
            live.sort_unstable();
            live.dedup();
            let all = rig::barriers(&rig::run(&image, &ctx, &plan));
            for barrier in &all[all.len() - 3..all.len() - 1] {
                out.push(Base {
                    image: barrier.base.clone(),
                    ctx,
                    live: live.clone(),
                });
            }
        }
        out
    })
}

fuzz_target!(|input: &[u8]| {
    let mut fields = Fields::new(input);
    let all = bases();
    let base = &all[usize::from(fields.u8()) % all.len()];
    let ctx = &base.ctx;
    let pick = |n: u8| base.live[usize::from(n) % base.live.len()];
    let mut image = base.image.clone();
    for _ in 0..fields.u8() % 6 {
        let (kind, block) = (fields.u8(), pick(fields.u8()));
        let mut bytes = rig::peek(&image, block);
        match kind % 4 {
            0 => bytes = rig::peek(&image, pick(fields.u8())),
            1 => {
                // A field of the envelope or the first body bytes.
                let at = usize::from(fields.u8()) % 249;
                let value: [u8; 8] = fields.bytes();
                bytes[at..at + 8].copy_from_slice(&value);
            }
            _ => {
                let at = usize::from(fields.u16()) % 4096;
                bytes[at] ^= fields.u8();
            }
        }
        if kind & 0x80 != 0 {
            rig::reseal(&mut bytes);
        }
        image = rig::store(&image, &[(block, bytes)]);
    }

    let kept = rig::diagnose(&image, ctx, Retention::Retain);
    let released = rig::diagnose(&image, ctx, Retention::Release);
    let mut sim = Simulator::reopen(image.clone());
    let result = recover(&mut sim, ctx, &mut Memory::new(ctx).storage());
    let g = &ctx.group;
    rig::ring_reads(sim.trace(), ctx);
    match (kept, released, result) {
        (Err(a), Err(b), Err(RecoverError::Scan(c))) => {
            assert!(matches!(a, ScanError::Refused(_)));
            assert_eq!((a, b), (c, c));
            assert_eq!(rig::mutations(sim.trace()), 0);
        }
        (Ok((a, x)), Ok((mut b, y)), result) => {
            b.usage = a.usage;
            assert_eq!((a, x), (b, y));
            match result {
                Ok(r) => {
                    assert_eq!(r.classification, a);
                    assert_eq!(r.tail_repairs, a.tails.lost_copies().count() as u64);
                    let tail = *r.admission.tail();
                    assert_eq!((tail.epoch, tail.floor), (a.tail.epoch + 1, 0));
                    let (again, ..) = rig::reopen(&sim.into_durable(), ctx).unwrap();
                    assert_eq!(again.classification.transactions, 0);
                    assert_eq!(again.classification.newest, tail.c);
                }
                Err(RecoverError::Counter(_)) => assert_eq!(rig::mutations(sim.trace()), 0),
                // A damaged bitmap home that no accepted transaction installs,
                // under a damaged summary. The last operation reads it, the
                // floor is durable, and every reopen stops there again.
                Err(RecoverError::Structure {
                    step: Step::Homes,
                    error,
                }) => {
                    let at = error.address.unwrap();
                    assert!((g.bitmap_start()..g.summary_start()).contains(&at));
                    assert_eq!(sim.trace().last(), Some(&Operation::Read(at)));
                    let flushes = sim.trace().iter().filter(|o| **o == Operation::Flush);
                    let repair = a.tails.lost_copies().next().is_some();
                    assert_eq!(
                        flushes.count(),
                        1 + usize::from(a.needs_floor()) + usize::from(repair)
                    );
                    let dropped = sim.into_durable();
                    let tail = rig::selected(&dropped, ctx);
                    assert_eq!((tail.floor, tail.epoch), (a.newest, a.tail.epoch));
                    let again = rig::reopen(&dropped, ctx).unwrap_err();
                    assert_eq!(
                        again,
                        RecoverError::Structure {
                            step: Step::Homes,
                            error
                        }
                    );
                }
                Err(other) => panic!("{other:?}"),
            }
        }
        other => panic!("{other:?}"),
    }
});
