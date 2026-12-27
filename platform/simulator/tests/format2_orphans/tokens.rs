// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! An inode without a name belongs to the plan that has made it, in one admission of
//! one group (F8 of AFS-META2c-FIX3). A new ledger counts its plans from the start, so
//! after a restart a replacement can have the same local number of the plan, the inode
//! and the generation.

use crate::{
    bench::{MODES, Mode},
    desk::Sheets,
    lab::{Lab, lab},
    model::FileOp,
    rig::{Heap, config},
    world::{at, attributes, recovered},
};
use astrafs_core::format2::{
    Context,
    alloc::Plan,
    journal::writer::CommitOrder,
    mkfs::{Integrity, format},
    mutate::Workspace,
    names::NameError,
    namespace::Namespace,
    opens::Unnamed,
    reclaim::Reclaimed,
};
use astrafs_simulator::{Image, SimError, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

/// Volumes with two empty groups each.
fn volume(mode: Mode, id: u8) -> (Image, [Context; 2]) {
    let integrity = match mode.order {
        CommitOrder::DataCheck => Integrity::Experimental { data_check: true },
        CommitOrder::TwoFlush => mode.integrity,
    };
    let mut config = config(2 + 2 * (515 + 300), 2, 512, integrity);
    config.volume_id = [id; 16];
    let mut sim = Simulator::new(config.blocks).unwrap();
    let decoded = format(&mut sim, &config).unwrap();
    let contexts = [1, 2].map(|g| Context::new(&decoded, g).unwrap());
    (sim.into_durable(), contexts)
}

/// The first plan of a session makes an inode without a name. `f` gets the token before
/// the plan ends.
fn first_plan<R>(
    l: &mut L<'_, '_, '_, '_, '_, '_>,
    commits: bool,
    mode: Mode,
    f: impl FnOnce(&mut L<'_, '_, '_, '_, '_, '_>, &Plan<'_, Heap>, Unnamed) -> R,
) -> R {
    let mut sheets = Sheets::new(250, 64);
    let w = &mut *l.b.w;
    let need = Default::default();
    let mut plan = w
        .ledger
        .begin(w.device, w.writer, sheets.storage(), &need)
        .unwrap();
    let mut names = Namespace {
        device: &mut *w.device,
        writer: &*w.writer,
        ledger: &mut *w.ledger,
        work: &mut Box::<Workspace>::default(),
        is_open: &|_| false,
        counts: Default::default(),
    };
    let made = names
        .create_unnamed(&mut plan, &attributes(3), at(3))
        .unwrap();
    if commits {
        w.ledger
            .commit(w.device, w.writer, &mut plan, &[], mode.order)
            .unwrap();
    }
    let result = f(l, &plan, made);
    l.b.w.ledger.abort(plan);
    result
}

/// The token of a plan that never committed, from a session that ends with a power
/// loss.
fn lost(image: &Image, ctx: &Context, mode: Mode) -> (Unnamed, u64, Image) {
    let ((made, sequence), image) = lab(image, ctx, mode, |l| {
        first_plan(l, false, mode, |_, plan, made| (made, plan.sequence()))
    });
    (made, sequence, image)
}

/// Present `old` to the committed first plan of a new session. `occupied` tells whether
/// the inode of the replacement has its own first reference before or after that.
fn present(
    image: &Image,
    ctx: &Context,
    mode: Mode,
    (old, sequence): (Unnamed, u64),
    occupied: bool,
    what: &str,
) {
    let ((), image) = lab(image, ctx, mode, |l| {
        let number = old.id().number;
        let handles = first_plan(l, true, mode, |l, plan, made| {
            assert_eq!(made.id().number, number, "{what}: the same number");
            assert_eq!(plan.sequence(), sequence, "{what}: the same generation");
            let mut own = Some(made);
            let mut handles = Vec::new();
            let adopt = |l: &mut L<'_, '_, '_, '_, '_, '_>, token| {
                l.opens.adopt::<SimError, _, _>(l.b.w.writer, plan, token)
            };
            if occupied {
                handles.push(adopt(l, own.take().unwrap()).unwrap());
            }
            let taken = l.opens.len();
            let answer = adopt(l, old);
            println!(
                "TOKEN,{what},{mode:?},occupied={occupied},refused={}",
                answer.is_err()
            );
            assert_eq!(answer.unwrap_err(), NameError::NotFound, "{what}");
            // No place and no reference.
            assert_eq!(l.opens.len(), taken, "{what}");
            assert_eq!(l.opens.is_open(number), occupied, "{what}");
            // The replacement's own token still counts.
            if let Some(made) = own {
                handles.push(adopt(l, made).unwrap());
            }
            handles
        });
        l.handles.insert(number, handles);
        l.b.models.insert(number, Default::default());
        l.run(number, &FileOp::Write(9, vec![7; 9_000]));
        if ctx.group.id() == 1 {
            // The strangers of this check look into the first group.
            let before = l.state();
            l.check(&before);
        }
        assert_eq!(l.checked(), Reclaimed::Idle, "{what}: in use");
        // One reference in all, so the first close is the last one.
        assert!(l.close(number), "{what}: a reference is left");
        assert!(l.opens.is_empty());
        assert_eq!(l.finish_checked(), 1, "{what}");
        assert!(l.state().orphans.is_empty());
    });
    let (state, _) = recovered(&image, ctx);
    assert_eq!(state.inodes.len(), 1, "{what}");
}

#[test]
fn a_token_does_not_survive_a_restart() {
    for mode in MODES {
        for occupied in [false, true] {
            let (image, [ctx, _]) = volume(mode, 1);
            let (old, sequence, image) = lost(&image, &ctx, mode);
            let what = "another admission";
            present(&image, &ctx, mode, (old, sequence), occupied, what);
        }
    }
}

#[test]
fn a_token_is_for_one_group() {
    for mode in MODES {
        for occupied in [false, true] {
            let (image, [first, second]) = volume(mode, 1);
            let (old, sequence, image) = lost(&image, &first, mode);
            assert_eq!(old.id().group, 1);
            let what = "another group";
            present(&image, &second, mode, (old, sequence), occupied, what);
        }
    }
}

#[test]
fn a_token_is_for_one_volume() {
    for mode in MODES {
        for occupied in [false, true] {
            let (image, [ctx, _]) = volume(mode, 1);
            let (old, sequence, _) = lost(&image, &ctx, mode);
            let (image, [ctx, _]) = volume(mode, 2);
            let what = "another volume";
            present(&image, &ctx, mode, (old, sequence), occupied, what);
        }
    }
}

/// A token whose own plan has committed is good for that plan alone, also when the
/// table that is asked belongs to another admission, and it is good after later
/// commits.
#[test]
fn a_token_needs_its_plan_and_its_table() {
    for mode in MODES {
        let (image, [ctx, _]) = volume(mode, 1);
        let mut entries = crate::lab::table(4);
        lab(&image, &ctx, mode, |l| {
            let before = astrafs_core::format2::opens::Opens::new(&*l.b.w.writer, &mut entries);
            assert!(before.is_empty());
            let number = first_plan(l, true, mode, |l, plan, made| {
                // Other commits come between the commit and the adoption.
                l.make("other");
                let number = made.id().number;
                let writer = &*l.b.w.writer;
                let handle = l.opens.adopt::<SimError, _, _>(writer, plan, made).unwrap();
                l.handles.insert(number, vec![handle]);
                number
            });
            assert!(l.opens.is_open(number) && l.opens.len() == 1);
            assert!(l.close(number));
            assert_eq!(l.finish_checked(), 1);
        });
        // The table of an earlier admission.
        let mut old = {
            let mut held = None;
            lab(&image, &ctx, mode, |l| {
                let entries = Box::leak(crate::lab::table(4).into_boxed_slice());
                held = Some(astrafs_core::format2::opens::Opens::new(
                    &*l.b.w.writer,
                    entries,
                ));
            });
            held.unwrap()
        };
        let (_, image) = lab(&image, &ctx, mode, |_| ());
        lab(&image, &ctx, mode, |l| {
            first_plan(l, true, mode, |l, plan, made| {
                let writer = &*l.b.w.writer;
                let answer = old.adopt::<SimError, _, _>(writer, plan, made);
                assert_eq!(answer.unwrap_err(), NameError::NotFound);
                assert!(old.is_empty());
            });
            // Nobody has a reference, so the worker takes the inode.
            assert_eq!(l.finish_checked(), 1);
        });
    }
}
