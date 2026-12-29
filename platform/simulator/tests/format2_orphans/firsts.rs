// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! F3 as it is before the correction: a record does not tell whether its inode has
//! survived the plan, nor where it comes from. These tests hold the wrong outcomes.

use crate::{
    bench::MODES,
    lab::{Lab, lab, lab_with, names, unlink},
    rig::Heap,
    tokens::volume,
    world::{at, attributes},
};
use astrafs_core::format2::{
    alloc::Plan, inode::InodeRecord, names::InodeId, namespace::NewInode, reclaim::Reclaimed,
};
use astrafs_simulator::{SimError, Simulator};

type L<'x, 'b, 'w, 'a, 'l, 'o> = Lab<'x, 'b, 'w, 'a, 'l, 'o, Simulator>;

fn create(group: u32, l: &mut L<'_, '_, '_, '_, '_, '_>, plan: &mut Plan<'_, Heap>) -> InodeRecord {
    l.call(|files, _, _| {
        let root = InodeId { group, number: 1 };
        let mut names = names(files, &|_| false);
        let kind = NewInode::File;
        names
            .create(plan, root, b"new", kind, &attributes(3), at(3))
            .unwrap()
    })
}

fn made(group: u32, l: &mut L<'_, '_, '_, '_, '_, '_>) -> InodeRecord {
    l.alive(|l, plan| {
        let record = create(group, l, plan);
        l.commit(plan).unwrap();
        record
    })
}

#[test]
fn reviewed_a_file_that_its_plan_removed() {
    for mode in MODES {
        let (image, [ctx, _]) = volume(mode, 1);
        lab(&image, &ctx, mode, |l| {
            let record = l.alive(|l, plan| {
                let record = create(1, l, plan);
                l.call(|files, _, _| {
                    let root = InodeId {
                        group: 1,
                        number: 1,
                    };
                    names(files, &|_| false)
                        .unlink(plan, root, b"new", at(4))
                        .unwrap();
                });
                l.commit(plan).unwrap();
                record
            });
            assert!(!l.state().inodes.contains_key(&record.number));
            let answer = l.opens.open_new::<SimError>(&*l.b.w.writer, &record);
            println!(
                "FIRST A,{mode:?},inode {} is gone, open_new={answer:?}, open={}",
                record.number,
                l.opens.len()
            );
            // Wrong: a handle for nothing.
            assert!(l.opens.close(answer.unwrap()));
        });
    }
}

#[test]
fn reviewed_a_record_of_another_volume_or_group() {
    for mode in MODES {
        for group in [0, 1] {
            let (image, [ctx, _]) = volume(mode, 1);
            let (other, contexts) = volume(mode, 2 - group as u8);
            lab_with(&image, &ctx, mode, 4, |a| {
                let own = made(1, a);
                let handle = a.opens.open_new::<SimError>(&*a.b.w.writer, &own).unwrap();
                a.make("later");
                let newest = a.b.w.writer.newest();
                let foreign = lab(&other, &contexts[group], mode, |b| {
                    b.b.w
                        .plan(|ns, plan| {
                            let root = InodeId {
                                group: contexts[group].group.id(),
                                number: 1,
                            };
                            let update = astrafs_core::format2::attributes::AttributeUpdate {
                                permissions: Some(0o700),
                                ..Default::default()
                            };
                            ns.set_attributes(plan, root, &update, at(9))
                        })
                        .unwrap();
                    made(contexts[group].group.id(), b)
                })
                .0;
                assert_eq!((foreign.number, foreign.generation), (own.number, newest));
                assert_ne!(own.generation, newest);
                let answer = a.opens.open_new::<SimError>(&*a.b.w.writer, &foreign);
                let wrong = answer.unwrap();
                println!(
                    "FIRST B,{mode:?},group {},own=({},{}),foreign=({},{}),newest={newest}, get={}",
                    group + 1,
                    own.number,
                    own.generation,
                    foreign.number,
                    foreign.generation,
                    a.opens.get(&wrong).is_some()
                );
                // Wrong: one more reference that no handle can give back.
                assert!(a.opens.get(&wrong).is_none());
                assert!(!a.opens.close(wrong));
                assert_eq!(a.opens.len(), 1);
                assert!(
                    !a.opens.close(handle),
                    "the only good handle is not the last"
                );
                assert!(a.opens.is_open(own.number));
                a.name(&unlink("new")).unwrap();
                assert_eq!(a.reclaim().unwrap(), Reclaimed::Idle);
                assert!(
                    a.state().orphans.contains_key(&own.number),
                    "it stays for ever"
                );
            });
        }
    }
}
